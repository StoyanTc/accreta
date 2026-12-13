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
//! 3. **Read.** [`RollupEngine::snapshot`] returns an immutable, cheaply cloned
//!    [`RollupSnapshot`] (`Send + Sync`). Publish it however you prefer (e.g. an `ArcSwap`);
//!    readers never block the folder and always see a view in which every level reflects the
//!    same set of applied batches. Buckets are copy-on-write, so only buckets touched while a
//!    snapshot is alive are ever duplicated.
//!
//! To use many cores, run one `Engine`/`RollupEngine` pair per shard, routing each sample to a
//! shard by a stable hash of its series. Interned dimension ids are shard-local, so combine
//! results across shards by *value* with [`RollupSnapshot::query_range_by_value`] and
//! [`merge_grouped_by_value`].

use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use thiserror::Error;

use crate::aggregate_set::{AggregateSet, Schema};
use crate::bucket::{Bucket, BucketLevel};
use crate::dimensions::{DimensionId, DimensionKey, DimensionMask, DimensionValueId};
use crate::errors::SchemaError;
use crate::level_ops;
use crate::measures::MeasureId;
use crate::retention::Retention;

pub use crate::level_ops::merge_grouped_by_value;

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
    pub(crate) seq: u64,
    pub(crate) schema: Schema,
    pub(crate) deltas: Vec<Bucket>,
    pub(crate) dictionary: Vec<DictionaryUpdate>,
}

impl SealedBatch {
    /// Position of this batch in its engine's sequence; batches must be applied in order.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Number of second-level contributions carried.
    pub fn delta_count(&self) -> usize {
        self.deltas.len()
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

type Levels = Vec<BTreeMap<DateTime<Utc>, Arc<Bucket>>>;

/// An immutable, consistent view of a [`RollupEngine`]: every level reflects exactly the same
/// set of applied batches. `Send + Sync`; cloning is cheap (shared buckets).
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
        self.levels[level as usize].values().map(|b| &**b)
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
        level_ops::overlapping(&self.levels[level as usize], level, range_start, range_end)
            .map(|b| &**b)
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
    next_seq: u64,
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
                levels: vec![BTreeMap::new(); BucketLevel::ALL.len()],
                dictionary: DictView::new(dimension_count),
            },
            retention,
            floors: [None; BucketLevel::ALL.len()],
            next_seq: 0,
            stats: RollupStats::default(),
        }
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

    /// A frozen, consistent copy of the current state, cheap to take and to share.
    pub fn snapshot(&self) -> RollupSnapshot {
        self.view.clone()
    }

    /// Fold one sealed batch into every level, each contribution exactly once.
    ///
    /// Either the whole batch is applied or, on error, nothing is. A contribution is skipped at
    /// a level whose retention has already moved past its bucket, exactly like
    /// [`Engine::rollup`](crate::engine::Engine::rollup).
    pub fn apply(&mut self, batch: SealedBatch) -> Result<ApplyReport, ApplyError> {
        if !batch.schema.same_as(&self.view.schema) {
            return Err(ApplyError::SchemaMismatch);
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

        let seq = batch.seq;
        for update in batch.dictionary {
            self.view.dictionary.push(update);
        }

        let mut report = ApplyReport {
            seq,
            ..ApplyReport::default()
        };
        for delta in &batch.deltas {
            let mut folded = false;
            for level in BucketLevel::ALL {
                let start = level.truncate(delta.start());
                if self.floors[level as usize]
                    .is_some_and(|cutoff| level.bucket_end(start) <= cutoff)
                {
                    continue;
                }
                let bucket = self.view.levels[level as usize]
                    .entry(start)
                    .or_insert_with(|| Arc::new(Bucket::new(level, start)));
                Arc::make_mut(bucket).merge(delta);
                folded = true;
            }
            if folded {
                report.deltas_folded += 1;
            } else {
                report.deltas_dropped += 1;
            }
        }

        self.next_seq += 1;
        self.stats.batches += 1;
        self.stats.deltas_folded += report.deltas_folded as u64;
        self.stats.deltas_dropped += report.deltas_dropped as u64;
        Ok(report)
    }

    /// Discard buckets older than each level's [`Retention`] window, measured from the newest
    /// bucket at that level (see [`Engine::prune`](crate::engine::Engine::prune)).
    pub fn prune(&mut self) {
        for level in BucketLevel::ALL {
            let Some(max_age) = self.retention.max_age_for(level) else {
                continue;
            };
            if let Some(cutoff) = level_ops::prune_level(
                &mut self.view.levels[level as usize],
                level,
                max_age,
                |bucket| bucket.as_ref(),
            ) {
                let floor = &mut self.floors[level as usize];
                *floor = Some(floor.map_or(cutoff, |existing| existing.max(cutoff)));
            }
        }
    }
}
