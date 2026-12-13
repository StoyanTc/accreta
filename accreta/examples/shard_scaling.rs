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
//!   --shards 1,2,4      shard counts to sweep (producers + appliers = 2 x shards threads)
//!   --samples N         samples per shard per run          (default 1500000)
//!   --hosts N           distinct values of dimension 1     (default 64)
//!   --regions N         distinct values of dimension 2     (default 4)
//!   --seal-every N      samples between seals              (default 20000)
//!   --mode M            pipeline | ingest                  (default pipeline)
//!                       ingest = producers only; seals are discarded, no applier threads
//!   --reps N            repetitions per shard count; the median is reported (default 3)

use std::sync::mpsc;
use std::thread;
use std::time::{Duration as StdDuration, Instant};

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::engine::Engine;
use accreta::pipeline::{RollupEngine, SealedBatch};
use chrono::{Duration, TimeZone, Utc};

struct Config {
    shards: Vec<usize>,
    samples: usize,
    hosts: usize,
    regions: usize,
    seal_every: usize,
    pipeline: bool,
    reps: usize,
}

fn parse() -> Config {
    let mut c = Config {
        shards: vec![1, 2, 4],
        samples: 1_500_000,
        hosts: 64,
        regions: 4,
        seal_every: 20_000,
        pipeline: true,
        reps: 3,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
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
            "--mode" => c.pipeline = value != "ingest",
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

fn run_once(c: &Config, schema: &Schema, shards: usize) -> Run {
    let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();
    let hosts: Vec<String> = (0..c.hosts).map(|i| format!("host-{i}")).collect();
    let regions: Vec<String> = (0..c.regions).map(|i| format!("region-{i}")).collect();

    let start = Instant::now();
    let mut producers = Vec::new();
    let mut appliers = Vec::new();

    for _ in 0..shards {
        let tx = if c.pipeline {
            let (tx, rx) = mpsc::channel::<SealedBatch>();
            let applier_schema = schema.clone();
            appliers.push(thread::spawn(move || {
                let mut rollup = RollupEngine::new(applier_schema);
                for batch in rx {
                    rollup.apply(batch).unwrap();
                }
                rollup
            }));
            Some(tx)
        } else {
            None
        };

        let schema = schema.clone();
        let (hosts, regions) = (hosts.clone(), regions.clone());
        let (samples, seal_every) = (c.samples, c.seal_every);
        producers.push(thread::spawn(move || {
            let mut engine = Engine::new(schema);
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
                }
            }
            let last = engine.seal();
            if let Some(tx) = &tx {
                tx.send(last).unwrap();
            }
        }));
    }

    for p in producers {
        p.join().unwrap();
    }
    let producers_done = start.elapsed();
    for a in appliers {
        a.join().unwrap();
    }
    Run {
        producers: producers_done,
        total: start.elapsed(),
    }
}

fn median(mut v: Vec<StdDuration>) -> StdDuration {
    v.sort();
    v[v.len() / 2]
}

fn main() {
    let c = parse();
    let mut b = Schema::builder();
    b.dimension("host")
        .dimension("region")
        .measure("value")
        .with::<Sum<f64>>()
        .with_any::<Count>()
        .with::<Min<f64>>()
        .with::<Max<f64>>();
    let schema = b.build().unwrap();

    let cpus = thread::available_parallelism().map_or(0, |n| n.get());
    println!(
        "mode={} cpus={} samples/shard={} hosts={} regions={} seal-every={} reps={}",
        if c.pipeline { "pipeline" } else { "ingest" },
        cpus,
        c.samples,
        c.hosts,
        c.regions,
        c.seal_every,
        c.reps
    );
    println!(
        "{:>6} {:>7} {:>14} {:>14} {:>11} {:>10}",
        "shards", "threads", "ingest M/s", "per-shard M/s", "efficiency", "drain ms"
    );

    // Warm-up run (page faults, CPU frequency ramp); not reported.
    let _ = run_once(&c, &schema, 1);

    let mut baseline_per_shard = None;
    for &shards in &c.shards {
        let runs: Vec<Run> = (0..c.reps).map(|_| run_once(&c, &schema, shards)).collect();
        let producers = median(runs.iter().map(|r| r.producers).collect());
        let drain = median(runs.iter().map(|r| r.total - r.producers).collect());

        let total_samples = (shards * c.samples) as f64;
        let rate = total_samples / producers.as_secs_f64() / 1e6;
        let per_shard = rate / shards as f64;
        let base = *baseline_per_shard.get_or_insert(per_shard);
        let threads = if c.pipeline { shards * 2 } else { shards };
        println!(
            "{:>6} {:>7} {:>14.2} {:>14.2} {:>10.0}% {:>10.0}",
            shards,
            threads,
            rate,
            per_shard,
            per_shard / base * 100.0,
            drain.as_secs_f64() * 1e3
        );
    }
    println!("\nefficiency = per-shard rate relative to the first row; 100% is perfect scaling.");
    println!("drain ms   = time the appliers needed after the producers finished (queue backlog).");
}
