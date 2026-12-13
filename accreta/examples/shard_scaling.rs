//! Multi-core scaling benchmark for the seal -> apply pipeline.
//!
//! Each shard = one producer thread (owns an `Engine`) + one applier thread (owns a
//! `RollupEngine`). Run on an otherwise idle machine, in release mode:
//!
//! ```text
//! cargo run --release --example shard_scaling -- --shards 1,2,3,4 --reps 5
//! ```
//!
//! Options (all optional):
//!   --shards 1,2,4      shard counts to sweep
//!   --samples N         samples per shard per run          (default 1500000)
//!   --hosts N           distinct values of dimension 1     (default 64)
//!   --regions N         distinct values of dimension 2     (default 4)
//!   --seal-every N      samples between seals              (default 20000)
//!   --mode M            pipeline | ingest | control        (default pipeline)
//!                         ingest   = producers only; sealed batches are discarded
//!                         control  = allocation-free pure-CPU loop, no accreta at all. It shows
//!                                    how well THIS MACHINE scales, as an upper bound.
//!   --prune             keep memory flat: short retention, prune after every seal/apply
//!   --ab                comparison for noisy machines: runs, interleaved in the SAME process,
//!                       (A) ingest with a shared schema, (B) ingest with per-shard schemas,
//!                       (P) the full pipeline and (C) the pure-CPU control, rotating the order
//!                       every repetition. Machine
//!                       drift (thermal throttling, background load) then hits all three alike.
//!   --own-schema        give every shard its OWN `Schema` instance instead of clones of one.
//!                       Clones share reference-counted data, so every thread would otherwise
//!                       update the same atomic counters; this flag shows how much that costs.
//!   --reps N            repetitions per shard count; the median is reported (default 3)
//!
//! Timing starts when every thread has passed a barrier and stops when each thread finishes
//! its work. Spawning threads and dropping the engines afterwards are NOT measured.

use std::hint::black_box;
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration as StdDuration, Instant};

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::bucket::BucketLevel;
use accreta::engine::Engine;
use accreta::pipeline::{RollupEngine, SealedBatch};
use accreta::retention::Retention;
use chrono::{Duration, TimeZone, Utc};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Pipeline,
    Ingest,
    Control,
}

#[derive(Clone)]
struct Config {
    shards: Vec<usize>,
    samples: usize,
    hosts: usize,
    regions: usize,
    seal_every: usize,
    mode: Mode,
    prune: bool,
    own_schema: bool,
    ab: bool,
    reps: usize,
}

fn parse() -> Config {
    let mut c = Config {
        shards: vec![1, 2, 4],
        samples: 1_500_000,
        hosts: 64,
        regions: 4,
        seal_every: 20_000,
        mode: Mode::Pipeline,
        prune: false,
        own_schema: false,
        ab: false,
        reps: 3,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--prune" {
            c.prune = true;
            i += 1;
            continue;
        }
        if args[i] == "--ab" {
            c.ab = true;
            i += 1;
            continue;
        }
        if args[i] == "--own-schema" {
            c.own_schema = true;
            i += 1;
            continue;
        }
        let value = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--shards" => {
                c.shards = value
                    .split(',')
                    .map(|s| s.parse().expect("--shards"))
                    .collect()
            }
            "--samples" => c.samples = value.parse().expect("--samples"),
            "--hosts" => c.hosts = value.parse().expect("--hosts"),
            "--regions" => c.regions = value.parse().expect("--regions"),
            "--seal-every" => c.seal_every = value.parse().expect("--seal-every"),
            "--reps" => c.reps = value.parse().expect("--reps"),
            "--mode" => {
                c.mode = match value.as_str() {
                    "pipeline" => Mode::Pipeline,
                    "ingest" => Mode::Ingest,
                    "control" => Mode::Control,
                    other => panic!("unknown mode {other}"),
                }
            }
            other => panic!("unknown option {other}"),
        }
        i += 2;
    }
    c
}

struct Run {
    producers: StdDuration,
    total: StdDuration,
}

/// Pure-CPU, allocation-free work of roughly the same size as the real ingest loop.
fn control_work(samples: usize, seed: u64) -> u64 {
    let mut x = seed | 1;
    let mut table = [0u64; 256];
    for _ in 0..samples * 40 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        table[(x & 255) as usize] = table[(x & 255) as usize].wrapping_add(x >> 56);
    }
    black_box(table.iter().sum())
}

fn build_schema() -> Schema {
    let mut b = Schema::builder();
    b.dimension("host")
        .dimension("region")
        .measure("value")
        .with::<Sum<f64>>()
        .with_any::<Count>()
        .with::<Min<f64>>()
        .with::<Max<f64>>();
    b.build().unwrap()
}

fn run_once(c: &Config, schema: &Schema, shards: usize) -> Run {
    let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();
    let hosts: Vec<String> = (0..c.hosts).map(|i| format!("host-{i}")).collect();
    let regions: Vec<String> = (0..c.regions).map(|i| format!("region-{i}")).collect();
    let barrier = Arc::new(Barrier::new(shards + 1));

    let mut producers = Vec::new();
    let mut appliers = Vec::new();

    for shard in 0..shards {
        // A producer and its applier must share a schema; different shards need not.
        let shard_schema = if c.own_schema {
            build_schema()
        } else {
            schema.clone()
        };
        let tx = if c.mode == Mode::Pipeline {
            let (tx, rx) = mpsc::channel::<SealedBatch>();
            let applier_schema = shard_schema.clone();
            let prune = c.prune;
            appliers.push(thread::spawn(move || {
                let retention = Retention::new()
                    .keep(BucketLevel::Second, Duration::seconds(10))
                    .keep(BucketLevel::Minute, Duration::minutes(5));
                let mut rollup = if prune {
                    RollupEngine::with_retention(applier_schema, retention)
                } else {
                    RollupEngine::new(applier_schema)
                };
                for batch in rx {
                    rollup.apply(batch).unwrap();
                    if prune {
                        rollup.prune();
                    }
                }
                // The end time is taken BEFORE the engine is dropped.
                (Instant::now(), rollup)
            }));
            Some(tx)
        } else {
            None
        };

        let schema = shard_schema;
        let barrier = barrier.clone();
        let (hosts, regions) = (hosts.clone(), regions.clone());
        let (samples, seal_every, mode, prune) = (c.samples, c.seal_every, c.mode, c.prune);
        producers.push(thread::spawn(move || {
            if mode == Mode::Control {
                barrier.wait();
                let result = control_work(samples, shard as u64 + 1);
                return (Instant::now(), black_box(result), None);
            }

            let mut engine = if prune {
                Engine::with_retention(
                    schema,
                    Retention::new().keep(BucketLevel::Second, Duration::seconds(10)),
                )
            } else {
                Engine::new(schema)
            };
            barrier.wait();
            for i in 0..samples {
                let ts = t0 + Duration::milliseconds(i as i64);
                engine
                    .ingest(
                        ts,
                        [i as f64],
                        [
                            hosts[i % hosts.len()].as_str(),
                            regions[i % regions.len()].as_str(),
                        ],
                    )
                    .unwrap();
                if i % seal_every == seal_every - 1 {
                    let batch = engine.seal();
                    if let Some(tx) = &tx {
                        tx.send(batch).unwrap();
                    }
                    if prune {
                        engine.prune();
                    }
                }
            }
            let last = engine.seal();
            if let Some(tx) = &tx {
                tx.send(last).unwrap();
            }
            // The end time is taken BEFORE the engine is dropped.
            (Instant::now(), 0, Some(engine))
        }));
    }

    barrier.wait();
    let start = Instant::now();

    // Keep every engine alive until all timestamps are taken, so teardown is never measured.
    let mut producer_end = start;
    let mut keep_engines = Vec::new();
    for p in producers {
        let (end, _, engine) = p.join().unwrap();
        producer_end = producer_end.max(end);
        keep_engines.push(engine);
    }
    let mut total_end = producer_end;
    let mut keep_rollups = Vec::new();
    for a in appliers {
        let (end, rollup) = a.join().unwrap();
        total_end = total_end.max(end);
        keep_rollups.push(rollup);
    }
    let run = Run {
        producers: producer_end.duration_since(start),
        total: total_end.duration_since(start),
    };
    drop((keep_engines, keep_rollups));
    run
}

fn median_f64(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Interleaved comparison: shared schema vs per-shard schemas, calibrated by a pure-CPU control.
fn run_ab(c: &Config, schema: &Schema) {
    println!(
        "Interleaved, {} reps, order rotated each rep.\n  \
         A = ingest only (shared schema)   B = ingest only (own schema per shard)\n  \
         P = full pipeline: same producers as A plus one applier thread each\n  \
         C = control (pure CPU, arbitrary units)",
        c.reps
    );
    println!(
        "{:>6} {:>9} {:>9} {:>9} {:>9} {:>8} {:>8} {:>8} {:>8}",
        "shards", "A M/s", "B M/s", "P M/s", "C", "B / A", "P / A", "A eff*", "B eff*"
    );
    let _ = run_once(c, schema, 1); // warm-up

    let (mut base_a, mut base_b) = (None, None);
    for &shards in &c.shards {
        let mut rates: [Vec<f64>; 4] = [vec![], vec![], vec![], vec![]];
        for rep in 0..c.reps {
            let mut order = [0usize, 1, 2, 3];
            order.rotate_left(rep % 4);
            for variant in order {
                let mut cfg = c.clone();
                cfg.mode = match variant {
                    2 => Mode::Control,
                    3 => Mode::Pipeline,
                    _ => Mode::Ingest,
                };
                cfg.own_schema = variant == 1;
                let run = run_once(&cfg, schema, shards);
                rates[variant]
                    .push((shards * c.samples) as f64 / run.producers.as_secs_f64() / 1e6);
            }
        }
        let [a, b, ctl, p] = rates.map(median_f64);
        // Efficiency relative to what pure CPU work achieves on this machine at the same
        // moment and thread count, normalised to the first row.
        let (ra, rb) = (a / ctl, b / ctl);
        let ea = ra / *base_a.get_or_insert(ra) * 100.0;
        let eb = rb / *base_b.get_or_insert(rb) * 100.0;
        println!(
            "{:>6} {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>7.2}x {:>7.2}x {:>7.0}% {:>7.0}%",
            shards,
            a,
            b,
            p,
            ctl,
            b / a,
            p / a,
            ea,
            eb
        );
    }
    println!(
        "\n* eff = (ingest rate / control rate at the same thread count), relative to the first row.\n  \
         On a CPU with SMT, 100% is not reachable beyond the physical core count.\n  \
         B / A well above 1.0 at 4+ shards would mean a shared schema costs throughput.\n  \
         P / A below 1.0 is what the appliers (the fold side) cost the producers; note P runs\n  \
         twice as many threads as A at the same shard count."
    );
}

fn median(mut v: Vec<StdDuration>) -> StdDuration {
    v.sort();
    v[v.len() / 2]
}

fn main() {
    let c = parse();
    let schema = build_schema();

    let mode = match c.mode {
        Mode::Pipeline => "pipeline",
        Mode::Ingest => "ingest",
        Mode::Control => "control",
    };
    println!(
        "mode={mode} prune={} own-schema={} cpus={} samples/shard={} hosts={} regions={} seal-every={} reps={}",
        c.prune,
        c.own_schema,
        thread::available_parallelism().map_or(0, |n| n.get()),
        c.samples,
        c.hosts,
        c.regions,
        c.seal_every,
        c.reps
    );
    println!(
        "{:>6} {:>7} {:>11} {:>8} {:>8} {:>14} {:>11} {:>9}",
        "shards", "threads", "median M/s", "min", "max", "per-shard M/s", "efficiency", "drain ms"
    );

    if c.ab {
        run_ab(&c, &schema);
        return;
    }
    let _ = run_once(&c, &schema, 1); // warm-up, not reported

    let mut baseline_per_shard = None;
    for &shards in &c.shards {
        let runs: Vec<Run> = (0..c.reps).map(|_| run_once(&c, &schema, shards)).collect();
        let producers = median(runs.iter().map(|r| r.producers).collect());
        let drain = median(runs.iter().map(|r| r.total - r.producers).collect());

        let total_samples = (shards * c.samples) as f64;
        let rate = total_samples / producers.as_secs_f64() / 1e6;
        let mut rates: Vec<f64> = runs
            .iter()
            .map(|r| total_samples / r.producers.as_secs_f64() / 1e6)
            .collect();
        rates.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let (rate_min, rate_max) = (rates[0], rates[rates.len() - 1]);
        let per_shard = rate / shards as f64;
        let base = *baseline_per_shard.get_or_insert(per_shard);
        let threads = if c.mode == Mode::Pipeline {
            shards * 2
        } else {
            shards
        };
        println!(
            "{:>6} {:>7} {:>11.2} {:>8.2} {:>8.2} {:>14.2} {:>10.0}% {:>9.0}",
            shards,
            threads,
            rate,
            rate_min,
            rate_max,
            per_shard,
            per_shard / base * 100.0,
            drain.as_secs_f64() * 1e3
        );
    }
    println!("\nefficiency = per-shard rate relative to the first row; 100% is perfect scaling.");
    println!("drain ms   = time the appliers needed after the producers finished (queue backlog).");
    println!("min/max    = slowest and fastest repetition; a wide gap means the run was noisy.");
    println!("control mode rates are in arbitrary units: compare the efficiency column only.");
}
