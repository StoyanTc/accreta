//! Running ingestion and rollup *concurrently*, without locks.
//!
//! A single [`Engine`](crate::engine::Engine) is deliberately single-owner: ingestion mutates
//! plain data structures behind `&mut self`, which is what keeps the hot path free of atomics
//! and locks. This module adds the pieces needed to scale that out without sharing anything
//! mutable between threads:
//!
//! 1. **Seal.** The thread owning an `Engine` calls [`Engine::seal`](crate::engine::Engine::seal)
//!    every so often. It moves the pending contributions out as an owned, `Send`
//!    [`SealedBatch`] -- work proportional to the *new* data, with no merging.
//! 2. **Fold.** Any other thread owns a [`RollupEngine`] and [`apply`](RollupEngine::apply)s the
//!    batches (sent over whatever channel you like). It merges each contribution into every
//!    level exactly once, prunes by retention, and answers queries.
//! 3. **Read.** [`RollupEngine::snapshot`] returns an immutable [`RollupSnapshot`]
//!    (`Send + Sync`). Taking or cloning one is O(1) per level, however many buckets are
//!    stored: each level is a persistent tree that snapshots share. Publish it however you
//!    prefer (e.g. an `ArcSwap`); readers never block the folder and always see a view in which
//!    every level reflects the same set of applied batches.
//!
//! # What writing costs while a snapshot is alive
//!
//! Sharing is copy-on-write, and the bill is paid by the thread that owns the `RollupEngine`
//! (the folder), not by `Engine::ingest`. When the folder modifies something a live snapshot
//! still shares, it copies it first:
//!
//! - the tree nodes on the path to the bucket (at most 32 entries each), which is negligible;
//! - the bucket itself, **with all of its groups**. This is the cost that matters. The buckets
//!   that change on every apply are the open buckets of the coarser levels (the current minute,
//!   hour, day, week, month and year), so the copy is proportional to the number of groups,
//!   not to the amount of data in the batch.
//!
//! Measured on one thread with 1,024 to 65,536 groups and four aggregates, the first apply after
//! a snapshot is taken takes about 1.5 to 1.65 times as long as an apply with no snapshot alive,
//! and allocates about 1.6 KB per group. The copy is paid once per snapshot that is alive at
//! the time of an apply: later applies find the buckets uniquely owned again and write in
//! place. A snapshot that is dropped before the next apply costs nothing. So:
//!
//! - take snapshots at a modest rate (every few applies or less) instead of after every apply;
//! - drop them when readers are done: a snapshot that is kept alive pins one extra copy of every
//!   bucket that changed after it was taken;
//! - this cost is inherent to isolating readers from aggregates that keep changing. It can
//!   only be made proportional to the groups that *changed*, not removed.
//!
//! A `RollupEngine` is bound to the engine whose first batch it applied (see [`SourceId`]) and
//! rejects batches from any other with [`ApplyError::SourceMismatch`]: dimension ids are local to
//! one engine's dictionaries, and mixing them would silently attach values to the wrong ids.
//! [`RollupEngine::merging`] is the rollup for several engines: it translates every batch's ids
//! into a dictionary of its own.
//!
//! To use many cores, run one `Engine`/`RollupEngine` pair per shard, routing each sample to a
//! shard by a stable hash of its series. Interned dimension ids are shard-local, so combine
//! results across shards by *value* with [`RollupSnapshot::query_range_by_value`] and
//! [`merge_grouped_by_value`].

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use thiserror::Error;

use crate::aggregate_set::{AggregateSet, Schema};
use crate::bucket::{Bucket, BucketLevel};
use crate::codec::{self, Kind, RollupCheckpoint, put_u64};
use crate::dimensions::{
    DictionaryMap, DimensionId, DimensionKey, DimensionMask, DimensionValueId,
};
use crate::errors::{SchemaError, StateError};
use crate::level_ops;
use crate::measures::MeasureId;
use crate::retention::Retention;
use crate::time_map::TimeMap;

pub use crate::level_ops::merge_grouped_by_value;

/// Identifies the [`Engine`](crate::engine::Engine) that sealed a batch, and therefore the
/// dictionary its dimension ids belong to.
///
/// Dimension value ids are local to one engine's dictionaries: id `1` in one engine need not
/// name the same value as id `1` in another, even when both use the same schema. A
/// [`RollupEngine`] therefore folds batches from exactly one source. Source ids are unique
/// within a process and carry no meaning across processes or restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId(u64);

impl SourceId {
    /// Mint an id no other source in this process has.
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        SourceId(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl std::fmt::Display for SourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "source-{}", self.0)
    }
}

/// The source an [`Engine`](crate::engine::Engine) stamps on its batches.
///
/// Cloning an engine forks its dictionaries and sequence from then on, so a clone is a new
/// source: its `Clone` mints a fresh id instead of copying the original's.
#[derive(Debug)]
pub(crate) struct EngineSource(SourceId);

impl EngineSource {
    pub(crate) fn new() -> Self {
        EngineSource(SourceId::next())
    }

    pub(crate) fn id(&self) -> SourceId {
        self.0
    }
}

impl Clone for EngineSource {
    fn clone(&self) -> Self {
        EngineSource::new()
    }
}

/// New dictionary entries for one dimension, in id order.
#[derive(Debug, Clone)]
pub(crate) struct DictionaryUpdate {
    pub(crate) dimension: DimensionId,
    pub(crate) first_id: DimensionValueId,
    pub(crate) names: Vec<String>,
}

/// Everything an [`Engine`](crate::engine::Engine) had pending when it was sealed.
///
/// Owned and `Send`: build it on the ingest thread, apply it anywhere.
#[derive(Debug, Clone)]
pub struct SealedBatch {
    pub(crate) source: SourceId,
    pub(crate) seq: u64,
    pub(crate) schema: Schema,
    pub(crate) deltas: Vec<Bucket>,
    pub(crate) dictionary: Vec<DictionaryUpdate>,
}

impl SealedBatch {
    /// The engine that sealed this batch; its dictionary defines the dimension ids in it.
    pub fn source(&self) -> SourceId {
        self.source
    }

    /// Position of this batch in its engine's sequence; batches must be applied in order.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Number of second-level contributions carried.
    pub fn delta_count(&self) -> usize {
        self.deltas.len()
    }

    /// Total number of dimension groups across all contributions: the number of group states
    /// applying the batch has to fold into each level. Together with
    /// [`delta_count`](Self::delta_count) it sizes the work a batch represents.
    pub fn group_count(&self) -> usize {
        self.deltas.iter().map(Bucket::group_count).sum()
    }

    /// `true` if the batch carries neither contributions nor new dictionary entries.
    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty() && self.dictionary.is_empty()
    }
}

/// Why a [`SealedBatch`] could not be applied. Nothing is changed when this is returned.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// Batches must be applied in the order they were sealed.
    #[error("batch {got} applied out of order, expected batch {expected}")]
    OutOfOrder {
        /// The sequence number this `RollupEngine` is waiting for.
        expected: u64,
        /// The sequence number of the batch it was given.
        got: u64,
    },
    /// The batch was sealed by an engine built from a different [`Schema`] instance.
    #[error("batch was sealed by an engine with a different schema")]
    SchemaMismatch,
    /// The batch was sealed by a different engine than the one this `RollupEngine` is folding.
    ///
    /// Dimension ids are local to the engine's dictionaries, so batches from different engines
    /// cannot be folded into one `RollupEngine`, even if their schemas match. Use one
    /// `RollupEngine` per engine and combine results by value, or fold all the engines into a
    /// [merging](RollupEngine::merging) rollup, which translates the ids.
    #[error("batch was sealed by {got}, but this rollup folds batches from {expected}")]
    SourceMismatch {
        /// The source this `RollupEngine` is bound to.
        expected: SourceId,
        /// The source of the batch it was given.
        got: SourceId,
    },
    /// The batch's dictionary entries do not continue this engine's dictionary.
    #[error("dictionary update for dimension {dimension} does not continue the known entries")]
    DictionaryGap {
        /// The affected dimension index.
        dimension: u8,
    },
}

/// What one [`RollupEngine::apply`] call did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApplyReport {
    /// The sequence number that was applied.
    pub seq: u64,
    /// Contributions merged into at least one level.
    pub deltas_folded: usize,
    /// Contributions older than every level's retention window, which changed nothing.
    pub deltas_dropped: usize,
}

/// Cumulative counters of a [`RollupEngine`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RollupStats {
    /// Batches applied.
    pub batches: u64,
    /// Contributions merged into at least one level.
    pub deltas_folded: u64,
    /// Contributions that fell outside every level's retention window.
    pub deltas_dropped: u64,
}

const CHUNK_COMPACTION_THRESHOLD: usize = 32;

#[derive(Debug, Clone)]
struct Chunk {
    start: DimensionValueId,
    names: Arc<Vec<String>>,
}

/// An append-only, cheaply cloneable replica of an engine's dictionaries: each applied batch
/// adds one `Arc`-shared chunk, so cloning a snapshot copies pointers, not strings.
#[derive(Debug, Clone, Default)]
struct DictView {
    dimensions: Vec<Vec<Chunk>>,
}

impl DictView {
    fn new(dimension_count: usize) -> Self {
        Self {
            dimensions: vec![Vec::new(); dimension_count],
        }
    }

    fn len(&self, dimension: usize) -> usize {
        self.dimensions
            .get(dimension)
            .and_then(|chunks| chunks.last())
            .map_or(0, |chunk| chunk.start as usize + chunk.names.len())
    }

    fn continues(&self, update: &DictionaryUpdate) -> bool {
        let dimension = update.dimension.0 as usize;
        dimension < self.dimensions.len() && update.first_id as usize == self.len(dimension)
    }

    fn push(&mut self, update: DictionaryUpdate) {
        let chunks = &mut self.dimensions[update.dimension.0 as usize];
        chunks.push(Chunk {
            start: update.first_id,
            names: Arc::new(update.names),
        });
        if chunks.len() > CHUNK_COMPACTION_THRESHOLD {
            let names: Vec<String> = chunks
                .iter()
                .flat_map(|chunk| chunk.names.iter().cloned())
                .collect();
            *chunks = vec![Chunk {
                start: 0,
                names: Arc::new(names),
            }];
        }
    }

    fn resolve(&self, dimension: DimensionId, id: DimensionValueId) -> Option<&str> {
        let chunks = self.dimensions.get(dimension.0 as usize)?;
        let index = chunks.partition_point(|chunk| chunk.start <= id);
        let chunk = chunks.get(index.checked_sub(1)?)?;
        chunk
            .names
            .get((id - chunk.start) as usize)
            .map(String::as_str)
    }
}

/// What a merging rollup knows about one source engine.
#[derive(Debug, Clone)]
struct SourceState {
    /// The schema instance of the source's batches, verified compatible with the rollup's.
    schema: Schema,
    next_seq: u64,
    /// Per dimension, indexed by the source's local value id: the id in the rollup's dictionary.
    remap: Vec<Vec<DimensionValueId>>,
    /// `true` while every local id equals its rollup id, so contributions need no translation.
    identity: bool,
}

/// Bookkeeping of a [`RollupEngine::merging`] rollup: one [`SourceState`] per engine, and the
/// lookup that gives each distinct value one id in the rollup's own dictionary.
#[derive(Debug, Clone)]
struct MergeState {
    sources: HashMap<SourceId, SourceState>,
    interners: Vec<DictionaryMap<String, DimensionValueId>>,
}

type Levels = Vec<TimeMap<Arc<Bucket>>>;

/// An immutable, consistent view of a [`RollupEngine`]: every level reflects exactly the same
/// set of applied batches. `Send + Sync`. Cloning is O(1) per level, independent of the number of
/// buckets. Keeping one alive makes the folder copy what it shares when it next writes; see the
/// [module documentation](self#what-writing-costs-while-a-snapshot-is-alive).
#[derive(Debug, Clone)]
pub struct RollupSnapshot {
    schema: Schema,
    levels: Levels,
    dictionary: DictView,
}

impl RollupSnapshot {
    /// The schema every bucket is built from.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Look up a single bucket by level and exact start time (see
    /// [`Engine::bucket`](crate::engine::Engine::bucket)).
    pub fn bucket(&self, level: BucketLevel, start: DateTime<Utc>) -> Option<&Bucket> {
        self.levels[level as usize].get(&start).map(|b| &**b)
    }

    /// Every bucket stored at `level`, in chronological order.
    pub fn buckets(&self, level: BucketLevel) -> impl Iterator<Item = &Bucket> {
        self.levels[level as usize]
            .iter()
            .map(|(_, bucket)| &**bucket)
    }

    /// How many buckets are stored at `level`.
    pub fn bucket_count(&self, level: BucketLevel) -> usize {
        self.levels[level as usize].len()
    }

    /// Resolve an interned dimension value id back to its string.
    pub fn resolve_dimension_value(&self, dim: DimensionId, id: DimensionValueId) -> Option<&str> {
        self.dictionary.resolve(dim, id)
    }

    fn overlapping(
        &self,
        level: BucketLevel,
        range_start: DateTime<Utc>,
        range_end: DateTime<Utc>,
    ) -> impl Iterator<Item = &Bucket> {
        self.levels[level as usize]
            .range_from(level.truncate(range_start))
            .take_while(move |(start, _)| **start < range_end)
            .map(|(_, bucket)| &**bucket)
    }

    /// See [`Engine::query_range`](crate::engine::Engine::query_range).
    pub fn query_range(
        &self,
        level: BucketLevel,
        range_start: DateTime<Utc>,
        range_end: DateTime<Utc>,
        measure: MeasureId,
    ) -> Result<AggregateSet, SchemaError> {
        level_ops::query_range(
            &self.schema,
            self.overlapping(level, range_start, range_end),
            range_start,
            range_end,
            measure,
        )
    }

    /// See [`Engine::query_range_grouped`](crate::engine::Engine::query_range_grouped).
    pub fn query_range_grouped(
        &self,
        level: BucketLevel,
        range_start: DateTime<Utc>,
        range_end: DateTime<Utc>,
        measure: MeasureId,
        group_by: DimensionMask,
    ) -> Result<HashMap<DimensionKey, AggregateSet>, SchemaError> {
        level_ops::query_range_grouped(
            &self.schema,
            self.overlapping(level, range_start, range_end),
            range_start,
            range_end,
            measure,
            group_by,
        )
    }

    /// See [`Engine::query_range_by_value`](crate::engine::Engine::query_range_by_value).
    pub fn query_range_by_value(
        &self,
        level: BucketLevel,
        range_start: DateTime<Utc>,
        range_end: DateTime<Utc>,
        measure: MeasureId,
        group_by: DimensionMask,
    ) -> Result<HashMap<Vec<String>, AggregateSet>, SchemaError> {
        let grouped = self.query_range_grouped(level, range_start, range_end, measure, group_by)?;
        Ok(level_ops::resolve_grouped(grouped, group_by, |dim, id| {
            self.resolve_dimension_value(dim, id)
        }))
    }
}

/// Folds [`SealedBatch`]es from one [`Engine`](crate::engine::Engine) into every level.
///
/// Owned by a single thread (all mutation is `&mut self`), so it needs no locks either. It
/// derefs to its current [`RollupSnapshot`], so all the read methods are available directly;
/// call [`RollupEngine::snapshot`] to hand a frozen view to other threads.
///
/// Unlike an `Engine`, a `RollupEngine` also stores [`BucketLevel::Second`] buckets: it is the
/// complete query tier, so the ingesting `Engine` can keep only a short second-level window.
#[derive(Debug, Clone)]
pub struct RollupEngine {
    view: RollupSnapshot,
    retention: Retention,
    floors: [Option<DateTime<Utc>>; BucketLevel::ALL.len()],
    /// The engine whose dictionary the view replicates; set by the first applied batch.
    source: Option<SourceId>,
    next_seq: u64,
    /// `Some` for a [`RollupEngine::merging`] rollup, which folds batches from many engines.
    merge: Option<Box<MergeState>>,
    stats: RollupStats,
}

impl Deref for RollupEngine {
    type Target = RollupSnapshot;

    fn deref(&self) -> &RollupSnapshot {
        &self.view
    }
}

impl RollupEngine {
    /// A fold target for batches sealed by engines built from (a clone of) `schema`, keeping
    /// every bucket forever.
    pub fn new(schema: Schema) -> Self {
        Self::with_retention(schema, Retention::new())
    }

    /// Like [`RollupEngine::new`], discarding buckets per `retention` on [`RollupEngine::prune`].
    pub fn with_retention(schema: Schema, retention: Retention) -> Self {
        let dimension_count = schema.dimension_count();
        Self {
            view: RollupSnapshot {
                schema,
                levels: vec![TimeMap::new(); BucketLevel::ALL.len()],
                dictionary: DictView::new(dimension_count),
            },
            retention,
            floors: [None; BucketLevel::ALL.len()],
            source: None,
            next_seq: 0,
            merge: None,
            stats: RollupStats::default(),
        }
    }

    /// A fold target for batches from **any number of engines**, keeping every bucket forever.
    ///
    /// Each engine numbers its dimension values independently, so this rollup keeps a
    /// dictionary of its own and translates every batch's ids into it as the batch is applied
    /// (the *dictionary remapping* of the design document). Contributions for the same logical
    /// value from different engines therefore land in the same group.
    ///
    /// Engines may have been built from independently constructed schemas, as long as those
    /// are [compatible](Schema::is_compatible_with) with `schema`. Batches of each engine must
    /// still be applied in the order that engine sealed them; batches of different engines may
    /// be interleaved in any order. The ids in this rollup's snapshots belong to this rollup's
    /// dictionary, not to any engine's: read results with
    /// [`resolve_dimension_value`](RollupSnapshot::resolve_dimension_value) or
    /// [`query_range_by_value`](RollupSnapshot::query_range_by_value).
    ///
    /// A single-engine rollup ([`RollupEngine::new`]) does no translation and is cheaper; use
    /// this one only when several engines feed it.
    ///
    /// # Example
    ///
    /// ```
    /// use accreta::aggregate_set::Schema;
    /// use accreta::aggregates::Sum;
    /// use accreta::bucket::BucketLevel;
    /// use accreta::dimensions::{DimensionId, DimensionMask};
    /// use accreta::engine::Engine;
    /// use accreta::measures::MeasureId;
    /// use accreta::pipeline::RollupEngine;
    /// use chrono::{Duration, TimeZone, Utc};
    ///
    /// let schema = || {
    ///     let mut b = Schema::builder();
    ///     b.dimension("host").measure::<f64>("requests").with::<Sum<f64>>();
    ///     b.build().unwrap()
    /// };
    /// let t = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    ///
    /// // Two engines with independently built schemas meet the hosts in different orders.
    /// let (mut a, mut b) = (Engine::new(schema()), Engine::new(schema()));
    /// a.ingest(t, [1.0], ["alpha"])?;
    /// a.ingest(t, [2.0], ["beta"])?;
    /// b.ingest(t, [10.0], ["beta"])?;
    /// b.ingest(t, [20.0], ["alpha"])?;
    ///
    /// let mut rollup = RollupEngine::merging(schema());
    /// rollup.apply(a.seal())?;
    /// rollup.apply(b.seal())?;
    ///
    /// let totals = rollup.snapshot().query_range_by_value(
    ///     BucketLevel::Year,
    ///     t,
    ///     t + Duration::days(1),
    ///     MeasureId(0),
    ///     DimensionMask::new().with(DimensionId(0)),
    /// )?;
    /// let sum = |host: &str| {
    ///     totals[&vec![host.to_string()]].get::<Sum<f64>>().unwrap().value()
    /// };
    /// assert_eq!(sum("alpha"), 21.0);
    /// assert_eq!(sum("beta"), 12.0);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn merging(schema: Schema) -> Self {
        Self::merging_with_retention(schema, Retention::new())
    }

    /// Like [`RollupEngine::merging`], discarding buckets per `retention` on
    /// [`RollupEngine::prune`].
    pub fn merging_with_retention(schema: Schema, retention: Retention) -> Self {
        let dimension_count = schema.dimension_count();
        let mut rollup = Self::with_retention(schema, retention);
        rollup.merge = Some(Box::new(MergeState {
            sources: HashMap::new(),
            interners: vec![DictionaryMap::default(); dimension_count],
        }));
        rollup
    }

    /// `true` for a rollup built with [`RollupEngine::merging`].
    pub fn is_merging(&self) -> bool {
        self.merge.is_some()
    }

    /// How many engines have had a batch applied: at most one unless the rollup is merging.
    pub fn source_count(&self) -> usize {
        match &self.merge {
            Some(merge) => merge.sources.len(),
            None => usize::from(self.source.is_some()),
        }
    }

    /// The engine this `RollupEngine` is bound to: the source of the first batch applied, or
    /// `None` before any batch has been applied. Later batches must come from the same source.
    /// Always `None` for a [merging](RollupEngine::merging) rollup, which has no single source.
    pub fn source(&self) -> Option<SourceId> {
        self.source
    }

    /// This engine's current retention policy.
    pub fn retention(&self) -> Retention {
        self.retention
    }

    /// Replace the retention policy; takes effect on the next [`RollupEngine::prune`].
    pub fn set_retention(&mut self, retention: Retention) {
        self.retention = retention;
    }

    /// Cumulative counters.
    pub fn stats(&self) -> RollupStats {
        self.stats
    }

    /// A frozen, consistent view of the current state. Taking it is O(1) per level, however many
    /// buckets are stored. While it is alive, the next [`apply`](Self::apply) copies the buckets
    /// it changes: see the [module documentation](self#what-writing-costs-while-a-snapshot-is-alive).
    pub fn snapshot(&self) -> RollupSnapshot {
        self.view.clone()
    }

    /// Captures everything applied so far, ready to [encode](RollupCheckpoint::encode).
    ///
    /// As cheap as [`snapshot`](Self::snapshot): buckets are shared, not copied, so the encoding
    /// can run on another thread while this engine keeps applying batches.
    pub fn checkpoint(&self) -> RollupCheckpoint {
        RollupCheckpoint {
            view: self.view.clone(),
            floors: self.floors,
            stats: self.stats,
        }
    }

    /// Rebuilds a [merging](Self::merging) rollup from [`RollupCheckpoint::encode`].
    ///
    /// Source ids and batch sequence numbers only mean something inside one process, so none
    /// are restored: engines created afterwards are new sources whose dictionaries are remapped
    /// onto the restored one. Do not apply batches sealed before the checkpoint to the result.
    pub fn restore(schema: Schema, retention: Retention, bytes: &[u8]) -> Result<Self, StateError> {
        let mut input = codec::open(Kind::Rollup, &schema, bytes)?;
        let mut rollup = Self::merging_with_retention(schema, retention);
        let dimension_count = rollup.view.schema.dimension_count();
        let merge = rollup.merge.as_mut().expect("created as merging");

        let mut lens = Vec::with_capacity(dimension_count);
        for (dimension, interner) in merge.interners.iter_mut().enumerate().take(dimension_count) {
            let names: Vec<String> = input.names()?.into_iter().map(str::to_owned).collect();
            for (id, name) in names.iter().enumerate() {
                //let interner = &mut merge.interners[dimension];
                if interner
                    .insert(name.clone(), id as DimensionValueId)
                    .is_some()
                {
                    return Err(StateError::Malformed("duplicate dimension value"));
                }
            }
            lens.push(names.len());
            if !names.is_empty() {
                rollup.view.dictionary.push(DictionaryUpdate {
                    dimension: DimensionId(dimension as u8),
                    first_id: 0,
                    names,
                });
            }
        }
        rollup.floors = input.floors()?;
        rollup.stats = RollupStats {
            batches: input.u64()?,
            deltas_folded: input.u64()?,
            deltas_dropped: input.u64()?,
        };
        for level in BucketLevel::ALL {
            let mut buckets: Vec<(DateTime<Utc>, Arc<Bucket>)> = Vec::new();
            for _ in 0..input.count(16)? {
                let bucket = Bucket::decode(level, &rollup.view.schema, &lens, &mut input)?;
                if buckets
                    .last()
                    .is_some_and(|(last, _)| *last >= bucket.start())
                {
                    return Err(StateError::Malformed("buckets out of order"));
                }
                buckets.push((bucket.start(), Arc::new(bucket)));
            }
            rollup.view.levels[level as usize] = TimeMap::from_sorted(buckets);
        }
        input.finish()?;
        Ok(rollup)
    }

    /// Fold one sealed batch into every level, each contribution exactly once.
    ///
    /// Either the whole batch is applied or, on error, nothing is. A contribution is skipped at
    /// a level whose retention has already moved past its bucket, exactly like
    /// [`Engine::rollup`](crate::engine::Engine::rollup).
    pub fn apply(&mut self, batch: SealedBatch) -> Result<ApplyReport, ApplyError> {
        if self.merge.is_some() {
            return self.apply_merging(batch);
        }
        if !batch.schema.same_as(&self.view.schema) {
            return Err(ApplyError::SchemaMismatch);
        }
        if let Some(expected) = self.source
            && expected != batch.source
        {
            return Err(ApplyError::SourceMismatch {
                expected,
                got: batch.source,
            });
        }
        if batch.seq != self.next_seq {
            return Err(ApplyError::OutOfOrder {
                expected: self.next_seq,
                got: batch.seq,
            });
        }
        for update in &batch.dictionary {
            if !self.view.dictionary.continues(update) {
                return Err(ApplyError::DictionaryGap {
                    dimension: update.dimension.0,
                });
            }
        }

        self.source = Some(batch.source);
        for update in batch.dictionary {
            self.view.dictionary.push(update);
        }

        let report = self.fold_deltas(batch.seq, &batch.deltas);
        self.next_seq += 1;
        Ok(report)
    }

    /// [`RollupEngine::apply`] for a merging rollup: validate everything first, then translate
    /// the batch's dictionary and contributions into this rollup's dictionary.
    fn apply_merging(&mut self, batch: SealedBatch) -> Result<ApplyReport, ApplyError> {
        let dimension_count = self.view.schema.dimension_count();
        let merge = self
            .merge
            .as_mut()
            .expect("apply_merging is only called on a merging rollup");

        // A schema that is another instance must be verified compatible, and its aggregate sets
        // re-pointed at ours before they can be merged into our buckets.
        let known = merge.sources.get(&batch.source);
        let foreign = !batch.schema.same_instance(&self.view.schema);
        if foreign
            && !known.is_some_and(|state| batch.schema.same_instance(&state.schema))
            && !batch.schema.is_compatible_with(&self.view.schema)
        {
            return Err(ApplyError::SchemaMismatch);
        }
        let expected_seq = known.map_or(0, |state| state.next_seq);
        if batch.seq != expected_seq {
            return Err(ApplyError::OutOfOrder {
                expected: expected_seq,
                got: batch.seq,
            });
        }
        for update in &batch.dictionary {
            let dimension = update.dimension.0 as usize;
            let known_len = known
                .and_then(|state| state.remap.get(dimension))
                .map_or(0, Vec::len);
            if dimension >= dimension_count || update.first_id as usize != known_len {
                return Err(ApplyError::DictionaryGap {
                    dimension: update.dimension.0,
                });
            }
        }

        // Nothing below can fail: the batch is valid, so it is applied as a whole.
        let state = merge
            .sources
            .entry(batch.source)
            .or_insert_with(|| SourceState {
                schema: batch.schema.clone(),
                next_seq: 0,
                remap: vec![Vec::new(); dimension_count],
                identity: true,
            });
        let mut new_names: Vec<Vec<String>> = vec![Vec::new(); dimension_count];
        for update in batch.dictionary {
            let dimension = update.dimension.0 as usize;
            for name in update.names {
                let id = match merge.interners[dimension].get(&name) {
                    Some(&id) => id,
                    None => {
                        let id = (self.view.dictionary.len(dimension) + new_names[dimension].len())
                            as DimensionValueId;
                        merge.interners[dimension].insert(name.clone(), id);
                        new_names[dimension].push(name);
                        id
                    }
                };
                if id as usize != state.remap[dimension].len() {
                    state.identity = false;
                }
                state.remap[dimension].push(id);
            }
        }
        for (dimension, names) in new_names.into_iter().enumerate() {
            if !names.is_empty() {
                self.view.dictionary.push(DictionaryUpdate {
                    dimension: DimensionId(dimension as u8),
                    first_id: self.view.dictionary.len(dimension) as DimensionValueId,
                    names,
                });
            }
        }

        let deltas: Vec<Bucket> = if foreign || !state.identity {
            let rebase = foreign.then_some(&self.view.schema);
            batch
                .deltas
                .into_iter()
                .map(|delta| delta.into_remapped(&state.remap, rebase))
                .collect()
        } else {
            batch.deltas
        };
        state.next_seq += 1;

        Ok(self.fold_deltas(batch.seq, &deltas))
    }

    /// Fold already-validated contributions into every level, each exactly once.
    fn fold_deltas(&mut self, seq: u64, deltas: &[Bucket]) -> ApplyReport {
        let mut report = ApplyReport {
            seq,
            ..ApplyReport::default()
        };
        for delta in deltas {
            let mut folded = false;
            for level in BucketLevel::ALL {
                let start = level.truncate(delta.start());
                if self.floors[level as usize]
                    .is_some_and(|cutoff| level.bucket_end(start) <= cutoff)
                {
                    continue;
                }
                self.view.levels[level as usize].modify(
                    start,
                    || Arc::new(Bucket::new(level, start)),
                    |bucket| Arc::make_mut(bucket).merge(delta),
                );
                folded = true;
            }
            if folded {
                report.deltas_folded += 1;
            } else {
                report.deltas_dropped += 1;
            }
        }

        self.stats.batches += 1;
        self.stats.deltas_folded += report.deltas_folded as u64;
        self.stats.deltas_dropped += report.deltas_dropped as u64;
        report
    }

    /// Discard buckets older than each level's [`Retention`] window, measured from the newest
    /// bucket at that level (see [`Engine::prune`](crate::engine::Engine::prune)).
    pub fn prune(&mut self) {
        for level in BucketLevel::ALL {
            let Some(max_age) = self.retention.max_age_for(level) else {
                continue;
            };
            let buckets = &mut self.view.levels[level as usize];
            let Some(last) = buckets.last_key() else {
                continue;
            };
            let cutoff = level.bucket_end(last) - max_age;

            // Buckets are ordered by start, so the ones to drop are a prefix.
            let first_kept = buckets
                .iter()
                .map(|(start, _)| *start)
                .find(|start| level.bucket_end(*start) > cutoff);
            if first_kept == buckets.first_key() {
                continue;
            }
            *buckets = match first_kept {
                Some(from) => TimeMap::from_sorted(
                    buckets
                        .range_from(from)
                        .map(|(start, bucket)| (*start, bucket.clone())),
                ),
                None => TimeMap::new(),
            };

            let floor = &mut self.floors[level as usize];
            *floor = Some(floor.map_or(cutoff, |existing| existing.max(cutoff)));
        }
    }
}

impl RollupCheckpoint {
    /// Serializes the buckets, dictionary, retention floors and counters.
    pub fn encode(&self) -> Result<Vec<u8>, StateError> {
        let mut out = codec::header(Kind::Rollup, &self.view.schema);
        for dimension in 0..self.view.schema.dimension_count() {
            let chunks = &self.view.dictionary.dimensions[dimension];
            codec::put_names(
                &mut out,
                self.view.dictionary.len(dimension),
                chunks.iter().flat_map(|chunk| chunk.names.iter()),
            );
        }
        codec::put_floors(&mut out, &self.floors);
        put_u64(&mut out, self.stats.batches);
        put_u64(&mut out, self.stats.deltas_folded);
        put_u64(&mut out, self.stats.deltas_dropped);
        for level in &self.view.levels {
            put_u64(&mut out, level.len() as u64);
            for (_, bucket) in level.iter() {
                bucket.encode(&mut out)?;
            }
        }
        Ok(codec::seal_checksum(out))
    }
}
