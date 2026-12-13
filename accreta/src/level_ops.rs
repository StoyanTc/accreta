//! Level-agnostic helpers shared by [`crate::engine::Engine`], [`crate::pipeline::RollupEngine`]
//! and [`crate::pipeline::RollupSnapshot`]: range scans, queries and retention pruning over a
//! `BTreeMap` of buckets, regardless of how each bucket is stored (by value or in an `Arc`).

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, Utc};

use crate::aggregate_set::{AggregateSet, Schema};
use crate::bucket::{Bucket, BucketLevel};
use crate::dimensions::{DimensionId, DimensionKey, DimensionMask, DimensionValueId};
use crate::errors::SchemaError;
use crate::measures::MeasureId;

/// Buckets of `map` that can overlap `[range_start, range_end)`, in chronological order.
///
/// Starts at the bucket containing `range_start` and stops at the first bucket starting at or
/// after `range_end`, so the cost is logarithmic in the number of buckets plus the number of
/// buckets actually in range, instead of a scan of every bucket at the level.
pub(crate) fn overlapping<V>(
    map: &BTreeMap<DateTime<Utc>, V>,
    level: BucketLevel,
    range_start: DateTime<Utc>,
    range_end: DateTime<Utc>,
) -> impl Iterator<Item = &V> {
    map.range(level.truncate(range_start)..)
        .take_while(move |(start, _)| **start < range_end)
        .map(|(_, bucket)| bucket)
}

pub(crate) fn query_range<'a>(
    schema: &Schema,
    buckets: impl Iterator<Item = &'a Bucket>,
    range_start: DateTime<Utc>,
    range_end: DateTime<Utc>,
    measure: MeasureId,
) -> Result<AggregateSet, SchemaError> {
    let mut acc = schema.empty_set(measure)?;

    for bucket in buckets {
        if bucket.start() < range_end && bucket.end() > range_start {
            for (_, sets) in bucket.groups() {
                let aggregates = sets
                    .get(measure.index())
                    .expect("bucket measure sets are aligned with schema");

                acc.merge(aggregates);
            }
        }
    }

    Ok(acc)
}

pub(crate) fn query_range_grouped<'a>(
    schema: &Schema,
    buckets: impl Iterator<Item = &'a Bucket>,
    range_start: DateTime<Utc>,
    range_end: DateTime<Utc>,
    measure: MeasureId,
    group_by: DimensionMask,
) -> Result<HashMap<DimensionKey, AggregateSet>, SchemaError> {
    // Validate the measure before doing any work.
    schema
        .measure(measure)
        .ok_or(SchemaError::InvalidMeasureId(measure))?;

    let mut result = HashMap::new();

    for bucket in buckets {
        if bucket.start() >= range_end || bucket.end() <= range_start {
            continue;
        }

        for (full_key, sets) in bucket.groups() {
            let aggregates = sets
                .get(measure.index())
                .expect("bucket measure sets are aligned with schema");

            let key = full_key.project(group_by);

            result
                .entry(key)
                .or_insert_with(|| {
                    schema
                        .empty_set(measure)
                        .expect("measure was validated above")
                })
                .merge(aggregates);
        }
    }

    Ok(result)
}

/// Replace the interned ids in a grouped result by the strings they stand for, ordered like
/// `group_by`'s dimensions. Ids with no known string resolve to an empty string.
pub(crate) fn resolve_grouped<'a>(
    grouped: HashMap<DimensionKey, AggregateSet>,
    group_by: DimensionMask,
    resolve: impl Fn(DimensionId, DimensionValueId) -> Option<&'a str>,
) -> HashMap<Vec<String>, AggregateSet> {
    let dimensions: Vec<DimensionId> = group_by.iter().collect();
    grouped
        .into_iter()
        .map(|(key, set)| {
            let values = key
                .values()
                .iter()
                .zip(&dimensions)
                .map(|(&id, &dim)| resolve(dim, id).unwrap_or_default().to_string())
                .collect();
            (values, set)
        })
        .collect()
}

/// Merge `from` into `into`, key by key. Because keys are the dimension *strings*, this works
/// across engines whose interned ids differ -- the way results from several shards combine.
pub fn merge_grouped_by_value(
    into: &mut HashMap<Vec<String>, AggregateSet>,
    from: HashMap<Vec<String>, AggregateSet>,
) {
    for (key, set) in from {
        match into.get_mut(&key) {
            Some(existing) => existing.merge(&set),
            None => {
                into.insert(key, set);
            }
        }
    }
}

/// Drop buckets of `map` that end at or before `newest end - max_age`, except those
/// `keep_anyway` says must stay (second buckets with a pending delta).
///
/// Returns the cutoff that was applied if at least one bucket was removed.
pub(crate) fn prune_level<V>(
    map: &mut BTreeMap<DateTime<Utc>, V>,
    level: BucketLevel,
    max_age: Duration,
    as_bucket: impl Fn(&V) -> &Bucket,
) -> Option<DateTime<Utc>> {
    let latest_start = *map.keys().next_back()?;
    let cutoff = level.bucket_end(latest_start) - max_age;

    let mut any_pruned = false;
    map.retain(|_, value| {
        let bucket = as_bucket(value);
        let keep = bucket.end() > cutoff || bucket.has_pending_delta();
        if !keep {
            any_pruned = true;
        }
        keep
    });

    any_pruned.then_some(cutoff)
}
