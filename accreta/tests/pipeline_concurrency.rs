//! The seal -> fold -> snapshot pipeline: equivalence with in-place rollups, error handling,
//! snapshot isolation, and a real multi-threaded run (sharded producers, one applier thread,
//! lock-free snapshot readers) checked against a brute-force oracle.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::bucket::BucketLevel;
use accreta::dimensions::{DimensionId, DimensionMask};
use accreta::engine::Engine;
use accreta::measures::MeasureId;
use accreta::pipeline::{
    ApplyError, RollupEngine, RollupSnapshot, SealedBatch, merge_grouped_by_value,
};
use accreta::retention::Retention;
use arc_swap::ArcSwap;
use chrono::{DateTime, Duration, TimeZone, Utc};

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

#[derive(Debug, Clone, Copy, PartialEq)]
struct Stats {
    sum: f64,
    count: u64,
    min: f64,
    max: f64,
}

impl Stats {
    fn one(v: f64) -> Self {
        Self {
            sum: v,
            count: 1,
            min: v,
            max: v,
        }
    }
    fn combine(&mut self, o: &Stats) {
        self.sum += o.sum;
        self.count += o.count;
        self.min = self.min.min(o.min);
        self.max = self.max.max(o.max);
    }
}

type Key = (BucketLevel, DateTime<Utc>, String);

fn state_of(snapshot: &RollupSnapshot) -> BTreeMap<Key, Stats> {
    let mut out = BTreeMap::new();
    for level in BucketLevel::ALL {
        for bucket in snapshot.buckets(level) {
            for (key, sets) in bucket.groups() {
                let host = snapshot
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

fn oracle_add(oracle: &mut BTreeMap<Key, Stats>, ts: DateTime<Utc>, host: &str, v: f64) {
    for level in BucketLevel::ALL {
        let key = (level, level.truncate(ts), host.to_string());
        match oracle.get_mut(&key) {
            Some(s) => s.combine(&Stats::one(v)),
            None => {
                oracle.insert(key, Stats::one(v));
            }
        }
    }
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 22, 0, 0).unwrap()
}

#[test]
fn pipeline_types_are_send_and_sync_where_promised() {
    fn send<T: Send>() {}
    fn send_sync<T: Send + Sync>() {}
    send::<Engine>();
    send::<SealedBatch>();
    send::<RollupEngine>();
    send_sync::<RollupSnapshot>();
}

#[test]
fn seal_and_apply_equals_in_place_rollup_on_every_level() {
    let mut local = Engine::new(schema());
    let mut sealed = Engine::new(schema());
    let mut rollup = RollupEngine::new(sealed.schema().clone());

    for i in 0..3000i64 {
        // Mix of in-order and re-dirtying (late) samples, across a year boundary.
        let ts = t0() + Duration::seconds((i * 7) % 5000 + (i % 3) * 40_000);
        let host = ["a", "b", "c"][(i % 3) as usize];
        local.ingest(ts, [(i % 17) as f64], [host]).unwrap();
        sealed.ingest(ts, [(i % 17) as f64], [host]).unwrap();
        if i % 250 == 249 {
            local.rollup();
            let batch = sealed.seal();
            rollup.apply(batch).unwrap();
        }
    }
    local.rollup();
    rollup.apply(sealed.seal()).unwrap();

    assert_eq!(state_of(&rollup), engine_state(&local));
}

#[test]
fn apply_rejects_out_of_order_wrong_schema_and_changes_nothing() {
    let mut engine = Engine::new(schema());
    let mut rollup = RollupEngine::new(engine.schema().clone());

    engine.ingest(t0(), [1.0], ["a"]).unwrap();
    let first = engine.seal();
    engine.ingest(t0(), [2.0], ["b"]).unwrap();
    let second = engine.seal();

    assert_eq!(
        rollup.apply(second.clone()),
        Err(ApplyError::OutOfOrder {
            expected: 0,
            got: 1
        })
    );
    assert_eq!(rollup.bucket_count(BucketLevel::Second), 0);

    rollup.apply(first).unwrap();
    rollup.apply(second.clone()).unwrap();
    assert_eq!(
        rollup.apply(second),
        Err(ApplyError::OutOfOrder {
            expected: 2,
            got: 1
        })
    );

    let mut other = RollupEngine::new(schema()); // same shape, different instance
    other
        .apply(Engine::new(other.schema().clone()).seal())
        .unwrap();
    let mut foreign = Engine::new(schema());
    foreign.ingest(t0(), [1.0], ["a"]).unwrap();
    assert_eq!(other.apply(foreign.seal()), Err(ApplyError::SchemaMismatch));
}

#[test]
fn snapshots_are_isolated_from_later_applies() {
    let mut engine = Engine::new(schema());
    let mut rollup = RollupEngine::new(engine.schema().clone());

    engine.ingest(t0(), [5.0], ["a"]).unwrap();
    rollup.apply(engine.seal()).unwrap();
    let frozen = rollup.snapshot();
    let before = state_of(&frozen);

    // Touch the very buckets the snapshot shares, plus new ones.
    engine.ingest(t0(), [7.0], ["a"]).unwrap();
    engine
        .ingest(t0() + Duration::days(40), [1.0], ["z"])
        .unwrap();
    rollup.apply(engine.seal()).unwrap();

    assert_eq!(
        state_of(&frozen),
        before,
        "snapshot must not observe later applies"
    );
    assert_ne!(state_of(&rollup), before);
    let day = rollup
        .bucket(BucketLevel::Day, BucketLevel::Day.truncate(t0()))
        .unwrap();
    let sum = day.groups().next().unwrap().1[0]
        .get::<Sum<f64>>()
        .unwrap()
        .value();
    assert_eq!(sum, 12.0);
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn retention() -> Retention {
    Retention::new()
        .keep(BucketLevel::Second, Duration::seconds(45))
        .keep(BucketLevel::Minute, Duration::minutes(10))
        .keep(BucketLevel::Hour, Duration::hours(3))
        .keep(BucketLevel::Day, Duration::days(2))
}

/// One random operation script shared by every engine in a test: `(kind, timestamp, host, value)`.
fn script(seed: u64, steps: usize) -> Vec<(u64, DateTime<Utc>, &'static str, f64)> {
    let hosts = ["a", "b", "c", "d"];
    let mut rng = Rng::new(seed);
    let mut front = t0();
    (0..steps)
        .map(|_| {
            let kind = rng.next() % 10;
            front += Duration::seconds((rng.next() % 90) as i64);
            let late = match rng.next() % 10 {
                0..=5 => 0,
                6..=8 => (rng.next() % 120) as i64,
                _ => (rng.next() % (6 * 3600)) as i64,
            };
            let host = hosts[(rng.next() % 4) as usize];
            let value = (rng.next() % 200) as f64 - 100.0;
            (kind, front - Duration::seconds(late), host, value)
        })
        .collect()
}

#[test]
fn retention_on_the_rollup_engine_matches_the_in_place_engine() {
    for seed in 0..40 {
        let mut local = Engine::with_retention(schema(), retention());
        let mut sealed = Engine::with_retention(schema(), retention());
        let mut rollup = RollupEngine::with_retention(sealed.schema().clone(), retention());

        for (kind, ts, host, value) in script(seed, 700) {
            match kind {
                0..=6 => {
                    local.ingest(ts, [value], [host]).unwrap();
                    sealed.ingest(ts, [value], [host]).unwrap();
                }
                7..=8 => {
                    local.rollup();
                    rollup.apply(sealed.seal()).unwrap();
                }
                _ => {
                    local.prune();
                    sealed.prune();
                    rollup.prune();
                }
            }
        }
        local.rollup();
        rollup.apply(sealed.seal()).unwrap();
        local.prune();
        rollup.prune();

        assert_eq!(state_of(&rollup), engine_state(&local), "seed {seed}");
    }
}

#[test]
fn snapshots_held_at_random_times_never_change_and_never_affect_the_result() {
    for seed in 0..40 {
        let mut source = Engine::with_retention(schema(), retention());
        let mut with_snapshots = RollupEngine::with_retention(source.schema().clone(), retention());
        let mut without = RollupEngine::with_retention(source.schema().clone(), retention());
        let mut held: Vec<(RollupSnapshot, BTreeMap<Key, Stats>)> = Vec::new();
        let mut rng = Rng::new(seed + 1000);

        for (kind, ts, host, value) in script(seed, 700) {
            match kind {
                0..=6 => source.ingest(ts, [value], [host]).unwrap(),
                7..=8 => {
                    let batch = source.seal();
                    if rng.next().is_multiple_of(3) {
                        let snapshot = with_snapshots.snapshot();
                        let state = state_of(&snapshot);
                        held.push((snapshot, state));
                        if held.len() > 6 {
                            held.remove((rng.next() % 6) as usize);
                        }
                    }
                    without.apply(batch.clone()).unwrap();
                    with_snapshots.apply(batch).unwrap();
                }
                _ => {
                    without.prune();
                    with_snapshots.prune();
                }
            }
        }
        let batch = source.seal();
        without.apply(batch.clone()).unwrap();
        with_snapshots.apply(batch).unwrap();

        assert_eq!(state_of(&with_snapshots), state_of(&without), "seed {seed}");
        for (snapshot, recorded) in &held {
            assert_eq!(
                &state_of(snapshot),
                recorded,
                "seed {seed}: a snapshot changed"
            );
        }
    }
}

#[test]
fn late_data_is_not_double_counted_across_seals() {
    let mut engine = Engine::new(schema());
    let mut rollup = RollupEngine::new(engine.schema().clone());
    for round in 0..5 {
        // The same second is re-dirtied after each seal.
        engine.ingest(t0(), [1.0], ["a"]).unwrap();
        rollup.apply(engine.seal()).unwrap();
        let count: u64 = rollup
            .query_range(
                BucketLevel::Year,
                t0() - Duration::days(400),
                t0() + Duration::days(400),
                MeasureId(0),
            )
            .unwrap()
            .get::<Count>()
            .unwrap()
            .value();
        assert_eq!(count, round + 1);
    }
}

#[test]
fn rollup_engine_retention_prunes_and_skips_late_data_below_the_floor() {
    let retention = Retention::new().keep(BucketLevel::Second, Duration::seconds(30));
    let mut engine = Engine::new(schema());
    let mut rollup = RollupEngine::with_retention(engine.schema().clone(), retention);

    for s in 0..200 {
        engine
            .ingest(t0() + Duration::seconds(s), [1.0], ["a"])
            .unwrap();
    }
    rollup.apply(engine.seal()).unwrap();
    rollup.prune();
    assert!(rollup.bucket_count(BucketLevel::Second) <= 31);

    // Late sample far below the second-level floor: still counted at coarser levels.
    engine.ingest(t0(), [1.0], ["a"]).unwrap();
    let report = rollup.apply(engine.seal()).unwrap();
    assert_eq!(report.deltas_folded, 1);
    rollup.prune();
    let total = rollup
        .query_range(
            BucketLevel::Hour,
            t0() - Duration::hours(2),
            t0() + Duration::hours(2),
            MeasureId(0),
        )
        .unwrap()
        .get::<Count>()
        .unwrap()
        .value();
    assert_eq!(total, 201);
}

#[test]
fn dictionary_replica_resolves_every_value_even_across_many_batches() {
    let mut engine = Engine::new(schema());
    let mut rollup = RollupEngine::new(engine.schema().clone());
    // More batches than the chunk-compaction threshold, one new value each.
    for i in 0..100 {
        engine.ingest(t0(), [1.0], [format!("host-{i}")]).unwrap();
        rollup.apply(engine.seal()).unwrap();
    }
    let state = state_of(&rollup);
    let hosts: std::collections::BTreeSet<_> = state.keys().map(|(_, _, h)| h.clone()).collect();
    assert_eq!(hosts.len(), 100);
    assert!(hosts.contains("host-0") && hosts.contains("host-99"));
}

#[test]
fn sharded_producers_applier_and_lock_free_readers_match_the_oracle() {
    const SHARDS: usize = 4;
    const PER_SHARD: usize = 40_000;
    const SEAL_EVERY: usize = 700;
    let hosts = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"];

    // Deterministic workload, split round-robin so every host appears in every shard.
    let mut oracle = BTreeMap::new();
    let mut work: Vec<Vec<(DateTime<Utc>, &'static str, f64)>> = vec![Vec::new(); SHARDS];
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    for i in 0..(SHARDS * PER_SHARD) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let late = if x.is_multiple_of(5) {
            (x >> 8) % 90_000
        } else {
            0
        } as i64;
        let ts = t0() + Duration::seconds((i as i64) * 4 - late);
        let host = hosts[(x >> 20) as usize % hosts.len()];
        let value = ((x >> 32) % 200) as f64 - 100.0;
        oracle_add(&mut oracle, ts, host, value);
        work[i % SHARDS].push((ts, host, value));
    }

    let schema = schema();
    let published: Vec<Arc<ArcSwap<RollupSnapshot>>> = (0..SHARDS)
        .map(|_| {
            Arc::new(ArcSwap::from_pointee(
                RollupEngine::new(schema.clone()).snapshot(),
            ))
        })
        .collect();
    let done = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<(usize, SealedBatch)>();

    // One applier thread owns every RollupEngine and publishes snapshots after each apply.
    let applier = {
        let schema = schema.clone();
        let published = published.clone();
        thread::spawn(move || {
            let mut rollups: Vec<RollupEngine> = (0..SHARDS)
                .map(|_| RollupEngine::new(schema.clone()))
                .collect();
            for (shard, batch) in rx {
                rollups[shard].apply(batch).unwrap();
                published[shard].store(Arc::new(rollups[shard].snapshot()));
            }
            rollups
        })
    };

    // Readers never block anyone; every snapshot must be internally consistent: with no
    // retention, each level holds the same total count, and per-shard totals only grow.
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let published = published.clone();
            let done = done.clone();
            thread::spawn(move || {
                let wide = (t0() - Duration::days(3000), t0() + Duration::days(3000));
                let mut last = [0u64; SHARDS];
                let mut checked = 0u64;
                while !done.load(Ordering::Acquire) {
                    for (shard, slot) in published.iter().enumerate() {
                        let snap = slot.load_full();
                        let counts: Vec<u64> = BucketLevel::ALL
                            .iter()
                            .map(|&level| {
                                snap.query_range(level, wide.0, wide.1, MeasureId(0))
                                    .unwrap()
                                    .get::<Count>()
                                    .unwrap()
                                    .value()
                            })
                            .collect();
                        assert!(
                            counts.windows(2).all(|w| w[0] == w[1]),
                            "levels disagree inside one snapshot: {counts:?}"
                        );
                        assert!(counts[0] >= last[shard], "snapshot went backwards");
                        last[shard] = counts[0];
                        checked += 1;
                    }
                }
                checked
            })
        })
        .collect();

    // Producers: each owns an Engine, ingests, and seals periodically.
    let producers: Vec<_> = work
        .into_iter()
        .enumerate()
        .map(|(shard, samples)| {
            let tx = tx.clone();
            let schema = schema.clone();
            thread::spawn(move || {
                let mut engine = Engine::new(schema);
                for (n, (ts, host, value)) in samples.into_iter().enumerate() {
                    engine.ingest(ts, [value], [host]).unwrap();
                    if n % SEAL_EVERY == SEAL_EVERY - 1 {
                        tx.send((shard, engine.seal())).unwrap();
                    }
                }
                tx.send((shard, engine.seal())).unwrap();
            })
        })
        .collect();
    drop(tx);

    for p in producers {
        p.join().unwrap();
    }
    let rollups = applier.join().unwrap();
    done.store(true, Ordering::Release);
    let checked: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
    eprintln!("reader snapshots validated: {checked}");
    assert!(checked > 0, "readers observed no snapshots");

    // 1. Exact per-bucket equality: merge every shard's state by value.
    let mut merged: BTreeMap<Key, Stats> = BTreeMap::new();
    for rollup in &rollups {
        for (key, stats) in state_of(&rollup.snapshot()) {
            match merged.get_mut(&key) {
                Some(existing) => existing.combine(&stats),
                None => {
                    merged.insert(key, stats);
                }
            }
        }
    }
    assert_eq!(merged, oracle);

    // 2. Cross-shard grouped query by value agrees with the oracle totals per host.
    let wide = (t0() - Duration::days(3000), t0() + Duration::days(3000));
    let mask = DimensionMask::new().with(DimensionId(0));
    let mut by_host = std::collections::HashMap::new();
    for rollup in &rollups {
        let part = rollup
            .query_range_by_value(BucketLevel::Year, wide.0, wide.1, MeasureId(0), mask)
            .unwrap();
        merge_grouped_by_value(&mut by_host, part);
    }
    for host in hosts {
        let expected: u64 = oracle
            .iter()
            .filter(|((level, _, h), _)| *level == BucketLevel::Year && h == host)
            .map(|(_, s)| s.count)
            .sum();
        let got = by_host[&vec![host.to_string()]]
            .get::<Count>()
            .unwrap()
            .value();
        assert_eq!(got, expected, "host {host}");
    }
}
