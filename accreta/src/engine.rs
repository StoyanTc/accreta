//! [`Engine`]: manages the in-memory bucket hierarchy and drives rollups.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};

use crate::aggregate_set::{AggregateSet, Schema};
use crate::bucket::{Bucket, BucketLevel};
use crate::codec::{self, Kind, put_u64};
use crate::dimensions::{DimensionDictionaries, DimensionKey, DimensionMask};
use crate::errors::{IngestError, SchemaError, StateError};
use crate::level_ops;
use crate::measures::{MeasureId, MeasureValue};
use crate::pipeline::{DictionaryUpdate, EngineSource, SealedBatch};
use crate::retention::Retention;
use crate::{DimensionId, DimensionValueId};

/// What [`Engine::ingest_with_outcome`] did with a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IngestOutcome {
    /// The sample landed in a second bucket that is still within retention.
    Applied,
    /// The sample is older than the `Second` retention window. It is not kept at second
    /// resolution for long, but its contribution is folded into every coarser level that
    /// still covers its time.
    LateFolded,
    /// The sample is older than the retention window of *every* level, so it contributes
    /// nothing anywhere and was discarded.
    Dropped,
}

/// Running counters of [`IngestOutcome`]s, see [`Engine::stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestStats {
    /// Samples counted as [`IngestOutcome::Applied`].
    pub applied: u64,
    /// Samples counted as [`IngestOutcome::LateFolded`].
    pub late_folded: u64,
    /// Samples counted as [`IngestOutcome::Dropped`].
    pub dropped: u64,
}

/// The in-memory aggregation engine.
///
/// `Engine` owns one [`Bucket`] map per [`BucketLevel`]. Raw samples are only ever folded into
/// [`BucketLevel::Second`] buckets (via [`Engine::ingest`]); every coarser level is derived
/// exclusively by [`Engine::rollup`], which merges aggregate *states* upward, never touching a
/// [`Sample`](crate::sample::Sample) again.
///
/// # Fold-once rollups
///
/// Each second bucket keeps, next to its running total, the contributions that have not yet
/// been folded upward (its *delta*). [`Engine::rollup`] detaches every pending delta and merges
/// it into the matching bucket of every coarser level exactly once. Because only new data is
/// ever merged, a bucket that is updated again later (late or out-of-order samples) cannot be
/// double counted, and coarser levels never need to be rebuilt from their children -- which
/// also means retention can discard children freely.
///
/// All aggregate types tracked by every bucket, at every level, are defined by one [`Schema`]
/// supplied at construction — this is what lets rollups add new aggregates later (Variance,
/// t-Digest, HyperLogLog, ...) without any change to `Engine` itself.
///
/// By default an `Engine` keeps every bucket it ever creates, at every level, forever — the
/// right choice for a bounded batch job, but not for long-running ingestion. See
/// [`Engine::with_retention`] and [`Engine::prune`] to bound memory use for buckets that are no
/// longer the most recent data at their level.
#[derive(Debug, Clone)]
pub struct Engine {
    schema: Schema,
    dictionaries: DimensionDictionaries,
    buckets: BTreeMap<BucketLevel, BTreeMap<DateTime<Utc>, Bucket>>,
    retention: Retention,
    /// Starts of second buckets holding a pending delta, i.e. data not yet folded into coarser
    /// levels. Drained by [`Engine::rollup`].
    dirty: BTreeSet<DateTime<Utc>>,
    /// High-water mark of the retention cutoff applied by [`Engine::prune`] at each level. A
    /// contribution whose bucket at some level ends at or before that level's cutoff is not
    /// folded into that level (it would only be pruned again immediately).
    pruned_cutoff: [Option<DateTime<Utc>>; BucketLevel::ALL.len()],
    stats: IngestStats,
    /// Reused per-call buffers so a steady-state `ingest` allocates nothing.
    scratch_measures: Vec<MeasureValue>,
    scratch_dimensions: Vec<DimensionValueId>,
    /// How many dictionary entries per dimension have already been handed out by [`Engine::seal`].
    dictionary_exported: Vec<usize>,
    /// Sequence number of the next [`SealedBatch`].
    next_seal_seq: u64,
    /// Identifies this engine's dictionaries on the batches it seals. A clone gets a new one.
    source: EngineSource,
}

impl Engine {
    /// Create a new engine tracking the aggregates described by `schema`, with no retention
    /// limit — every bucket is kept forever. Use [`Engine::with_retention`] to bound memory use
    /// instead.
    pub fn new(schema: Schema) -> Self {
        Self::with_retention(schema, Retention::new())
    }

    /// Create a new engine tracking the aggregates described by `schema`, discarding buckets
    /// older than `retention` allows for their level whenever [`Engine::prune`] is called.
    pub fn with_retention(schema: Schema, retention: Retention) -> Self {
        let schema_dimension_count = schema.dimension_count();
        let dictionaries = DimensionDictionaries::new(schema_dimension_count);

        let buckets = BucketLevel::ALL
            .into_iter()
            .map(|level| (level, BTreeMap::new()))
            .collect();
        Self {
            schema,
            dictionaries,
            buckets,
            retention,
            dirty: BTreeSet::new(),
            pruned_cutoff: [None; BucketLevel::ALL.len()],
            stats: IngestStats::default(),
            scratch_measures: Vec::new(),
            scratch_dimensions: Vec::new(),
            dictionary_exported: vec![0; schema_dimension_count],
            next_seal_seq: 0,
            source: EngineSource::new(),
        }
    }

    /// The schema every bucket in this engine is built from.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// This engine's current retention policy.
    pub fn retention(&self) -> Retention {
        self.retention
    }

    /// Replace this engine's retention policy. Takes effect on the next [`Engine::prune`] call —
    /// it does not retroactively discard anything by itself.
    pub fn set_retention(&mut self, retention: Retention) {
        self.retention = retention;
    }

    /// Validate raw measure inputs against the schema and write them into `out`.
    fn fill_measure_values<I>(
        schema: &Schema,
        values: I,
        out: &mut Vec<MeasureValue>,
    ) -> Result<(), IngestError>
    where
        I: IntoIterator,
        I::Item: Into<MeasureValue>,
    {
        out.clear();
        out.extend(values.into_iter().map(Into::into));

        if out.len() != schema.measure_count() {
            return Err(IngestError::MeasureCount {
                expected: schema.measure_count(),
                actual: out.len(),
            });
        }

        for (definition, value) in schema.measures().zip(out.iter()) {
            let actual = value.data_type();

            if actual != definition.data_type {
                return Err(IngestError::MeasureType {
                    id: definition.id,
                    name: definition.name.clone(),
                    expected: definition.data_type,
                    actual,
                });
            }
        }

        Ok(())
    }

    /// Number of items `values` yields, without interning anything. Exact-length iterators
    /// (arrays, slices, `Vec`s) are not consumed at all.
    fn count_dimension_values<I>(values: I) -> usize
    where
        I: IntoIterator,
    {
        let iter = values.into_iter();
        match iter.size_hint() {
            (lower, Some(upper)) if lower == upper => upper,
            _ => iter.count(),
        }
    }

    /// Validate raw dimension string values against the schema, interning each one, and write
    /// the resulting ids into `out`.
    ///
    /// Nothing is interned unless the number of values is right, so malformed input can never
    /// grow the dictionaries. Exact-length iterators (arrays, slices, `Vec`s) are checked from
    /// their length alone; for any other iterator the values are collected first, which costs one
    /// allocation. Exact-length iterators must report a correct `size_hint`, as `ExactSizeIterator`
    /// requires.
    fn fill_dimension_values<I>(
        schema: &Schema,
        dictionaries: &mut DimensionDictionaries,
        values: I,
        out: &mut Vec<DimensionValueId>,
    ) -> Result<(), IngestError>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let expected = schema.dimension_count();
        let iter = values.into_iter();

        out.clear();
        if let (lower, Some(upper)) = iter.size_hint()
            && lower == upper
        {
            if upper != expected {
                return Err(IngestError::DimensionCount {
                    expected,
                    actual: upper,
                });
            }
            for (index, value) in iter.enumerate() {
                out.push(dictionaries.get_or_insert(DimensionId(index as u8), value.as_ref()));
            }
            return Ok(());
        }

        let items: Vec<I::Item> = iter.collect();
        if items.len() != expected {
            return Err(IngestError::DimensionCount {
                expected,
                actual: items.len(),
            });
        }
        for (index, value) in items.iter().enumerate() {
            out.push(dictionaries.get_or_insert(DimensionId(index as u8), value.as_ref()));
        }
        Ok(())
    }

    /// Resolve an interned dimension value id back to the string it was ingested as.
    ///
    /// Returns `None` if `dim` isn't a dimension in this engine's schema, or if `id` was never
    /// issued by this engine.
    pub fn resolve_dimension_value(&self, dim: DimensionId, id: DimensionValueId) -> Option<&str> {
        self.dictionaries.resolve(dim, id)
    }

    /// Fold one raw sample into the appropriate second bucket, creating it if necessary.
    ///
    /// This is the only entry point for raw data. Coarser levels are not touched here; call
    /// [`Engine::rollup`] to propagate the change upward. A sample that is older than the
    /// retention window is not an error: it is folded into whichever levels still cover its
    /// time (see [`Engine::ingest_with_outcome`] to find out which case applied).
    pub fn ingest<M, D>(
        &mut self,
        timestamp: DateTime<Utc>,
        measures: M,
        dimensions: D,
    ) -> Result<(), IngestError>
    where
        M: IntoIterator,
        M::Item: Into<MeasureValue>,
        D: IntoIterator,
        D::Item: AsRef<str>,
    {
        self.ingest_with_outcome(timestamp, measures, dimensions)
            .map(|_| ())
    }

    /// Like [`Engine::ingest`], additionally reporting how the sample was placed.
    ///
    /// Errors are reserved for malformed input (wrong measure or dimension count, wrong
    /// measure type); lateness is reported through [`IngestOutcome`], never as an error.
    pub fn ingest_with_outcome<M, D>(
        &mut self,
        timestamp: DateTime<Utc>,
        measures: M,
        dimensions: D,
    ) -> Result<IngestOutcome, IngestError>
    where
        M: IntoIterator,
        M::Item: Into<MeasureValue>,
        D: IntoIterator,
        D::Item: AsRef<str>,
    {
        let mut measure_buf = std::mem::take(&mut self.scratch_measures);
        let mut dimension_buf = std::mem::take(&mut self.scratch_dimensions);
        let result = self.ingest_buffers(
            timestamp,
            measures,
            dimensions,
            &mut measure_buf,
            &mut dimension_buf,
        );
        self.scratch_measures = measure_buf;
        self.scratch_dimensions = dimension_buf;
        result
    }

    fn ingest_buffers<M, D>(
        &mut self,
        timestamp: DateTime<Utc>,
        measures: M,
        dimensions: D,
        measure_buf: &mut Vec<MeasureValue>,
        dimension_buf: &mut Vec<DimensionValueId>,
    ) -> Result<IngestOutcome, IngestError>
    where
        M: IntoIterator,
        M::Item: Into<MeasureValue>,
        D: IntoIterator,
        D::Item: AsRef<str>,
    {
        Self::fill_measure_values(&self.schema, measures, measure_buf)?;

        let start = BucketLevel::Second.truncate(timestamp);
        let outcome = self.classify(start);
        if outcome == IngestOutcome::Dropped {
            // The sample is discarded, so it must not leave anything behind. Still check its
            // shape, so that malformed input is an error whatever its age, but intern nothing:
            // otherwise stale samples with unbounded identifiers would grow the dictionaries
            // forever.
            let expected = self.schema.dimension_count();
            let actual = Self::count_dimension_values(dimensions);
            if actual != expected {
                return Err(IngestError::DimensionCount { expected, actual });
            }
            self.stats.dropped += 1;
            return Ok(outcome);
        }

        Self::fill_dimension_values(
            &self.schema,
            &mut self.dictionaries,
            dimensions,
            dimension_buf,
        )?;
        match outcome {
            IngestOutcome::Applied => self.stats.applied += 1,
            IngestOutcome::LateFolded => self.stats.late_folded += 1,
            IngestOutcome::Dropped => unreachable!("handled above"),
        }

        let second_buckets = self
            .buckets
            .get_mut(&BucketLevel::Second)
            .expect("Second level always present");
        second_buckets
            .entry(start)
            .or_insert_with(|| Bucket::new(BucketLevel::Second, start))
            .update_slices(dimension_buf, measure_buf, &self.schema);

        self.dirty.insert(start);

        Ok(outcome)
    }

    /// Counters of how every sample ingested so far was placed.
    pub fn stats(&self) -> IngestStats {
        self.stats
    }

    /// `true` if folding into `level` would be pointless because the bucket containing `start`
    /// ends at or before that level's pruned cutoff.
    fn below_floor(&self, level: BucketLevel, start: DateTime<Utc>) -> bool {
        match self.pruned_cutoff[level as usize] {
            None => false,
            // `start` is already a second boundary here, so skip the generic truncate.
            Some(cutoff) if level == BucketLevel::Second => level.bucket_end(start) <= cutoff,
            Some(cutoff) => level.bucket_end(level.truncate(start)) <= cutoff,
        }
    }

    /// Decide how a sample falling into the second bucket at `start` will be placed.
    fn classify(&self, start: DateTime<Utc>) -> IngestOutcome {
        if self.pruned_cutoff[BucketLevel::Second as usize].is_none()
            || !self.below_floor(BucketLevel::Second, start)
        {
            return IngestOutcome::Applied;
        }
        let covered = BucketLevel::ALL[1..]
            .iter()
            .any(|&level| !self.below_floor(level, start));
        if covered {
            IngestOutcome::LateFolded
        } else {
            IngestOutcome::Dropped
        }
    }

    /// Fold a batch of samples in one call.
    pub fn ingest_all<I, M, D>(&mut self, samples: I) -> Result<(), IngestError>
    where
        I: IntoIterator<Item = (DateTime<Utc>, M, D)>,
        M: IntoIterator,
        M::Item: Into<MeasureValue>,
        D: IntoIterator,
        D::Item: AsRef<str>,
    {
        for (timestamp, measures, dimensions) in samples {
            self.ingest(timestamp, measures, dimensions)?;
        }

        Ok(())
    }

    /// Fold everything ingested since the last call into every coarser level.
    ///
    /// Each second bucket's pending delta (the samples it absorbed since it was last folded) is
    /// detached and merged exactly once into the Minute, Hour, Day, Week, Month and Year
    /// buckets containing it, creating them as needed. A coarser level whose bucket for that
    /// time has already been pruned past its retention cutoff is skipped.
    ///
    /// Cost is proportional to the amount of *new* data, not to the size of the affected
    /// coarser buckets, and merging only ever adds state, so a late sample landing in an
    /// already-folded second contributes only itself.
    ///
    /// This method always leaves nothing pending when it returns, which is what lets
    /// [`Engine::prune`] safely discard any bucket without consulting its parents or children.
    pub fn rollup(&mut self) {
        let dirty = std::mem::take(&mut self.dirty);
        for start in dirty {
            let Some(delta) = self
                .buckets
                .get_mut(&BucketLevel::Second)
                .and_then(|seconds| seconds.get_mut(&start))
                .and_then(Bucket::take_delta)
            else {
                continue;
            };
            self.fold_delta(&delta);
        }
    }

    /// Detach everything pending, *without* folding it into this engine's coarser levels, as an
    /// owned [`SealedBatch`] another thread can apply to a [`crate::pipeline::RollupEngine`].
    ///
    /// This is the cheap half of a rollup -- it moves data, it does not merge any -- so the
    /// thread that owns the engine only pays for it, while the merging work happens elsewhere,
    /// concurrently with further ingestion. After sealing, this engine's own coarser levels
    /// stay empty: query the `RollupEngine` for them. (Use [`Engine::rollup`] instead for the
    /// single-threaded, in-place flavour; do not mix the two on one engine.)
    ///
    /// Batches carry a sequence number and must be applied in the order they were sealed.
    pub fn seal(&mut self) -> SealedBatch {
        let dirty = std::mem::take(&mut self.dirty);
        let mut deltas = Vec::with_capacity(dirty.len());
        if let Some(seconds) = self.buckets.get_mut(&BucketLevel::Second) {
            for start in dirty {
                if let Some(delta) = seconds.get_mut(&start).and_then(Bucket::take_delta) {
                    deltas.push(delta);
                }
            }
        }

        let mut dictionary = Vec::new();
        for (index, dict) in self.dictionaries.dictionaries.iter().enumerate() {
            let from = self.dictionary_exported[index];
            if dict.len() > from {
                dictionary.push(DictionaryUpdate {
                    dimension: DimensionId(index as u8),
                    first_id: from as DimensionValueId,
                    names: dict.names_from(from).to_vec(),
                });
                self.dictionary_exported[index] = dict.len();
            }
        }

        let seq = self.next_seal_seq;
        self.next_seal_seq += 1;
        SealedBatch {
            source: self.source.id(),
            seq,
            schema: self.schema.clone(),
            deltas,
            dictionary,
        }
    }

    /// Merge one detached delta into every coarser level that still covers its time.
    fn fold_delta(&mut self, delta: &Bucket) {
        for &level in &BucketLevel::ALL[1..] {
            if self.below_floor(level, delta.start()) {
                continue;
            }
            let start = level.truncate(delta.start());
            self.buckets
                .get_mut(&level)
                .expect("every level is always present")
                .entry(start)
                .or_insert_with(|| Bucket::new(level, start))
                .merge(delta);
        }
    }

    /// Look up a single bucket by level and exact start time.
    ///
    /// `start` must already be truncated to `level` (e.g. via [`BucketLevel::truncate`]) to
    /// match; this mirrors how buckets are keyed internally.
    pub fn bucket(&self, level: BucketLevel, start: DateTime<Utc>) -> Option<&Bucket> {
        self.buckets.get(&level)?.get(&start)
    }

    /// Iterate over every bucket currently stored at `level`, in chronological order.
    pub fn buckets(&self, level: BucketLevel) -> impl Iterator<Item = &Bucket> {
        self.buckets[&level].values()
    }

    /// How many buckets are currently stored at `level`.
    pub fn bucket_count(&self, level: BucketLevel) -> usize {
        self.buckets[&level].len()
    }

    /// Merge every matching bucket into one total [`AggregateSet`].
    ///
    /// This preserves the original, non-grouped query behavior: all dimension
    /// groups are merged together. For a grouped query use [`Self::query_range_grouped`].
    pub fn query_range(
        &self,
        level: BucketLevel,
        range_start: DateTime<Utc>,
        range_end: DateTime<Utc>,
        measure: MeasureId,
    ) -> Result<AggregateSet, SchemaError> {
        level_ops::query_range(
            &self.schema,
            level_ops::overlapping(&self.buckets[&level], level, range_start, range_end),
            range_start,
            range_end,
            measure,
        )
    }

    /// Query a time range and group the result by the dimensions selected by `group_by`.
    ///
    /// Buckets store complete dimension keys. The query projects those keys onto
    /// `group_by` and merges aggregate states having the same projected key.
    ///
    /// An empty mask produces one empty [`DimensionKey`] containing the total
    /// across all groups.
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
            level_ops::overlapping(&self.buckets[&level], level, range_start, range_end),
            range_start,
            range_end,
            measure,
            group_by,
        )
    }

    /// Like [`Self::query_range_grouped`], but keyed by the dimension *strings* (ordered like
    /// `group_by`) instead of engine-local ids. Results from several engines -- e.g. shards --
    /// can be combined with [`crate::pipeline::merge_grouped_by_value`].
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

    /// Discard buckets older than their level's configured [`Retention`] window.
    ///
    /// For each level with a retention limit set, "older" is measured from the newest bucket
    /// currently stored *at that level* — not from wall-clock time — so this works the same way
    /// for live ingestion and for replaying historical data (see [`Retention::keep`]). Levels
    /// with no configured limit, and levels with no buckets yet, are left untouched.
    ///
    /// This is deliberately not called automatically by [`Engine::rollup`]: rollups only ever
    /// merge state (never deleting anything), while `prune` is the one place data actually
    /// leaves the engine. Call it explicitly on whatever schedule suits your workload —
    /// typically right after `rollup`.
    ///
    /// A second bucket that still holds a pending delta is never discarded, even if it is past
    /// its retention cutoff: pruning it before [`Engine::rollup`] has folded it upward would
    /// permanently lose its contribution to every coarser level. Every other bucket can go
    /// regardless of its neighbours, because parents are never rebuilt from children.
    /// Serializes the buckets, dictionaries, retention floors and ingest counters.
    ///
    /// Fails with [`StateError::PendingDeltas`] if samples were ingested since the last
    /// [`rollup`](Self::rollup) or [`seal`](Self::seal). [`Retention`] is configuration and is
    /// not written. See [`crate::codec`].
    pub fn encode_state(&self) -> Result<Vec<u8>, StateError> {
        if !self.dirty.is_empty() {
            return Err(StateError::PendingDeltas);
        }
        let mut out = codec::header(Kind::Engine, &self.schema);
        for dictionary in &self.dictionaries.dictionaries {
            codec::put_names(&mut out, dictionary.len(), dictionary.names_from(0));
        }
        codec::put_floors(&mut out, &self.pruned_cutoff);
        put_u64(&mut out, self.stats.applied);
        put_u64(&mut out, self.stats.late_folded);
        put_u64(&mut out, self.stats.dropped);
        for buckets in self.buckets.values() {
            put_u64(&mut out, buckets.len() as u64);
            for bucket in buckets.values() {
                bucket.encode(&mut out)?;
            }
        }
        Ok(codec::seal_checksum(out))
    }

    /// Rebuilds an engine from [`encode_state`](Self::encode_state).
    ///
    /// The result is a new source: its first [`seal`](Self::seal) exports the whole dictionary,
    /// and its deltas hold only samples ingested after the restore.
    pub fn restore(schema: Schema, retention: Retention, bytes: &[u8]) -> Result<Self, StateError> {
        let mut input = codec::open(Kind::Engine, &schema, bytes)?;
        let mut engine = Engine::with_retention(schema, retention);
        for dictionary in &mut engine.dictionaries.dictionaries {
            for (index, name) in input.names()?.into_iter().enumerate() {
                if dictionary.get_or_insert(name) as usize != index {
                    return Err(StateError::Malformed("duplicate dimension value"));
                }
            }
        }
        engine.pruned_cutoff = input.floors()?;
        engine.stats = IngestStats {
            applied: input.u64()?,
            late_folded: input.u64()?,
            dropped: input.u64()?,
        };
        let lens: Vec<usize> = engine
            .dictionaries
            .dictionaries
            .iter()
            .map(|d| d.len())
            .collect();
        for level in BucketLevel::ALL {
            let buckets = engine
                .buckets
                .get_mut(&level)
                .expect("every level is always present");
            for _ in 0..input.count(16)? {
                let bucket = Bucket::decode(level, &engine.schema, &lens, &mut input)?;
                if buckets.insert(bucket.start(), bucket).is_some() {
                    return Err(StateError::Malformed("duplicate bucket"));
                }
            }
        }
        input.finish()?;
        Ok(engine)
    }

    pub fn prune(&mut self) {
        for level in BucketLevel::ALL {
            let Some(max_age) = self.retention.max_age_for(level) else {
                continue;
            };
            let buckets_at_level = self
                .buckets
                .get_mut(&level)
                .expect("every level is always present");

            if let Some(cutoff) = level_ops::prune_level(buckets_at_level, level, max_age, |b| b) {
                let floor = &mut self.pruned_cutoff[level as usize];
                *floor = Some(floor.map_or(cutoff, |existing| existing.max(cutoff)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggregate_set::Schema;
    use crate::aggregates::{Count, Sum};
    use chrono::{Duration as ChronoDuration, TimeZone};

    fn schema() -> Schema {
        let mut builder = Schema::builder();
        builder
            .dimension("host")
            .measure("value")
            .with::<Sum<f64>>()
            .with_any::<Count>();
        builder.build().unwrap()
    }

    #[test]
    fn resolve_dimension_value_round_trips() {
        let mut engine = Engine::new(schema());
        let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 5, 0).unwrap();
        engine.ingest(t0, [1.0], ["a"]).unwrap();
        engine.ingest(t0, [1.0], ["b"]).unwrap();

        let dim = DimensionId(0);
        let bucket = engine.bucket(BucketLevel::Second, t0).unwrap();
        let mut names: Vec<_> = bucket
            .groups()
            .map(|(key, _)| {
                engine
                    .resolve_dimension_value(dim, key.values()[0])
                    .unwrap()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["a", "b"]);

        // Unknown dimension and never-issued value id both return None rather than panicking.
        assert!(engine.resolve_dimension_value(DimensionId(9), 0).is_none());
        assert!(engine.resolve_dimension_value(dim, 999).is_none());
    }

    #[test]
    fn rollup_is_a_noop_with_nothing_dirty() {
        let mut engine = Engine::new(schema());
        let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 5, 0).unwrap();
        engine.ingest(t0, [1.0], ["a"]).unwrap();
        engine.rollup();
        engine.rollup(); // nothing new since the first call

        let minute_start = BucketLevel::Minute.truncate(t0);
        let (_, sets) = engine
            .bucket(BucketLevel::Minute, minute_start)
            .unwrap()
            .groups()
            .next()
            .unwrap();
        assert_eq!(sets[0].get::<Sum<f64>>().unwrap().value(), 1.0);
    }

    #[test]
    fn late_update_to_an_already_rolled_up_second_still_propagates() {
        let mut engine = Engine::new(schema());
        let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 5, 0).unwrap();
        engine.ingest(t0, [1.0], ["a"]).unwrap();
        engine.rollup();

        // Lands in the *same* second bucket, after it's already been rolled up once.
        engine.ingest(t0, [4.0], ["a"]).unwrap();
        engine.rollup();

        let minute_start = BucketLevel::Minute.truncate(t0);
        let (_, sets) = engine
            .bucket(BucketLevel::Minute, minute_start)
            .unwrap()
            .groups()
            .next()
            .unwrap();
        assert_eq!(sets[0].get::<Sum<f64>>().unwrap().value(), 5.0);
        assert_eq!(sets[0].get::<Count>().unwrap().value(), 2);
    }

    #[test]
    fn pruning_an_already_merged_child_does_not_erase_its_contribution_upstream() {
        let policy = Retention::new().keep(BucketLevel::Second, ChronoDuration::seconds(0));
        let mut engine = Engine::with_retention(schema(), policy);
        let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 5, 0).unwrap();
        engine.ingest(t0, [7.0], ["a"]).unwrap();
        engine.rollup();
        engine.prune();
        assert_eq!(engine.bucket_count(BucketLevel::Second), 0);

        // Nothing dirty at Second anymore, so Minute is left alone rather than rebuilt from the
        // now-empty surviving seconds.
        engine.rollup();
        let minute_start = BucketLevel::Minute.truncate(t0);
        let (_, sets) = engine
            .bucket(BucketLevel::Minute, minute_start)
            .unwrap()
            .groups()
            .next()
            .unwrap();
        assert_eq!(sets[0].get::<Sum<f64>>().unwrap().value(), 7.0);
    }

    #[test]
    fn day_fans_out_to_week_and_month_incrementally() {
        let mut engine = Engine::new(schema());
        let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 5, 0).unwrap();
        engine.ingest(t0, [2.0], ["a"]).unwrap();
        engine.rollup();
        assert!(
            engine
                .bucket(BucketLevel::Week, BucketLevel::Week.truncate(t0))
                .is_some()
        );
        assert!(
            engine
                .bucket(BucketLevel::Month, BucketLevel::Month.truncate(t0))
                .is_some()
        );
    }

    #[test]
    fn pruning_before_rollup_does_not_lose_dirty_data() {
        let policy = Retention::new().keep(BucketLevel::Second, ChronoDuration::seconds(0));
        let mut engine = Engine::with_retention(schema(), policy);
        let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 5, 0).unwrap();
        engine.ingest(t0, [3.0], ["a"]).unwrap();

        // prune() called before rollup(): the Second bucket is still dirty, so it must survive
        // even though it's already past its (zero-length) retention window.
        engine.prune();
        assert_eq!(engine.bucket_count(BucketLevel::Second), 1);

        engine.rollup();
        engine.prune();
        // Now that it's been rolled up, prune() can safely remove it.
        assert_eq!(engine.bucket_count(BucketLevel::Second), 0);

        let minute_start = BucketLevel::Minute.truncate(t0);
        let (_, sets) = engine
            .bucket(BucketLevel::Minute, minute_start)
            .unwrap()
            .groups()
            .next()
            .unwrap();
        assert_eq!(sets[0].get::<Sum<f64>>().unwrap().value(), 3.0);
    }

    #[test]
    fn re_dirtied_child_is_not_double_counted_after_child_pruning() {
        let policy = Retention::new().keep(BucketLevel::Second, ChronoDuration::seconds(5));
        let mut engine = Engine::with_retention(schema(), policy);
        let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 0, 0).unwrap();
        let t20 = t0 + ChronoDuration::seconds(20);

        engine.ingest(t0, [10.0], ["a"]).unwrap();
        engine.rollup();
        engine.ingest(t20, [20.0], ["a"]).unwrap();
        engine.prune();
        engine.rollup();

        // The t20 second bucket survives, was already rolled up, and now receives more data.
        engine.ingest(t20, [5.0], ["a"]).unwrap();
        engine.rollup();

        let minute_start = BucketLevel::Minute.truncate(t0);
        let (_, sets) = engine
            .bucket(BucketLevel::Minute, minute_start)
            .unwrap()
            .groups()
            .next()
            .unwrap();
        assert_eq!(sets[0].get::<Sum<f64>>().unwrap().value(), 35.0);
        assert_eq!(sets[0].get::<Count>().unwrap().value(), 3);
    }

    /// An engine in which a sample at `old` is older than the retention window of *every*
    /// level, so ingesting it yields `IngestOutcome::Dropped`.
    fn engine_that_drops_samples_older_than_2020() -> (Engine, DateTime<Utc>) {
        let retention = Retention::new()
            .keep(BucketLevel::Second, ChronoDuration::seconds(10))
            .keep(BucketLevel::Minute, ChronoDuration::minutes(10))
            .keep(BucketLevel::Hour, ChronoDuration::hours(2))
            .keep(BucketLevel::Day, ChronoDuration::days(2))
            .keep(BucketLevel::Week, ChronoDuration::weeks(2))
            .keep(BucketLevel::Month, ChronoDuration::days(60))
            .keep(BucketLevel::Year, ChronoDuration::days(365));
        let mut engine = Engine::with_retention(schema(), retention);
        let old = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
        let new = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();

        // Create buckets at every level, move far into the future, and prune them all away so
        // that every level has a retention floor above `old`.
        engine.ingest(old, [1.0], ["seed-old"]).unwrap();
        engine.rollup();
        engine.ingest(new, [1.0], ["seed-new"]).unwrap();
        engine.rollup();
        engine.prune();
        (engine, old)
    }

    fn interned_values(engine: &Engine) -> usize {
        engine.dictionaries.dictionaries[0].len()
    }

    #[test]
    fn dropped_samples_do_not_intern_dimension_strings() {
        let (mut engine, old) = engine_that_drops_samples_older_than_2020();
        let before = interned_values(&engine);

        for customer in 0..1000 {
            let outcome = engine
                .ingest_with_outcome(old, [1.0], [format!("customer-{customer}")])
                .unwrap();
            assert_eq!(outcome, IngestOutcome::Dropped);
        }

        assert_eq!(
            interned_values(&engine),
            before,
            "dropped samples grew the dictionary"
        );
        assert_eq!(engine.stats().dropped, 1000);
    }

    #[test]
    fn dropped_samples_are_still_validated() {
        let (mut engine, old) = engine_that_drops_samples_older_than_2020();
        let before = interned_values(&engine);

        // Wrong dimension count and wrong measure count are errors even for a stale sample.
        assert!(matches!(
            engine.ingest(old, [1.0], ["a", "b"]),
            Err(IngestError::DimensionCount {
                expected: 1,
                actual: 2
            })
        ));
        assert!(matches!(
            engine.ingest(old, [1.0], Vec::<&str>::new()),
            Err(IngestError::DimensionCount {
                expected: 1,
                actual: 0
            })
        ));
        assert!(matches!(
            engine.ingest(old, [1.0, 2.0], ["a"]),
            Err(IngestError::MeasureCount { .. })
        ));
        assert_eq!(interned_values(&engine), before);
        assert_eq!(engine.stats().dropped, 0, "errors are not counted as drops");
    }

    #[test]
    fn malformed_dimension_counts_do_not_intern_anything() {
        let mut engine = Engine::new(schema());
        let t = Utc.with_ymd_and_hms(2026, 3, 15, 10, 0, 0).unwrap();

        // `filter` hides the length, so the engine cannot reject the sample from the size hint.
        let too_many = ["x", "y"].into_iter().filter(|_| true);
        assert!(matches!(
            engine.ingest(t, [1.0], too_many),
            Err(IngestError::DimensionCount {
                expected: 1,
                actual: 2
            })
        ));
        let too_few = Vec::<&str>::new().into_iter().filter(|_| true);
        assert!(matches!(
            engine.ingest(t, [1.0], too_few),
            Err(IngestError::DimensionCount {
                expected: 1,
                actual: 0
            })
        ));
        assert_eq!(
            interned_values(&engine),
            0,
            "a rejected sample grew the dictionary"
        );

        // A well-formed sample through the same kind of iterator still works.
        engine
            .ingest(t, [1.0], ["only"].into_iter().filter(|_| true))
            .unwrap();
        assert_eq!(interned_values(&engine), 1);
    }

    #[test]
    fn late_sample_after_child_pruning_does_not_erase_earlier_pruned_data() {
        let policy = Retention::new().keep(BucketLevel::Second, ChronoDuration::seconds(5));
        let mut engine = Engine::with_retention(schema(), policy);
        let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 0, 0).unwrap();

        // 1. Ingest sample at t0 and rollup into Minute
        engine.ingest(t0, [10.0], ["a"]).unwrap();
        engine.rollup();

        let minute_start = BucketLevel::Minute.truncate(t0);
        let (_, sets) = engine
            .bucket(BucketLevel::Minute, minute_start)
            .unwrap()
            .groups()
            .next()
            .unwrap();
        assert_eq!(sets[0].get::<Sum<f64>>().unwrap().value(), 10.0);

        // 2. Advance time and prune Second bucket at t0
        engine
            .ingest(t0 + ChronoDuration::seconds(20), [20.0], ["a"])
            .unwrap();
        engine.prune();
        assert_eq!(engine.bucket_count(BucketLevel::Second), 1);
        assert!(engine.bucket(BucketLevel::Second, t0).is_none());

        // 3. Rollup the new sample (which lands in the same Minute bucket).
        // The Minute bucket must retain the earlier 10.0 and add the new 20.0.
        engine.rollup();
        let (_, sets) = engine
            .bucket(BucketLevel::Minute, minute_start)
            .unwrap()
            .groups()
            .next()
            .unwrap();
        assert_eq!(sets[0].get::<Sum<f64>>().unwrap().value(), 30.0);
        assert_eq!(sets[0].get::<Count>().unwrap().value(), 2);
    }
}
