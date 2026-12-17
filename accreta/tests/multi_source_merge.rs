//! Merging batches from several engines into one `RollupEngine::merging` rollup: dictionary
//! remapping, compatibility checks, and equivalence with a single worker (checked against a
//! brute-force oracle).

use std::collections::BTreeMap;

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Sum};
use accreta::bucket::BucketLevel;
use accreta::dimensions::{DimensionId, DimensionMask};
use accreta::engine::Engine;
use accreta::measures::MeasureId;
use accreta::pipeline::{ApplyError, RollupEngine, RollupSnapshot, SealedBatch};
use accreta::{Aggregator, Monoid};
use chrono::{DateTime, Duration, TimeZone, Utc};

/// A fresh, independently built instance of the same definition every time.
fn schema() -> Schema {
    let mut b = Schema::builder();
    b.dimension("host").dimension("region");
    b.measure::<f64>("v").with::<Sum<f64>>().with_any::<Count>();
    b.build().unwrap()
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap()
}

type Totals = BTreeMap<Vec<String>, (f64, u64)>;

/// Everything the rollup knows, by value: `[host, region] -> (sum, count)`.
fn totals(snapshot: &RollupSnapshot) -> Totals {
    let mask = DimensionMask::new()
        .with(DimensionId(0))
        .with(DimensionId(1));
    snapshot
        .query_range_by_value(
            BucketLevel::Year,
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap(),
            MeasureId(0),
            mask,
        )
        .unwrap()
        .into_iter()
        .map(|(key, set)| {
            (
                key,
                (
                    set.get::<Sum<f64>>().unwrap().value(),
                    set.get::<Count>().unwrap().value(),
                ),
            )
        })
        .collect()
}

#[derive(Clone, Debug)]
struct Obs {
    at: DateTime<Utc>,
    host: &'static str,
    region: &'static str,
    value: f64,
}

fn oracle(observations: &[Obs]) -> Totals {
    let mut out = Totals::new();
    for o in observations {
        let entry = out
            .entry(vec![o.host.to_string(), o.region.to_string()])
            .or_default();
        entry.0 += o.value;
        entry.1 += 1;
    }
    out
}

fn obs(secs: i64, host: &'static str, region: &'static str, value: f64) -> Obs {
    Obs {
        at: t0() + Duration::seconds(secs),
        host,
        region,
        value,
    }
}

fn feed(engine: &mut Engine, observations: &[Obs]) {
    for o in observations {
        engine.ingest(o.at, [o.value], [o.host, o.region]).unwrap();
    }
}

#[test]
fn independently_built_equivalent_schemas_merge() {
    let (sa, sb, sr) = (schema(), schema(), schema());
    assert!(!sa.same_instance(&sb) && !sa.same_instance(&sr));

    let a_obs = [obs(1, "x", "eu", 1.0), obs(2, "y", "eu", 2.0)];
    let b_obs = [obs(3, "x", "eu", 10.0), obs(4, "z", "us", 20.0)];
    let (mut a, mut b) = (Engine::new(sa), Engine::new(sb));
    feed(&mut a, &a_obs);
    feed(&mut b, &b_obs);

    let mut rollup = RollupEngine::merging(sr);
    assert!(rollup.is_merging());
    rollup.apply(a.seal()).unwrap();
    rollup.apply(b.seal()).unwrap();
    assert_eq!(rollup.source_count(), 2);
    assert_eq!(rollup.source(), None);

    let all: Vec<Obs> = a_obs.iter().chain(&b_obs).cloned().collect();
    assert_eq!(totals(&rollup), oracle(&all));
}

#[test]
fn a_single_rollup_still_rejects_independent_instances() {
    let mut a = Engine::new(schema());
    feed(&mut a, &[obs(1, "x", "eu", 1.0)]);
    let mut single = RollupEngine::new(schema());
    assert_eq!(single.apply(a.seal()), Err(ApplyError::SchemaMismatch));
}

#[test]
fn different_dictionary_insertion_orders_give_the_same_result() {
    let a_obs = [
        obs(1, "x", "eu", 1.0),
        obs(2, "y", "eu", 2.0),
        obs(3, "z", "us", 4.0),
    ];
    let b_obs = [
        obs(4, "z", "us", 8.0),
        obs(5, "y", "eu", 16.0),
        obs(6, "x", "eu", 32.0),
    ];
    let (mut a, mut b) = (Engine::new(schema()), Engine::new(schema()));
    feed(&mut a, &a_obs);
    feed(&mut b, &b_obs);

    let mut rollup = RollupEngine::merging(schema());
    rollup.apply(a.seal()).unwrap();
    rollup.apply(b.seal()).unwrap();

    // The rollup's dictionary follows its own arrival order, not b's: its id 2 is "z", while
    // b numbered "z" 0.
    assert_eq!(rollup.resolve_dimension_value(DimensionId(0), 2), Some("z"));
    assert_eq!(rollup.resolve_dimension_value(DimensionId(0), 3), None);

    let all: Vec<Obs> = a_obs.iter().chain(&b_obs).cloned().collect();
    assert_eq!(totals(&rollup), oracle(&all));
}

#[test]
fn a_source_whose_schema_is_the_same_instance_needs_no_translation() {
    let schema = schema();
    let mut a = Engine::new(schema.clone());
    feed(&mut a, &[obs(1, "x", "eu", 1.0), obs(2, "y", "us", 2.0)]);
    let mut rollup = RollupEngine::merging(schema);
    rollup.apply(a.seal()).unwrap();
    // The first source into an empty rollup keeps its own ids.
    assert_eq!(rollup.resolve_dimension_value(DimensionId(0), 0), Some("x"));
    assert_eq!(rollup.resolve_dimension_value(DimensionId(0), 1), Some("y"));
}

#[derive(Debug, Clone, PartialEq)]
struct Counter<const V: u32>(u64);

impl<const V: u32> Monoid for Counter<V> {
    fn identity() -> Self {
        Counter(0)
    }
    fn merge(&self, other: &Self) -> Self {
        Counter(self.0 + other.0)
    }
}

impl<const V: u32> Aggregator for Counter<V> {
    type Input = f64;
    const NAME: &'static str = "counter";
    const VERSION: u32 = V;
    fn update(&self, _: f64) -> Self {
        Counter(self.0 + 1)
    }
}

fn counter_schema<const V: u32>(measure: &str) -> Schema {
    let mut b = Schema::builder();
    b.dimension("host").dimension("region");
    b.measure::<f64>(measure).with::<Counter<V>>();
    b.build().unwrap()
}

#[test]
fn incompatible_schemas_are_rejected_and_change_nothing() {
    let mut rollup = RollupEngine::merging(counter_schema::<1>("v"));

    let mut other_version = Engine::new(counter_schema::<2>("v"));
    other_version.ingest(t0(), [1.0], ["x", "eu"]).unwrap();
    assert_eq!(
        rollup.apply(other_version.seal()),
        Err(ApplyError::SchemaMismatch)
    );

    let mut other_measure = Engine::new(counter_schema::<1>("w"));
    other_measure.ingest(t0(), [1.0], ["x", "eu"]).unwrap();
    assert_eq!(
        rollup.apply(other_measure.seal()),
        Err(ApplyError::SchemaMismatch)
    );

    let mut other_aggregates = Engine::new(schema());
    other_aggregates.ingest(t0(), [1.0], ["x", "eu"]).unwrap();
    assert_eq!(
        rollup.apply(other_aggregates.seal()),
        Err(ApplyError::SchemaMismatch)
    );

    assert_eq!(rollup.source_count(), 0);
    assert_eq!(rollup.stats().batches, 0);
    assert_eq!(rollup.resolve_dimension_value(DimensionId(0), 0), None);

    // A compatible engine is still accepted afterwards.
    let mut good = Engine::new(counter_schema::<1>("v"));
    good.ingest(t0(), [1.0], ["x", "eu"]).unwrap();
    rollup.apply(good.seal()).unwrap();
    assert_eq!(rollup.source_count(), 1);
}

#[test]
fn empty_and_partially_populated_dictionaries_merge() {
    let (mut a, mut b, mut c) = (
        Engine::new(schema()),
        Engine::new(schema()),
        Engine::new(schema()),
    );
    let a_empty = a.seal();
    assert!(a_empty.is_empty());
    let c_empty = c.seal();

    let b_obs = [obs(1, "x", "eu", 5.0)];
    feed(&mut b, &b_obs);
    let b0 = b.seal();

    // `a` only learns "x" after another source already introduced it.
    let a_obs = [obs(2, "x", "eu", 7.0), obs(3, "y", "us", 11.0)];
    feed(&mut a, &a_obs);
    let a1 = a.seal();

    let mut rollup = RollupEngine::merging(schema());
    rollup.apply(a_empty).unwrap();
    rollup.apply(b0).unwrap();
    rollup.apply(c_empty).unwrap();
    rollup.apply(a1).unwrap();
    assert_eq!(rollup.source_count(), 3);

    let all: Vec<Obs> = b_obs.iter().chain(&a_obs).cloned().collect();
    assert_eq!(totals(&rollup), oracle(&all));
}

#[test]
fn values_introduced_after_the_first_batch_are_translated() {
    let (mut a, mut b) = (Engine::new(schema()), Engine::new(schema()));
    let mut all = Vec::new();
    let mut batches: Vec<(char, SealedBatch)> = Vec::new();

    let rounds: [(&str, &str, &str, &str); 3] = [
        ("x", "eu", "z", "us"),
        ("y", "eu", "x", "eu"),
        ("w", "ap", "y", "ap"),
    ];
    for (i, (ah, ar, bh, br)) in rounds.into_iter().enumerate() {
        let (oa, ob) = (
            obs(10 * i as i64, ah, ar, 1.0 + i as f64),
            obs(10 * i as i64 + 1, bh, br, 100.0 + i as f64),
        );
        feed(&mut a, std::slice::from_ref(&oa));
        feed(&mut b, std::slice::from_ref(&ob));
        all.extend([oa, ob]);
        batches.push(('b', b.seal()));
        batches.push(('a', a.seal()));
    }

    let mut rollup = RollupEngine::merging(schema());
    for (_, batch) in batches {
        rollup.apply(batch).unwrap();
    }
    assert_eq!(totals(&rollup), oracle(&all));
}

#[test]
fn each_source_must_be_applied_in_order_but_sources_interleave_freely() {
    let (mut a, mut b) = (Engine::new(schema()), Engine::new(schema()));
    feed(&mut a, &[obs(1, "x", "eu", 1.0)]);
    let a0 = a.seal();
    feed(&mut a, &[obs(2, "y", "eu", 2.0)]);
    let a1 = a.seal();
    feed(&mut b, &[obs(3, "z", "eu", 3.0)]);
    let b0 = b.seal();

    let mut rollup = RollupEngine::merging(schema());
    assert_eq!(
        rollup.apply(a1.clone()),
        Err(ApplyError::OutOfOrder {
            expected: 0,
            got: 1
        })
    );
    rollup.apply(b0).unwrap();
    rollup.apply(a0).unwrap();
    rollup.apply(a1.clone()).unwrap();
    assert_eq!(
        rollup.apply(a1),
        Err(ApplyError::OutOfOrder {
            expected: 2,
            got: 1
        })
    );
    assert_eq!(rollup.stats().batches, 3);
}

/// Small deterministic generator, so a failure is reproducible.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const HOSTS: [&str; 12] = [
    "h0", "h1", "h2", "h3", "h4", "h5", "h6", "h7", "h8", "h9", "h10", "h11",
];
const REGIONS: [&str; 4] = ["eu", "us", "ap", "sa"];

#[test]
fn many_workers_equal_one_worker_in_any_merge_order() {
    for seed in 1..=6u64 {
        let mut rng = Lcg(seed);
        let workers = 2 + rng.below(4);

        // Each worker sees its own samples in its own order, so its dictionary differs.
        let mut engines: Vec<Engine> = (0..workers).map(|_| Engine::new(schema())).collect();
        let mut queues: Vec<Vec<SealedBatch>> = vec![Vec::new(); workers];
        let mut all = Vec::new();
        for i in 0..1500i64 {
            let w = rng.below(workers);
            let o = obs(
                i,
                HOSTS[rng.below(HOSTS.len())],
                REGIONS[rng.below(REGIONS.len())],
                rng.below(100) as f64,
            );
            feed(&mut engines[w], std::slice::from_ref(&o));
            all.push(o);
            if rng.below(40) == 0 {
                queues[w].push(engines[w].seal());
            }
        }
        for (w, engine) in engines.iter_mut().enumerate() {
            queues[w].push(engine.seal());
        }
        let expected = oracle(&all);

        // Several interleavings of the same batches, each keeping every worker's own order.
        for interleaving in 0..4u64 {
            let mut pick = Lcg(seed * 100 + interleaving);
            let mut pending: Vec<std::collections::VecDeque<SealedBatch>> =
                queues.iter().cloned().map(Into::into).collect();
            let mut rollup = RollupEngine::merging(schema());
            while pending.iter().any(|q| !q.is_empty()) {
                let w = pick.below(workers);
                if let Some(batch) = pending[w].pop_front() {
                    rollup.apply(batch).unwrap();
                }
            }
            assert_eq!(
                totals(&rollup),
                expected,
                "seed {seed}, interleaving {interleaving}"
            );
            assert_eq!(rollup.source_count(), workers);
        }
    }
}

#[test]
fn snapshots_taken_before_a_merge_are_not_affected() {
    let (mut a, mut b) = (Engine::new(schema()), Engine::new(schema()));
    feed(&mut a, &[obs(1, "x", "eu", 1.0)]);
    let mut rollup = RollupEngine::merging(schema());
    rollup.apply(a.seal()).unwrap();
    let before = rollup.snapshot();
    let before_totals = totals(&before);

    feed(&mut b, &[obs(2, "q", "us", 9.0), obs(3, "x", "eu", 4.0)]);
    rollup.apply(b.seal()).unwrap();

    assert_eq!(totals(&before), before_totals);
    assert_eq!(before.resolve_dimension_value(DimensionId(0), 1), None);
    assert_eq!(totals(&rollup).len(), 2);
}

/// Several merging rollups, each fed by some of the engines, answer a query together: their
/// results are added by value. Two ways of splitting the work must agree with one worker.
#[test]
fn several_rollups_combined_by_value_equal_one_worker() {
    fn add(into: &mut Totals, from: Totals) {
        for (key, (sum, count)) in from {
            let entry = into.entry(key).or_default();
            entry.0 += sum;
            entry.1 += count;
        }
    }

    for seed in 1..=4u64 {
        let mut rng = Lcg(seed);
        let (workers, rollups) = (4usize, 3usize);
        let samples: Vec<(usize, Obs)> = (0..1200i64)
            .map(|i| {
                (
                    rng.below(workers),
                    obs(
                        i,
                        HOSTS[rng.below(HOSTS.len())],
                        REGIONS[rng.below(REGIONS.len())],
                        rng.below(100) as f64,
                    ),
                )
            })
            .collect();
        let all: Vec<Obs> = samples.iter().map(|(_, o)| o.clone()).collect();
        let expected = oracle(&all);

        // (a) Route by worker: every worker's engine is assigned to one rollup, so the same host
        // can appear in several rollups.
        let mut engines: Vec<Engine> = (0..workers).map(|_| Engine::new(schema())).collect();
        for (w, o) in &samples {
            feed(&mut engines[*w], std::slice::from_ref(o));
        }
        let mut by_worker: Vec<RollupEngine> = (0..rollups)
            .map(|_| RollupEngine::merging(schema()))
            .collect();
        for (w, engine) in engines.iter_mut().enumerate() {
            by_worker[w % rollups].apply(engine.seal()).unwrap();
        }
        let mut combined = Totals::new();
        for rollup in &by_worker {
            add(&mut combined, totals(rollup));
        }
        assert_eq!(combined, expected, "route by worker, seed {seed}");

        // (b) Route by key: every worker keeps one engine per rollup and sends each host to a
        // fixed rollup, so no host is in more than one rollup.
        let mut engines: Vec<Vec<Engine>> = (0..workers)
            .map(|_| (0..rollups).map(|_| Engine::new(schema())).collect())
            .collect();
        for (w, o) in &samples {
            let partition = HOSTS.iter().position(|h| *h == o.host).unwrap() % rollups;
            feed(&mut engines[*w][partition], std::slice::from_ref(o));
        }
        let mut by_key: Vec<RollupEngine> = (0..rollups)
            .map(|_| RollupEngine::merging(schema()))
            .collect();
        for worker_engines in engines.iter_mut() {
            for (p, engine) in worker_engines.iter_mut().enumerate() {
                by_key[p].apply(engine.seal()).unwrap();
            }
        }
        let mut combined = Totals::new();
        for rollup in &by_key {
            add(&mut combined, totals(rollup));
        }
        assert_eq!(combined, expected, "route by key, seed {seed}");

        // Each host lives in exactly one rollup.
        let host_sets: Vec<std::collections::HashSet<String>> = by_key
            .iter()
            .map(|r| totals(r).keys().map(|k| k[0].clone()).collect())
            .collect();
        let union: std::collections::HashSet<&String> = host_sets.iter().flatten().collect();
        let total: usize = host_sets.iter().map(|h| h.len()).sum();
        assert_eq!(total, union.len(), "key routing keeps hosts disjoint");
    }
}
