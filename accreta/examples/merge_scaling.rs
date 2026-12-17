//! Cost and scaling of merging many engines into one rollup (`RollupEngine::merging`).
//!
//! Two questions, two modes. Run on an otherwise idle machine, in release mode:
//!
//! ```text
//! cargo run --release --example merge_scaling -- --workers 1,2,4,8 --reps 9
//! cargo run --release --example merge_scaling -- --mode live --workers 1,2,4 --reps 5
//! ```
//!
//! **`--mode capacity`** (default, single thread): how fast can ONE merging coordinator fold
//! batches, and how many ingest workers does that keep up with? Batches are produced up front
//! (not timed). Each repetition then times, interleaved in the SAME process and rotating the
//! order every repetition:
//!
//!   S  `RollupEngine::new` folding one engine (no translation): the baseline per delta
//!   M  `RollupEngine::merging` folding W engines, each with its own `Schema` instance and its
//!      own dictionary order, batches interleaved round-robin
//!   I  one engine ingesting and sealing the same number of samples: the producer's rate
//!
//! `sustained workers` = (M samples/s) / (I samples/s): how many producers like the one measured
//! one coordinator can drain. Both rates come from the same process, so the ratio is meaningful
//! even when the absolute numbers are not.
//!
//! **`--mode live`**: W producer threads (own `Engine`, own `Schema`) feed one applier thread
//! that owns a merging rollup, through a bounded channel. Reports the producers' total rate with
//! the applier attached (P) and with batches discarded (I), and how long the applier needs after
//! the last producer has finished (lag: the time to drain the batches still queued; producer and
//! engine teardown are not counted). Needs W + 1 free cores to say anything about scaling.
//!
//! **Several appliers** (`--appliers 1,2,3`, live mode): each applier owns a merging rollup and
//! a thread. `--route worker` (default) gives every producer one fixed applier, so the same host
//! may live in several rollups and results are combined by value when read. `--route key` makes
//! every producer keep one engine per applier and send each host to a fixed applier, so the
//! appliers own disjoint groups (strategy A of `docs/schema-identity-and-sharding.md`). `--verify`
//! checks afterwards that the rollups together counted every sample.
//!
//! Options (all optional):
//!   --workers 1,2,4     number of source engines to sweep
//!   --samples N         samples per worker                      (default 300000)
//!   --hosts N           distinct values of dimension 1          (default 64)
//!   --regions N         distinct values of dimension 2          (default 4)
//!   --seal-every N      samples between seals                   (default 20000)
//!   --disjoint          every worker sees its own hosts, instead of all workers sharing them
//!   --mode M            capacity | live                         (default capacity)
//!   --appliers 1,2      live mode: number of appliers to sweep  (default 1)
//!   --route R           live mode: worker | key                 (default worker)
//!   --verify            live mode: check that no sample was lost
//!   --reps N            repetitions; medians are reported       (default 5)
//!
//! Rules from `docs/performance.md` apply: compare variants only within one run, read medians and
//! look at min/max, treat differences under about 7% as zero, and note that engines and rollups
//! are dropped only after their timings were taken.

use std::collections::VecDeque;
use std::hint::black_box;
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::bucket::BucketLevel;
use accreta::dimensions::DimensionMask;
use accreta::engine::Engine;
use accreta::measures::MeasureId;
use accreta::pipeline::{RollupEngine, SealedBatch};
use chrono::{Duration, TimeZone, Utc};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Capacity,
    Live,
}

#[derive(Clone)]
struct Config {
    workers: Vec<usize>,
    samples: usize,
    hosts: usize,
    regions: usize,
    seal_every: usize,
    disjoint: bool,
    mode: Mode,
    reps: usize,
    appliers: Vec<usize>,
    key_route: bool,
    verify: bool,
}

fn parse() -> Config {
    let mut c = Config {
        workers: vec![1, 2, 4],
        samples: 300_000,
        hosts: 64,
        regions: 4,
        seal_every: 20_000,
        disjoint: false,
        mode: Mode::Capacity,
        reps: 5,
        appliers: vec![1],
        key_route: false,
        verify: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .unwrap_or_else(|| panic!("{name} needs a value"))
        };
        match arg.as_str() {
            "--workers" => {
                c.workers = value("--workers")
                    .split(',')
                    .map(|s| s.trim().parse().expect("--workers takes numbers"))
                    .collect()
            }
            "--samples" => c.samples = value("--samples").parse().expect("number"),
            "--hosts" => c.hosts = value("--hosts").parse().expect("number"),
            "--regions" => c.regions = value("--regions").parse().expect("number"),
            "--seal-every" => c.seal_every = value("--seal-every").parse().expect("number"),
            "--reps" => c.reps = value("--reps").parse().expect("number"),
            "--disjoint" => c.disjoint = true,
            "--verify" => c.verify = true,
            "--appliers" => {
                c.appliers = value("--appliers")
                    .split(',')
                    .map(|s| s.trim().parse().expect("--appliers takes numbers"))
                    .collect()
            }
            "--route" => {
                c.key_route = match value("--route").as_str() {
                    "worker" => false,
                    "key" => true,
                    other => panic!("unknown route {other}"),
                }
            }
            "--mode" => {
                c.mode = match value("--mode").as_str() {
                    "capacity" => Mode::Capacity,
                    "live" => Mode::Live,
                    other => panic!("unknown mode {other}"),
                }
            }
            other => panic!("unknown option {other}"),
        }
    }
    assert!(c.workers.iter().all(|&w| w > 0) && c.appliers.iter().all(|&k| k > 0));
    assert!(c.reps > 0 && c.seal_every > 0);
    c
}

fn schema() -> Schema {
    let mut b = Schema::builder();
    b.dimension("host").dimension("region");
    b.measure::<f64>("v")
        .with::<Sum<f64>>()
        .with_any::<Count>()
        .with::<Min<f64>>()
        .with::<Max<f64>>();
    b.build().expect("schema builds")
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// Host and region names for one worker, built once so name formatting is not timed.
struct Names {
    hosts: Vec<String>,
    regions: Vec<String>,
}

fn names(cfg: &Config, worker: usize) -> Names {
    let prefix = if cfg.disjoint {
        format!("w{worker}-")
    } else {
        String::new()
    };
    Names {
        hosts: (0..cfg.hosts).map(|i| format!("{prefix}host{i}")).collect(),
        regions: (0..cfg.regions).map(|i| format!("region{i}")).collect(),
    }
}

/// One worker's whole input, produced the same way every time. The seed differs per worker, so
/// each worker meets the values in a different order and numbers them differently.
///
/// With `partitions > 1` the worker keeps one engine per partition and sends every host to a
/// fixed one (`host index % partitions`); every engine is sealed at each seal point, so each
/// partition receives its own gap-free sequence of batches (empty ones included).
fn run_worker(
    schema: Schema,
    names: &Names,
    worker: usize,
    cfg: &Config,
    partitions: usize,
    mut sink: impl FnMut(usize, SealedBatch),
) -> Vec<Engine> {
    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
    let mut engines: Vec<Engine> = (0..partitions)
        .map(|_| Engine::new(schema.clone()))
        .collect();
    let mut rng = Lcg(1000 + worker as u64);
    for i in 0..cfg.samples {
        let host_index = (rng.next() as usize) % names.hosts.len();
        let region = &names.regions[(rng.next() as usize) % names.regions.len()];
        engines[host_index % partitions]
            .ingest(
                t0 + Duration::milliseconds(i as i64),
                [(rng.next() & 63) as f64],
                [names.hosts[host_index].as_str(), region.as_str()],
            )
            .expect("ingest");
        if (i + 1) % cfg.seal_every == 0 {
            for (p, engine) in engines.iter_mut().enumerate() {
                sink(p, engine.seal());
            }
        }
    }
    for (p, engine) in engines.iter_mut().enumerate() {
        sink(p, engine.seal());
    }
    // Returned so that the caller drops them only after taking its timestamp.
    engines
}

fn worker_batches(schema: Schema, worker: usize, cfg: &Config) -> Vec<SealedBatch> {
    let mut out = Vec::new();
    drop(run_worker(
        schema,
        &names(cfg, worker),
        worker,
        cfg,
        1,
        |_, b| out.push(b),
    ));
    out
}

fn round_robin(per_worker: &[Vec<SealedBatch>]) -> Vec<SealedBatch> {
    let mut queues: Vec<VecDeque<SealedBatch>> =
        per_worker.iter().cloned().map(Into::into).collect();
    let mut out = Vec::new();
    while queues.iter().any(|q| !q.is_empty()) {
        for q in queues.iter_mut() {
            if let Some(b) = q.pop_front() {
                out.push(b);
            }
        }
    }
    out
}

fn delta_count(batches: &[SealedBatch]) -> usize {
    batches.iter().map(|b| b.delta_count()).sum()
}

fn group_count(batches: &[SealedBatch]) -> usize {
    batches.iter().map(|b| b.group_count()).sum()
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn spread(v: &[f64]) -> (f64, f64) {
    let min = v.iter().cloned().fold(f64::MAX, f64::min);
    let max = v.iter().cloned().fold(f64::MIN, f64::max);
    (min, max)
}

/// Seconds taken to fold `batches` into `rollup`; the rollup is returned so that dropping it is
/// not part of the timing.
fn time_apply(mut rollup: RollupEngine, batches: Vec<SealedBatch>) -> (f64, RollupEngine) {
    let start = Instant::now();
    for batch in batches {
        rollup.apply(batch).expect("apply");
    }
    (start.elapsed().as_secs_f64(), rollup)
}

fn capacity(cfg: &Config) {
    let total_samples = |w: usize| (w * cfg.samples) as f64;

    // Inputs, produced once and not timed.
    let single_schema = schema();
    let single_input = worker_batches(single_schema.clone(), 0, cfg);
    let single_deltas = delta_count(&single_input);
    let single_groups = group_count(&single_input);
    let mut inputs = Vec::new();
    for &w in &cfg.workers {
        let per_worker: Vec<Vec<SealedBatch>> =
            (0..w).map(|i| worker_batches(schema(), i, cfg)).collect();
        let ordered = round_robin(&per_worker);
        let deltas = delta_count(&ordered);
        let groups = group_count(&ordered);
        inputs.push((w, ordered, deltas, groups));
    }

    let mut s_times = Vec::new();
    let mut i_times = Vec::new();
    let mut m_times: Vec<Vec<f64>> = vec![Vec::new(); inputs.len()];
    let variants = 2 + inputs.len();
    for rep in 0..cfg.reps {
        // Rotate which variant goes first so drift hits all of them alike.
        for turn in 0..variants {
            match (turn + rep) % variants {
                0 => {
                    let (t, keep) = time_apply(
                        RollupEngine::new(single_schema.clone()),
                        single_input.clone(),
                    );
                    s_times.push(t);
                    black_box(&keep); // dropped after the timing was taken
                }
                1 => {
                    let schema = schema();
                    let names = names(cfg, 0);
                    let start = Instant::now();
                    let engine = run_worker(schema, &names, 0, cfg, 1, |_, b| {
                        black_box(&b);
                    });
                    i_times.push(start.elapsed().as_secs_f64());
                    black_box(&engine);
                }
                n => {
                    let idx = n - 2;
                    let batches = inputs[idx].1.clone();
                    let (t, keep) = time_apply(RollupEngine::merging(schema()), batches);
                    m_times[idx].push(t);
                    black_box(&keep);
                }
            }
        }
    }

    let s = median(&mut s_times);
    let i = median(&mut i_times);
    let ingest_rate = cfg.samples as f64 / i / 1e6;
    println!(
        "{} hosts x {} regions, {} samples per worker, seal every {}, {} hosts per worker, {} reps",
        cfg.hosts,
        cfg.regions,
        cfg.samples,
        cfg.seal_every,
        if cfg.disjoint { "disjoint" } else { "shared" },
        cfg.reps
    );
    println!(
        "\nS  single engine, RollupEngine::new:  {:>7.1} ms  {:>6.0} ns/group  ({} deltas, {} groups)",
        s * 1e3,
        s * 1e9 / single_groups as f64,
        single_deltas,
        single_groups
    );
    println!(
        "I  one producer, ingest + seal:       {:>7.1} ms  {:>6.2} M samples/s",
        i * 1e3,
        ingest_rate
    );
    println!(
        "\n{:>7} {:>9} {:>10} {:>11} {:>8} {:>9} {:>10}",
        "workers", "M ms", "min-max", "M ns/group", "vs S", "M Msmp/s", "producers"
    );
    for (idx, (w, _, _, groups)) in inputs.iter().enumerate() {
        let (lo, hi) = spread(&m_times[idx]);
        let m = median(&mut m_times[idx]);
        let per_group = m * 1e9 / *groups as f64;
        let rate = total_samples(*w) / m / 1e6;
        println!(
            "{:>7} {:>9.1} {:>4.0}-{:<5.0} {:>11.0} {:>7.2}x {:>9.2} {:>10.1}",
            w,
            m * 1e3,
            lo * 1e3,
            hi * 1e3,
            per_group,
            per_group / (s * 1e9 / single_groups as f64),
            rate,
            rate / ingest_rate
        );
    }
    println!(
        "\nM ns/group is the coordinator's cost per group state folded (each fold touches every level)\n\
         and does not depend on how densely the workload fills a group. `vs S` compares it with the\n\
         single-engine baseline S. `producers` = (M Msmp/s) / (I Msmp/s): how many producers like I\n\
         one coordinator could drain when ingesting at full speed. It depends on how many samples\n\
         each group state aggregates (here, the samples per group per second of event time), so it\n\
         is a property of this workload, not of the engine; use M ns/group to size your own."
    );
}

fn live(cfg: &Config) {
    println!(
        "live pipeline: W producers + K merging appliers, route by {} ({} samples per worker, {} \
         logical cores available)",
        if cfg.key_route { "key" } else { "worker" },
        cfg.samples,
        thread::available_parallelism().map_or(0, |n| n.get())
    );
    println!(
        "\n{:>7} {:>8} {:>11} {:>11} {:>8} {:>9}",
        "workers", "appliers", "I Msmp/s", "P Msmp/s", "P / I", "lag ms"
    );
    for &w in &cfg.workers {
        for &k in &cfg.appliers {
            if !cfg.key_route && k > w {
                println!(
                    "{w:>7} {k:>8}   skipped: --route worker needs at least as many workers as appliers"
                );
                continue;
            }
            let mut i_rates = Vec::new();
            let mut p_rates = Vec::new();
            let mut lags = Vec::new();
            for rep in 0..cfg.reps {
                // Alternate which one goes first.
                for turn in 0..2 {
                    let with_applier = (turn + rep) % 2 == 1;
                    let run = run_live(cfg, w, k, with_applier);
                    let rate = (w * cfg.samples) as f64 / run.producers_secs / 1e6;
                    if with_applier {
                        p_rates.push(rate);
                        lags.push(run.lag_secs * 1e3);
                    } else {
                        i_rates.push(rate);
                    }
                }
            }
            let i = median(&mut i_rates);
            let p = median(&mut p_rates);
            let lag = median(&mut lags);
            println!(
                "{w:>7} {k:>8} {i:>11.2} {p:>11.2} {:>7.2}x {lag:>9.1}",
                p / i
            );
        }
    }
    println!(
        "\nI = producers only (batches discarded), P = producers + appliers, lag = time the appliers\n\
         needed after the last producer finished. Rates are millions of samples per second summed\n\
         over all producers. Every producer and applier is a thread: with fewer than W + K free\n\
         physical cores they compete, and P / I says little about the engine. With --route key,\n\
         I also includes the producers' extra cost of keeping K engines."
    );
}

struct LiveRun {
    /// Seconds until the slowest producer finished.
    producers_secs: f64,
    /// Seconds from the last producer finishing to the last batch having been applied.
    lag_secs: f64,
}

/// Samples counted by one rollup, over all groups.
fn count_total(rollup: &RollupEngine) -> u64 {
    rollup
        .snapshot()
        .query_range_by_value(
            BucketLevel::Year,
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap(),
            MeasureId(0),
            DimensionMask::new(),
        )
        .expect("query")
        .values()
        .map(|set| set.get::<Count>().expect("count").value())
        .sum()
}

fn run_live(cfg: &Config, workers: usize, appliers: usize, with_applier: bool) -> LiveRun {
    let key = cfg.key_route;
    let barrier = Arc::new(Barrier::new(workers + appliers + 1));

    // One bounded channel per applier, sized by how many producers feed it.
    let mut senders = Vec::new();
    let mut applier_threads = Vec::new();
    for a in 0..appliers {
        let feeders = if key {
            workers
        } else {
            (0..workers).filter(|w| w % appliers == a).count()
        };
        let (tx, rx) = mpsc::sync_channel::<SealedBatch>(feeders.max(1) * 4);
        senders.push(tx);
        let barrier = barrier.clone();
        let schema = schema();
        let verify = cfg.verify && with_applier;
        applier_threads.push(thread::spawn(move || {
            let mut rollup = RollupEngine::merging(schema);
            barrier.wait();
            let mut last_applied = Instant::now();
            while let Ok(batch) = rx.recv() {
                if with_applier {
                    rollup.apply(batch).expect("apply");
                }
                last_applied = Instant::now();
            }
            let counted = verify.then(|| count_total(&rollup));
            black_box(&rollup);
            (last_applied, counted)
        }));
    }

    let producers: Vec<_> = (0..workers)
        .map(|worker| {
            let barrier = barrier.clone();
            let cfg = cfg.clone();
            let txs: Vec<_> = if key {
                senders.clone()
            } else {
                vec![senders[worker % appliers].clone()]
            };
            thread::spawn(move || {
                let names = names(&cfg, worker);
                let partitions = if key { txs.len() } else { 1 };
                barrier.wait();
                let start = Instant::now();
                let engines = run_worker(schema(), &names, worker, &cfg, partitions, |p, batch| {
                    txs[p].send(batch).expect("applier is running");
                });
                let finished = Instant::now();
                // Close this producer's ends of the channels NOW. If they were dropped when the
                // thread ends, an applier could not see its channel close until after the
                // engines below had been freed, and that teardown would be counted as lag.
                drop(txs);
                black_box(&engines);
                (finished.duration_since(start).as_secs_f64(), finished)
            })
        })
        .collect();
    drop(senders);

    barrier.wait();
    let mut producers_secs = 0.0f64;
    let mut last_finished: Option<Instant> = None;
    for producer in producers {
        let (secs, finished) = producer.join().expect("producer");
        producers_secs = producers_secs.max(secs);
        last_finished = Some(last_finished.map_or(finished, |t| t.max(finished)));
    }
    let mut last_applied: Option<Instant> = None;
    let mut counted_total = 0u64;
    let mut counted_any = false;
    for applier in applier_threads {
        let (applied, counted) = applier.join().expect("applier");
        last_applied = Some(last_applied.map_or(applied, |t| t.max(applied)));
        if let Some(c) = counted {
            counted_total += c;
            counted_any = true;
        }
    }
    if counted_any {
        assert_eq!(
            counted_total,
            (workers * cfg.samples) as u64,
            "the rollups together must have counted every sample"
        );
    }
    let lag_secs = match (last_finished, last_applied) {
        (Some(finished), Some(applied)) => {
            applied.saturating_duration_since(finished).as_secs_f64()
        }
        _ => 0.0,
    };
    LiveRun {
        producers_secs,
        lag_secs,
    }
}

fn main() {
    let cfg = parse();
    match cfg.mode {
        Mode::Capacity => capacity(&cfg),
        Mode::Live => live(&cfg),
    }
}
