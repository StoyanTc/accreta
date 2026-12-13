//! Differential tests: whatever order samples arrive in, however rollups and prunes are
//! interleaved with ingestion, and however late the data is, every bucket the engine keeps must
//! equal a brute-force aggregation of the same samples.
//!
//! The RNG is a tiny deterministic xorshift so failures reproduce from the seed alone and the
//! crate needs no extra dev-dependencies.

use std::collections::BTreeMap;

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::bucket::BucketLevel;
use accreta::dimensions::DimensionId;
use accreta::engine::{Engine, IngestOutcome};
use accreta::retention::Retention;
use chrono::{DateTime, Duration, TimeZone, Utc};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Stats {
    sum: f64,
    count: u64,
    min: f64,
    max: f64,
}

impl Stats {
    fn new(v: f64) -> Self {
        Self {
            sum: v,
            count: 1,
            min: v,
            max: v,
        }
    }
    fn add(&mut self, v: f64) {
        self.sum += v;
        self.count += 1;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
    }
}

type Key = (BucketLevel, DateTime<Utc>, String);

fn schema() -> Schema {
    let mut builder = Schema::builder();
    builder
        .dimension("host")
        .measure("value")
        .with::<Sum<f64>>()
        .with_any::<Count>()
        .with::<Min<f64>>()
        .with::<Max<f64>>();
    builder.build().unwrap()
}

fn oracle_add(oracle: &mut BTreeMap<Key, Stats>, ts: DateTime<Utc>, host: &str, v: f64) {
    for level in BucketLevel::ALL {
        let key = (level, level.truncate(ts), host.to_string());
        oracle
            .entry(key)
            .and_modify(|s| s.add(v))
            .or_insert_with(|| Stats::new(v));
    }
}

fn engine_state(engine: &Engine) -> BTreeMap<Key, Stats> {
    let mut out = BTreeMap::new();
    for level in BucketLevel::ALL {
        for bucket in engine.buckets(level) {
            for (key, sets) in bucket.groups() {
                let host = engine
                    .resolve_dimension_value(DimensionId(0), key.values()[0])
                    .unwrap()
                    .to_string();
                let set = &sets[0];
                out.insert(
                    (level, bucket.start(), host),
                    Stats {
                        sum: set.get::<Sum<f64>>().unwrap().value(),
                        count: set.get::<Count>().unwrap().value(),
                        min: set.get::<Min<f64>>().unwrap().value().unwrap(),
                        max: set.get::<Max<f64>>().unwrap().value().unwrap(),
                    },
                );
            }
        }
    }
    out
}

/// Keep only the oracle entries a retention-bounded engine is expected to still hold after a
/// final `rollup(); prune();`: buckets ending after `latest_end - max_age` at their level.
fn expected_after_retention(
    oracle: &BTreeMap<Key, Stats>,
    retention: &[(BucketLevel, Duration)],
) -> BTreeMap<Key, Stats> {
    let mut latest_end: BTreeMap<BucketLevel, DateTime<Utc>> = BTreeMap::new();
    for (level, start, _) in oracle.keys() {
        let end = level.bucket_end(*start);
        latest_end
            .entry(*level)
            .and_modify(|e| *e = (*e).max(end))
            .or_insert(end);
    }
    oracle
        .iter()
        .filter(
            |((level, start, _), _)| match retention.iter().find(|(l, _)| l == level) {
                None => true,
                Some((_, max_age)) => level.bucket_end(*start) > latest_end[level] - *max_age,
            },
        )
        .map(|(k, v)| (k.clone(), *v))
        .collect()
}

fn run(seed: u64, steps: usize, retention: &[(BucketLevel, Duration)], check_each_rollup: bool) {
    let mut rng = Rng::new(seed);
    let mut policy = Retention::new();
    for (level, max_age) in retention {
        policy = policy.keep(*level, *max_age);
    }
    let mut engine = Engine::with_retention(schema(), policy);
    let mut oracle: BTreeMap<Key, Stats> = BTreeMap::new();

    // Starts shortly before a year/month/week boundary so every level's boundary is crossed.
    let mut front = Utc.with_ymd_and_hms(2026, 12, 27, 23, 0, 0).unwrap();
    let hosts = ["a", "b", "c", "d"];

    for _ in 0..steps {
        match rng.below(10) {
            0..=6 => {
                front += Duration::seconds(rng.below(90) as i64);
                // Mostly on time, sometimes seconds late, occasionally hours late.
                let lateness = match rng.below(10) {
                    0..=5 => 0,
                    6..=8 => rng.below(120) as i64,
                    _ => rng.below(6 * 3600) as i64,
                };
                let ts = front - Duration::seconds(lateness);
                let host = hosts[rng.below(hosts.len() as u64) as usize];
                let value = rng.below(200) as f64 - 100.0;
                let outcome = engine.ingest_with_outcome(ts, [value], [host]).unwrap();
                if outcome != IngestOutcome::Dropped {
                    oracle_add(&mut oracle, ts, host, value);
                }
            }
            7..=8 => {
                engine.rollup();
                if check_each_rollup {
                    assert_eq!(
                        engine_state(&engine),
                        oracle,
                        "seed {seed}: mid-run mismatch"
                    );
                }
            }
            _ => engine.prune(),
        }
    }

    engine.rollup();
    engine.prune();

    let expected = expected_after_retention(&oracle, retention);
    let actual = engine_state(&engine);
    if actual != expected {
        let missing: Vec<_> = expected
            .keys()
            .filter(|k| !actual.contains_key(*k))
            .take(3)
            .collect();
        let extra: Vec<_> = actual
            .keys()
            .filter(|k| !expected.contains_key(*k))
            .take(3)
            .collect();
        let wrong: Vec<_> = expected
            .iter()
            .filter(|(k, v)| actual.get(*k).is_some_and(|a| a != *v))
            .take(3)
            .map(|(k, v)| (k, v, actual[k]))
            .collect();
        panic!(
            "seed {seed}: mismatch\n missing: {missing:?}\n extra: {extra:?}\n wrong: {wrong:?}"
        );
    }
}

#[test]
fn without_retention_every_level_matches_oracle_at_every_rollup() {
    for seed in 0..60 {
        run(seed, 400, &[], true);
    }
}

#[test]
fn with_retention_on_fine_levels_kept_buckets_match_oracle() {
    let retention = [
        (BucketLevel::Second, Duration::seconds(45)),
        (BucketLevel::Minute, Duration::minutes(10)),
        (BucketLevel::Hour, Duration::hours(3)),
    ];
    for seed in 0..120 {
        run(seed, 600, &retention, false);
    }
}

#[test]
fn with_retention_on_every_level_kept_buckets_match_oracle() {
    let retention = [
        (BucketLevel::Second, Duration::seconds(30)),
        (BucketLevel::Minute, Duration::minutes(5)),
        (BucketLevel::Hour, Duration::hours(2)),
        (BucketLevel::Day, Duration::days(1)),
        (BucketLevel::Week, Duration::weeks(1)),
        (BucketLevel::Month, Duration::days(20)),
        (BucketLevel::Year, Duration::days(365)),
    ];
    for seed in 0..120 {
        run(seed, 600, &retention, false);
    }
}

#[test]
fn rollup_is_idempotent_and_prune_never_changes_unpruned_levels() {
    let mut engine = Engine::new(schema());
    let t = Utc.with_ymd_and_hms(2026, 5, 5, 5, 5, 5).unwrap();
    engine.ingest(t, [3.0], ["a"]).unwrap();
    engine.rollup();
    let once = engine_state(&engine);
    engine.rollup();
    engine.rollup();
    engine.prune();
    assert_eq!(engine_state(&engine), once);
}
