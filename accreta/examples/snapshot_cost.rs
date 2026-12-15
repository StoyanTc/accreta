//! Cost of taking a snapshot and of writing while a snapshot is alive.
//!
//! cargo run --release --example snapshot_cost
use std::hint::black_box;
use std::time::Instant;

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::engine::Engine;
use accreta::pipeline::RollupEngine;
use chrono::{DateTime, Duration, TimeZone, Utc};

fn schema() -> Schema {
    let mut b = Schema::builder();
    b.dimension("key");
    b.measure("v")
        .with::<Sum<f64>>()
        .with_any::<Count>()
        .with::<Min<f64>>()
        .with::<Max<f64>>();
    b.build().unwrap()
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap()
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn fmt_us(us: f64) -> String {
    if us >= 1000.0 {
        format!("{:.2} ms", us / 1000.0)
    } else {
        format!("{us:.1} us")
    }
}

fn main() {
    println!(
        "== 1. snapshot() time against the number of buckets held (no retention, 4 groups) =="
    );
    println!(
        "{:>12} {:>14} {:>12}",
        "second buckets", "total buckets", "snapshot()"
    );
    for seconds in [1_000i64, 10_000, 86_400, 300_000] {
        let keys: Vec<String> = (0..4).map(|i| format!("k{i}")).collect();
        let mut e = Engine::new(schema());
        let mut r = RollupEngine::new(e.schema().clone());
        for s in 0..seconds {
            for k in &keys {
                e.ingest(t0() + Duration::seconds(s), [1.0], [k.as_str()])
                    .unwrap();
            }
            if s % 600 == 599 {
                r.apply(e.seal()).unwrap();
            }
        }
        r.apply(e.seal()).unwrap();
        let total: usize = accreta::bucket::BucketLevel::ALL
            .iter()
            .map(|&l| r.bucket_count(l))
            .sum();
        let mut times = Vec::new();
        for _ in 0..200 {
            let t = Instant::now();
            let snap = r.snapshot();
            times.push(t.elapsed().as_secs_f64() * 1e6);
            black_box(&snap);
            drop(snap);
        }
        println!(
            "{:>12} {:>14} {:>12}",
            seconds,
            total,
            fmt_us(median(times))
        );
    }

    println!("\n== 2. one apply (1 s of data) with and without a live snapshot ==");
    println!(
        "{:>8} {:>14} {:>16} {:>14}",
        "groups", "apply, no snap", "apply, snap alive", "snapshot()"
    );
    for groups in [64usize, 1024, 8192, 65_536] {
        let keys: Vec<String> = (0..groups).map(|i| format!("key-{i:06}")).collect();
        let mut e = Engine::new(schema());
        let mut r = RollupEngine::new(e.schema().clone());
        let mut sec = 0i64;
        let mut feed = |e: &mut Engine| {
            for k in &keys {
                e.ingest(t0() + Duration::seconds(sec), [1.0], [k.as_str()])
                    .unwrap();
            }
            sec += 1;
            e.seal()
        };
        for _ in 0..3 {
            r.apply(feed(&mut e)).unwrap();
        }
        let (mut plain, mut cow, mut snap_t) = (Vec::new(), Vec::new(), Vec::new());
        let reps = if groups >= 8192 { 7 } else { 25 };
        for _ in 0..reps {
            let b = feed(&mut e);
            let t = Instant::now();
            r.apply(b).unwrap();
            plain.push(t.elapsed().as_secs_f64() * 1e6);

            let b = feed(&mut e);
            let t = Instant::now();
            let snap = r.snapshot();
            snap_t.push(t.elapsed().as_secs_f64() * 1e6);
            let t = Instant::now();
            r.apply(b).unwrap();
            cow.push(t.elapsed().as_secs_f64() * 1e6);
            drop(snap);
        }
        println!(
            "{:>8} {:>14} {:>16} {:>14}",
            groups,
            fmt_us(median(plain)),
            fmt_us(median(cow)),
            fmt_us(median(snap_t))
        );
    }
}
