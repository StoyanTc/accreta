//! Time windows ([`Bucket`]) organized into a fixed hierarchy of granularities
//! ([`BucketLevel`]).

use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc, Weekday};

use crate::aggregate_set::{AggregateSet, Schema};
use crate::codec::{Reader, put_u64};
use crate::dimensions::{DimensionKey, DimensionValueId, FastMap};
use crate::errors::StateError;
use crate::measures::MeasureValue;
use crate::sample::Sample;

/// A granularity in the bucket hierarchy, from finest to coarsest.
///
/// The hierarchy is fixed (`Second -> Minute -> Hour -> Day -> Week/Month -> Year`); what's
/// extensible is the *set of aggregates* each bucket at each level tracks (see
/// [`crate::aggregate_set`]), not the levels themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BucketLevel {
    /// One-second buckets, the finest granularity. Raw samples are folded in here.
    Second,
    /// One-minute buckets, rolled up from [`BucketLevel::Second`].
    Minute,
    /// One-hour buckets, rolled up from [`BucketLevel::Minute`].
    Hour,
    /// One-day buckets, rolled up from [`BucketLevel::Hour`].
    Day,
    /// One-week (Monday-start) buckets, rolled up from [`BucketLevel::Day`].
    Week,
    /// One-month buckets, rolled up from [`BucketLevel::Day`].
    Month,
    /// One-year buckets, the coarsest granularity, rolled up from
    /// [`BucketLevel::Month`].
    Year,
}

impl BucketLevel {
    /// Every level, from finest to coarsest. Rollups always proceed in this order.
    pub const ALL: [BucketLevel; 7] = [
        BucketLevel::Second,
        BucketLevel::Minute,
        BucketLevel::Hour,
        BucketLevel::Day,
        BucketLevel::Week,
        BucketLevel::Month,
        BucketLevel::Year,
    ];

    pub fn rollup_targets(self) -> &'static [BucketLevel] {
        match self {
            BucketLevel::Second => &[BucketLevel::Minute],
            BucketLevel::Minute => &[BucketLevel::Hour],
            BucketLevel::Hour => &[BucketLevel::Day],
            BucketLevel::Day => &[BucketLevel::Week, BucketLevel::Month],
            BucketLevel::Week => &[],
            BucketLevel::Month => &[BucketLevel::Year],
            BucketLevel::Year => &[],
        }
    }

    /// Truncate a timestamp down to the start of the bucket at this level that contains it.
    ///
    /// Weeks start on Monday (ISO 8601).
    pub fn truncate(self, dt: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            BucketLevel::Second => dt.with_nanosecond(0).expect("valid truncation to second"),
            BucketLevel::Minute => dt
                .with_second(0)
                .and_then(|d| d.with_nanosecond(0))
                .expect("valid truncation to minute"),
            BucketLevel::Hour => dt
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .expect("valid truncation to hour"),
            BucketLevel::Day => Utc
                .with_ymd_and_hms(dt.year(), dt.month(), dt.day(), 0, 0, 0)
                .single()
                .expect("valid truncation to day"),
            BucketLevel::Week => {
                let iso_week_monday = dt.date_naive().week(Weekday::Mon).first_day();
                Utc.with_ymd_and_hms(
                    iso_week_monday.year(),
                    iso_week_monday.month(),
                    iso_week_monday.day(),
                    0,
                    0,
                    0,
                )
                .single()
                .expect("valid truncation to week")
            }
            BucketLevel::Month => Utc
                .with_ymd_and_hms(dt.year(), dt.month(), 1, 0, 0, 0)
                .single()
                .expect("valid truncation to month"),
            BucketLevel::Year => Utc
                .with_ymd_and_hms(dt.year(), 1, 1, 0, 0, 0)
                .single()
                .expect("valid truncation to year"),
        }
    }

    /// The bucket at this level that `child_start` (already truncated to the child level below
    /// this one) rolls up into.
    pub fn parent_start(self, child_start: DateTime<Utc>) -> DateTime<Utc> {
        self.truncate(child_start)
    }

    /// The (exclusive) end of the bucket at this level that starts at `start`.
    ///
    /// `start` must already be truncated to this level (e.g. via [`Self::truncate`]) — this is
    /// the same computation [`Bucket::end`] exposes for an existing bucket, factored out here so
    /// [`crate::engine::Engine::rollup`] can compute a *prospective* parent bucket's time span
    /// (to select its children) without constructing the bucket first.
    pub fn bucket_end(self, start: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            BucketLevel::Second => start + Duration::seconds(1),
            BucketLevel::Minute => start + Duration::minutes(1),
            BucketLevel::Hour => start + Duration::hours(1),
            BucketLevel::Day => start + Duration::days(1),
            BucketLevel::Week => start + Duration::weeks(1),
            BucketLevel::Month => {
                let (y, m) = if start.month() == 12 {
                    (start.year() + 1, 1)
                } else {
                    (start.year(), start.month() + 1)
                };
                Utc.with_ymd_and_hms(y, m, 1, 0, 0, 0)
                    .single()
                    .expect("valid month end")
            }
            BucketLevel::Year => Utc
                .with_ymd_and_hms(start.year() + 1, 1, 1, 0, 0, 0)
                .single()
                .expect("valid year end"),
        }
    }

    /// A reasonable upper-bound duration for one bucket at this level, used only for display /
    /// sanity-checking purposes (months and years are not fixed-length, so this is approximate
    /// for those two).
    pub fn approx_duration(self) -> Duration {
        match self {
            BucketLevel::Second => Duration::seconds(1),
            BucketLevel::Minute => Duration::minutes(1),
            BucketLevel::Hour => Duration::hours(1),
            BucketLevel::Day => Duration::days(1),
            BucketLevel::Week => Duration::weeks(1),
            BucketLevel::Month => Duration::days(30),
            BucketLevel::Year => Duration::days(365),
        }
    }
}

impl std::fmt::Display for BucketLevel {
    /// Writes the lowercase level name (`"second"`, `"minute"`, ...) — the exhaustive match still
    /// forces a compile error if a variant is ever added without updating this, but callers now
    /// get it for free through `{}`, `.to_string()`, `tracing` fields, error messages, etc.
    /// instead of a one-off `label()` method that only this crate knows how to call.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            BucketLevel::Second => "second",
            BucketLevel::Minute => "minute",
            BucketLevel::Hour => "hour",
            BucketLevel::Day => "day",
            BucketLevel::Week => "week",
            BucketLevel::Month => "month",
            BucketLevel::Year => "year",
        };
        f.write_str(s)
    }
}

/// A single time window at a given [`BucketLevel`], containing one
/// [`AggregateSet`] per complete dimension combination.
///
/// Buckets deliberately store the *full* dimension key. This lets queries
/// choose an arbitrary `GROUP BY` projection later without materializing all
/// possible projections during ingestion.
///
/// # Pending deltas
///
/// A rollup must merge each contribution into the coarser levels exactly once, and aggregate
/// states such as `Min`, `Max` and sketches have no inverse (subtract) operation. So a bucket
/// that receives raw samples via [`Bucket::update`] keeps track of which part of its state has
/// not yet been *taken* by [`Bucket::take_delta`] -- its *pending delta* -- and hands out
/// exactly that part, once.
///
/// "Pending" always means "not taken yet". It is stored differently depending on the bucket's
/// state, so that the common case costs nothing extra:
///
/// | State | `taken_once` | `awaiting_take` | Where the pending delta is |
/// |---|---|---|---|
/// | Never taken, has samples | `false` | `true` | All of `groups` (nothing extra stored) |
/// | Taken, then updated again | `true` | `true` | In `since_take`: only what arrived after the last take |
/// | Taken, nothing new | `true` | `false` | Nowhere (empty) |
///
/// A bucket that was never taken is the normal case: ingest does a single hash lookup per
/// sample and stores nothing beyond the totals. `since_take` only exists for a bucket that
/// receives data *after* it was taken -- late or out-of-order samples, or a bucket that is
/// still accumulating while rollups run -- and it is independent of how old those samples are
/// in event time.
#[derive(Debug, Clone)]
pub struct Bucket {
    level: BucketLevel,
    start: DateTime<Utc>,
    /// The running totals: everything this bucket has ever absorbed. All read APIs expose this.
    groups: FastMap<DimensionKey, Vec<AggregateSet>>,
    /// `true` once [`Bucket::take_delta`] has been called on this bucket, or a merge made it
    /// clean. Until then every group in `groups` counts as pending.
    taken_once: bool,
    /// `true` while some contribution is waiting for the next [`Bucket::take_delta`].
    awaiting_take: bool,
    /// Contributions received since the last take; only used while `taken_once`. Boxed on
    /// purpose: it is `None` for nearly every bucket, and this keeps `Bucket` small.
    #[allow(clippy::box_collection)]
    since_take: Option<Box<FastMap<DimensionKey, Vec<AggregateSet>>>>,
}

impl Bucket {
    /// Create a new, empty bucket at `level` starting at `start`.
    pub fn new(level: BucketLevel, start: DateTime<Utc>) -> Self {
        Self {
            level,
            start,
            groups: FastMap::default(),
            taken_once: false,
            awaiting_take: false,
            since_take: None,
        }
    }

    /// The granularity of this bucket.
    pub fn level(&self) -> BucketLevel {
        self.level
    }

    /// The (inclusive) start of this bucket's time window.
    pub fn start(&self) -> DateTime<Utc> {
        self.start
    }

    /// The (exclusive) end of this bucket's time window, derived from
    /// [`Self::start`] and [`Self::level`].
    pub fn end(&self) -> DateTime<Utc> {
        self.level.bucket_end(self.start)
    }

    /// Read-only access to all dimension groups in this bucket.
    pub fn groups(&self) -> impl Iterator<Item = (&DimensionKey, &Vec<AggregateSet>)> {
        self.groups.iter()
    }

    /// Number of distinct full-dimension groups in this bucket.
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    /// Get one full-dimension group's aggregate state.
    pub fn group(&self, key: &DimensionKey) -> Option<&Vec<AggregateSet>> {
        self.groups.get(key)
    }

    /// `true` if this bucket holds raw-sample contributions that have not been taken by
    /// [`Self::take_delta`] yet (i.e. not folded into coarser levels).
    pub fn has_pending_delta(&self) -> bool {
        self.awaiting_take
    }

    fn empty_sets(schema: &Schema) -> Vec<AggregateSet> {
        schema
            .measure_ids()
            .map(|measure| {
                schema
                    .empty_set(measure)
                    .expect("measure ID must be valid for its schema")
            })
            .collect()
    }

    /// One hash lookup; the key is only built (and sets only allocated) for a new group.
    fn apply_sample(
        groups: &mut FastMap<DimensionKey, Vec<AggregateSet>>,
        dimensions: &[DimensionValueId],
        measures: &[MeasureValue],
        schema: &Schema,
    ) {
        match groups.get_mut(dimensions) {
            Some(sets) => {
                for set in sets {
                    set.update_values(measures);
                }
            }
            None => {
                let mut sets = Self::empty_sets(schema);
                for set in &mut sets {
                    set.update_values(measures);
                }
                groups.insert(DimensionKey::from_slice(dimensions), sets);
            }
        }
    }

    /// Fold all measures of a raw sample into its full-dimension group.
    pub fn update(&mut self, sample: &Sample, schema: &Schema) {
        self.update_slices(sample.dimensions.values(), sample.measures.values(), schema);
    }

    /// Allocation-free (for an existing group) form of [`Self::update`]: the group is looked up
    /// by borrowed slice and its key is only built when the group is new.
    pub(crate) fn update_slices(
        &mut self,
        dimensions: &[DimensionValueId],
        measures: &[MeasureValue],
        schema: &Schema,
    ) {
        if self.taken_once {
            // Data arriving after the bucket was already taken: record just this contribution
            // so the next take hands out only it.
            let since_take = self.since_take.get_or_insert_with(Default::default);
            Self::apply_sample(since_take, dimensions, measures, schema);
        }
        Self::apply_sample(&mut self.groups, dimensions, measures, schema);
        self.awaiting_take = true;
    }

    /// Detach the pending delta: everything folded in by [`Self::update`] since the last call
    /// (or since creation, on the first call), as a standalone bucket with the same level and
    /// start containing only those contributions.
    ///
    /// The running totals are untouched; only the bookkeeping is reset. Returns `None` if
    /// nothing is pending. The returned bucket is owned and `Send`, so it can be merged into
    /// coarser levels on another thread.
    pub fn take_delta(&mut self) -> Option<Bucket> {
        if !self.awaiting_take {
            return None;
        }

        let mut delta = Bucket::new(self.level, self.start);
        delta.taken_once = true;
        if self.taken_once {
            if let Some(since_take) = self.since_take.take() {
                delta.groups = *since_take;
            }
        } else {
            // First take: the whole bucket is the delta.
            delta.groups = self.groups.clone();
            self.taken_once = true;
        }
        self.awaiting_take = false;
        Some(delta)
    }

    /// A bucket that holds no raw contributions yet counts as already taken the moment it is
    /// merged into, so merged-in state (which was already counted wherever it came from) is
    /// never handed out by [`Self::take_delta`]. This is the case for every coarser-level
    /// bucket the engine builds.
    fn mark_taken_if_untouched(&mut self) {
        if !self.taken_once && !self.awaiting_take {
            self.taken_once = true;
        }
    }

    /// Consume this bucket, translating every group key through `remap` (one table per
    /// dimension, indexed by the source's local value id) and, if `rebase` is given, re-pointing
    /// every aggregate set at that schema instance. Only the groups are carried over: this is
    /// for contributions that are about to be merged into another bucket.
    ///
    /// # Panics
    ///
    /// If a key refers to a value id the table has no entry for (a batch that does not belong
    /// to the dictionary the table was built from).
    /// Writes the start and every group. Groups are sorted by key, so equal buckets give equal
    /// bytes. Delta tracking is not written: see [`Bucket::decode`].
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), StateError> {
        out.extend_from_slice(&self.start.timestamp().to_le_bytes());
        let mut groups: Vec<_> = self.groups.iter().collect();
        groups.sort_unstable_by(|a, b| a.0.values().cmp(b.0.values()));
        put_u64(out, groups.len() as u64);
        for (key, sets) in groups {
            for id in key.values() {
                out.extend_from_slice(&id.to_le_bytes());
            }
            for set in sets {
                set.encode_states(out)?;
            }
        }
        Ok(())
    }

    /// Reads a bucket whose contents count as already taken: the next delta holds only samples
    /// added after this point. `dictionary_lens` bounds the value ids of each dimension.
    pub(crate) fn decode(
        level: BucketLevel,
        schema: &Schema,
        dictionary_lens: &[usize],
        input: &mut Reader<'_>,
    ) -> Result<Bucket, StateError> {
        let start = input.timestamp()?;
        if level.truncate(start) != start {
            return Err(StateError::Malformed("bucket start is not aligned"));
        }
        let mut bucket = Bucket::new(level, start);
        bucket.taken_once = true;
        let group_count = input.count(4 * dictionary_lens.len())?;
        bucket.groups.reserve(group_count);
        for _ in 0..group_count {
            let mut key = Vec::with_capacity(dictionary_lens.len());
            for &len in dictionary_lens {
                let id = input.u32()?;
                if id as usize >= len {
                    return Err(StateError::Malformed("unknown dimension value id"));
                }
                key.push(id);
            }
            let sets = schema
                .measure_ids()
                .map(|measure| AggregateSet::decode_states(schema, measure, input))
                .collect::<Result<_, _>>()?;
            if bucket
                .groups
                .insert(DimensionKey::from_values(key), sets)
                .is_some()
            {
                return Err(StateError::Malformed("duplicate group"));
            }
        }
        Ok(bucket)
    }

    pub(crate) fn into_remapped(
        self,
        remap: &[Vec<DimensionValueId>],
        rebase: Option<&Schema>,
    ) -> Bucket {
        let mut out = Bucket::new(self.level, self.start);
        out.groups.reserve(self.groups.len());
        for (key, mut sets) in self.groups {
            debug_assert_eq!(key.values().len(), remap.len());
            let values = key
                .values()
                .iter()
                .zip(remap)
                .map(|(&id, table)| {
                    *table
                        .get(id as usize)
                        .expect("contribution refers to a value its source never exported")
                })
                .collect();
            if let Some(schema) = rebase {
                for set in &mut sets {
                    set.rebase(schema);
                }
            }
            out.groups.insert(DimensionKey::from_values(values), sets);
        }
        out
    }

    /// Merge all dimension groups from another bucket.
    ///
    /// The dimension key is preserved unchanged. This is what makes the
    /// second -> minute -> hour -> ... rollup hierarchy mergeable without raw
    /// samples.
    ///
    /// Merging into a bucket that only ever *merged* (the engine's coarser levels) creates no
    /// pending work, so such a bucket is never folded into its own parents. If the bucket has
    /// received raw samples via [`Self::update`] and has not been taken yet, the merged-in
    /// state simply joins that not-yet-taken state.
    pub fn merge(&mut self, other: &Bucket) {
        self.mark_taken_if_untouched();
        for (key, other_sets) in &other.groups {
            if let Some(sets) = self.groups.get_mut(key) {
                assert_eq!(sets.len(), other_sets.len());

                for (mine, theirs) in sets.iter_mut().zip(other_sets) {
                    mine.merge(theirs);
                }
            } else {
                self.groups.insert(key.clone(), other_sets.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s)
            .single()
            .unwrap()
            .with_nanosecond(500)
            .unwrap()
    }

    #[test]
    fn second_truncation_drops_nanoseconds() {
        let t = dt(2026, 3, 15, 10, 42, 37);
        assert_eq!(
            BucketLevel::Second.truncate(t),
            dt(2026, 3, 15, 10, 42, 37).with_nanosecond(0).unwrap()
        );
    }

    #[test]
    fn minute_truncation_drops_seconds() {
        let t = dt(2026, 3, 15, 10, 42, 37);
        assert_eq!(
            BucketLevel::Minute.truncate(t),
            dt(2026, 3, 15, 10, 42, 0).with_nanosecond(0).unwrap()
        );
    }

    #[test]
    fn hour_truncation_drops_minutes() {
        let t = dt(2026, 3, 15, 10, 42, 37);
        assert_eq!(
            BucketLevel::Hour.truncate(t),
            Utc.with_ymd_and_hms(2026, 3, 15, 10, 0, 0).unwrap()
        );
    }

    #[test]
    fn day_truncation_drops_time_of_day() {
        let t = dt(2026, 3, 15, 10, 42, 37);
        assert_eq!(
            BucketLevel::Day.truncate(t),
            Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn week_truncation_snaps_to_monday() {
        // 2026-03-15 is a Sunday.
        let sunday = dt(2026, 3, 15, 10, 0, 0);
        let monday = Utc.with_ymd_and_hms(2026, 3, 9, 0, 0, 0).unwrap();
        assert_eq!(BucketLevel::Week.truncate(sunday), monday);
    }

    #[test]
    fn month_truncation_snaps_to_first() {
        let t = dt(2026, 3, 15, 10, 0, 0);
        assert_eq!(
            BucketLevel::Month.truncate(t),
            Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn year_truncation_snaps_to_jan_first() {
        let t = dt(2026, 3, 15, 10, 0, 0);
        assert_eq!(
            BucketLevel::Year.truncate(t),
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn second_bucket_end_is_one_second_later() {
        let start = Utc.with_ymd_and_hms(2026, 3, 15, 10, 42, 37).unwrap();
        let bucket = Bucket::new(BucketLevel::Second, start);
        assert_eq!(
            bucket.end(),
            Utc.with_ymd_and_hms(2026, 3, 15, 10, 42, 38).unwrap()
        );
    }

    #[test]
    fn month_end_handles_december_rollover() {
        let dec_start = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let bucket = Bucket::new(BucketLevel::Month, dec_start);
        assert_eq!(
            bucket.end(),
            Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn bucket_end_agrees_with_level_bucket_end() {
        // Bucket::end() is now a thin wrapper over BucketLevel::bucket_end() — pin that down
        // explicitly so the two can never silently drift apart again.
        let start = Utc.with_ymd_and_hms(2026, 6, 30, 23, 0, 0).unwrap();
        let bucket = Bucket::new(BucketLevel::Day, start);
        assert_eq!(bucket.end(), BucketLevel::Day.bucket_end(start));
    }

    #[test]
    fn second_rolls_up_into_minute_only() {
        assert_eq!(BucketLevel::Second.rollup_targets(), &[BucketLevel::Minute]);
    }

    #[test]
    fn display_gives_lowercase_name() {
        assert_eq!(BucketLevel::Second.to_string(), "second");
        assert_eq!(BucketLevel::Minute.to_string(), "minute");
        assert_eq!(BucketLevel::Year.to_string(), "year");
    }

    // --- pending-delta bookkeeping: the three states documented on `Bucket` ---------------

    mod pending {
        use super::*;
        use crate::aggregates::{Count, Sum};

        fn schema() -> Schema {
            let mut builder = Schema::builder();
            builder
                .dimension("host")
                .measure("value")
                .with::<Sum<f64>>()
                .with_any::<Count>();
            builder.build().unwrap()
        }

        fn bucket() -> Bucket {
            Bucket::new(BucketLevel::Second, dt(2026, 3, 15, 10, 0, 0))
        }

        fn add(bucket: &mut Bucket, schema: &Schema, host: u32, value: f64) {
            bucket.update_slices(&[host], &[MeasureValue::from(value)], schema);
        }

        /// (sum, count) of one host's group in `bucket`.
        fn totals(bucket: &Bucket, host: u32) -> (f64, u64) {
            let sets = bucket.group(&DimensionKey::from_slice(&[host])).unwrap();
            (
                sets[0].get::<Sum<f64>>().unwrap().value(),
                sets[0].get::<Count>().unwrap().value(),
            )
        }

        #[test]
        fn never_taken_bucket_hands_out_everything_once() {
            let schema = schema();
            let mut b = bucket();
            assert!(!b.has_pending_delta());
            assert!(b.take_delta().is_none());

            add(&mut b, &schema, 0, 1.0);
            add(&mut b, &schema, 0, 2.0);
            add(&mut b, &schema, 1, 10.0);
            assert!(b.has_pending_delta());

            let delta = b.take_delta().unwrap();
            assert_eq!(totals(&delta, 0), (3.0, 2));
            assert_eq!(totals(&delta, 1), (10.0, 1));
            assert!(!b.has_pending_delta());
            assert!(b.take_delta().is_none(), "second take must find nothing");
            assert_eq!(totals(&b, 0), (3.0, 2), "totals are untouched by taking");
        }

        #[test]
        fn data_after_a_take_is_handed_out_alone_while_totals_keep_growing() {
            let schema = schema();
            let mut b = bucket();
            add(&mut b, &schema, 0, 1.0);
            b.take_delta().unwrap();

            // Same second, same event time: not "late" by timestamp, only by the take.
            add(&mut b, &schema, 0, 5.0);
            add(&mut b, &schema, 2, 7.0); // a brand-new group after the take

            let delta = b.take_delta().unwrap();
            assert_eq!(
                totals(&delta, 0),
                (5.0, 1),
                "only what arrived after the take"
            );
            assert_eq!(totals(&delta, 2), (7.0, 1));
            assert_eq!(totals(&b, 0), (6.0, 2));
            assert_eq!(totals(&b, 2), (7.0, 1));
            assert!(b.take_delta().is_none());
        }

        #[test]
        fn merged_in_state_is_never_pending() {
            let schema = schema();
            let mut source = bucket();
            add(&mut source, &schema, 0, 4.0);
            let delta = source.take_delta().unwrap();

            // A coarser-level bucket only ever merges, so it never has anything to take.
            let mut coarse = Bucket::new(BucketLevel::Minute, dt(2026, 3, 15, 10, 0, 0));
            coarse.merge(&delta);
            coarse.merge(&delta);
            assert!(!coarse.has_pending_delta());
            assert!(coarse.take_delta().is_none());
            assert_eq!(totals(&coarse, 0), (8.0, 2));
        }

        #[test]
        fn raw_data_after_merges_is_pending_without_the_merged_state() {
            let schema = schema();
            let mut source = bucket();
            add(&mut source, &schema, 0, 4.0);
            let delta = source.take_delta().unwrap();

            let mut b = Bucket::new(BucketLevel::Second, dt(2026, 3, 15, 10, 0, 0));
            b.merge(&delta); // counts as already taken
            add(&mut b, &schema, 0, 1.0);

            let pending = b.take_delta().unwrap();
            assert_eq!(
                totals(&pending, 0),
                (1.0, 1),
                "merged-in 4.0 must not be re-offered"
            );
            assert_eq!(totals(&b, 0), (5.0, 2));
        }
    }
}
