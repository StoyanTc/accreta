//! Memory profile of the engine and the seal/apply pipeline, using a byte-counting allocator.
//!
//! cargo run --release --example memory_profile
//!
//! Numbers are LIVE REQUESTED BYTES (what the program asked the allocator for), plus the number
//! of live allocations. Real memory use is higher: most allocators add roughly 8-16 bytes of
//! bookkeeping and round sizes up per allocation, so "real ~ bytes + 16 x allocations" is a
//! reasonable estimate. Single-threaded on purpose: the counters are process-wide.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum, TDigest};
use accreta::bucket::BucketLevel;
use accreta::dimensions::DimensionDictionaries;
use accreta::engine::Engine;
use accreta::pipeline::RollupEngine;
use accreta::retention::Retention;
use chrono::{DateTime, Duration, TimeZone, Utc};

struct Counting;
static BYTES: AtomicI64 = AtomicI64::new(0);
static ALLOCS: AtomicI64 = AtomicI64::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        BYTES.fetch_add(l.size() as i64, Relaxed);
        ALLOCS.fetch_add(1, Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        BYTES.fetch_sub(l.size() as i64, Relaxed);
        ALLOCS.fetch_sub(1, Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Counting = Counting;

fn live() -> (i64, i64) {
    (BYTES.load(Relaxed), ALLOCS.load(Relaxed))
}

/// Run `f`, returning its result and the net live bytes / allocations it left behind.
fn delta<T>(f: impl FnOnce() -> T) -> (T, i64, i64) {
    let (b0, c0) = live();
    let t = f();
    let (b1, c1) = live();
    (t, b1 - b0, c1 - c0)
}

fn kb(b: i64) -> String {
    if b.abs() >= 10_000_000 {
        format!("{:.1} MB", b as f64 / 1e6)
    } else if b.abs() >= 10_000 {
        format!("{:.1} KB", b as f64 / 1e3)
    } else {
        format!("{b} B")
    }
}

#[derive(Clone, Copy)]
enum Kind {
    SumOnly,
    Four,
    Digest,
}

fn schema(kind: Kind) -> Schema {
    let mut b = Schema::builder();
    b.dimension("key");
    match kind {
        Kind::SumOnly => {
            b.measure("v").with::<Sum<f64>>();
        }
        Kind::Four => {
            b.measure("v")
                .with::<Sum<f64>>()
                .with_any::<Count>()
                .with::<Min<f64>>()
                .with::<Max<f64>>();
        }
        Kind::Digest => {
            b.measure("v")
                .with::<Sum<f64>>()
                .with_any::<Count>()
                .with::<TDigest>();
        }
    }
    b.build().unwrap()
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap()
}

fn keys(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("key-{i:06}")).collect()
}

/// (bytes, allocations) per group and fixed (bytes, allocations) per second-bucket.
fn group_cost(kind: Kind) -> ((f64, f64), (f64, f64)) {
    const BIG: usize = 4096;
    let ks = keys(BIG);
    let mut e = Engine::new(schema(kind));
    // Intern every key first, in a far-away second, so the dictionary cost is excluded below.
    for k in &ks {
        e.ingest(t0() + Duration::days(1), [1.0], [k.as_str()])
            .unwrap();
    }
    let (_, b1, c1) = delta(|| e.ingest(t0(), [1.0], [ks[0].as_str()]).unwrap());
    let (_, bn, cn) = delta(|| {
        for k in &ks {
            e.ingest(t0() + Duration::seconds(1), [1.0], [k.as_str()])
                .unwrap();
        }
    });
    let pg_b = (bn - b1) as f64 / (BIG - 1) as f64;
    let pg_c = (cn - c1) as f64 / (BIG - 1) as f64;
    ((pg_b, pg_c), (b1 as f64 - pg_b, c1 as f64 - pg_c))
}

/// Resident set size, where the OS lets us read it cheaply (Linux only).
fn rss() -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: i64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(pages * 4096)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn main() {
    println!("== 1. Cost of one group inside one second bucket (dictionary excluded) ==");
    println!(
        "{:<34} {:>12} {:>12} | {:>14}",
        "aggregates on the measure", "per group", "allocs/group", "per bucket (fixed)"
    );
    let mut four = ((0.0, 0.0), (0.0, 0.0));
    for (name, kind) in [
        ("Sum", Kind::SumOnly),
        ("Sum+Count+Min+Max", Kind::Four),
        ("Sum+Count+TDigest (1 sample)", Kind::Digest),
    ] {
        let r = group_cost(kind);
        if matches!(kind, Kind::Four) {
            four = r;
        }
        println!(
            "{:<34} {:>10.0} B {:>12.1} | {:>10.0} B, {:.1} allocs",
            name, r.0.0, r.0.1, r.1.0, r.1.1
        );
    }

    println!("\n== 2. TDigest: group size grows with samples, then is bounded by compression ==");
    for n in [1usize, 100, 1_000, 10_000, 100_000] {
        let mut e = Engine::new(schema(Kind::Digest));
        e.ingest(t0(), [0.0], ["warm"]).unwrap();
        let (b0, _) = live();
        for i in 0..n {
            e.ingest(t0(), [i as f64], ["warm"]).unwrap();
        }
        let (b1, _) = live();
        println!(
            "  {n:>7} samples in one group: +{} vs 1 sample",
            kb(b1 - b0)
        );
    }

    println!(
        "\n== 3. Memory does not depend on sample count, only on distinct buckets x groups =="
    );
    let mut e = Engine::new(schema(Kind::Four));
    e.ingest(t0(), [1.0], ["only"]).unwrap();
    let (b0, _) = live();
    for i in 0..1_000_000 {
        e.ingest(t0(), [i as f64], ["only"]).unwrap();
    }
    let (b1, _) = live();
    println!(
        "  1,000,000 extra samples into the same group: {} change in live memory",
        kb(b1 - b0)
    );

    println!("\n== 4. String dictionary: cost per distinct dimension value ==");
    for len in [12usize, 40] {
        let mut d = DimensionDictionaries::new(1);
        let vals: Vec<String> = (0..50_000).map(|i| format!("{i:0len$}")).collect();
        let (_, b, c) = delta(|| {
            for v in &vals {
                d.dictionaries[0].get_or_insert(v);
            }
        });
        println!(
            "  {len:>2}-byte values: {:.0} B and {:.1} allocs per distinct value",
            b as f64 / 50_000.0,
            c as f64 / 50_000.0
        );
    }

    println!("\n== 5. One hour of 1 s data, 64 groups, 4 aggregates: where do the levels sit? ==");
    let ks = keys(64);
    let mut e = Engine::new(schema(Kind::Four));
    let (_, ingest_b, _) = delta(|| {
        for s in 0..3600 {
            for k in &ks {
                e.ingest(t0() + Duration::seconds(s), [s as f64], [k.as_str()])
                    .unwrap();
            }
        }
    });
    println!(
        "  after ingest (Second level only, 230,400 samples): {}",
        kb(ingest_b)
    );
    let (_, roll_b, _) = delta(|| e.rollup());
    println!(
        "  rollup adds all coarser levels:                    {}",
        kb(roll_b)
    );
    println!("  {:<8} {:>8} {:>10}", "level", "buckets", "groups");
    for level in BucketLevel::ALL {
        let groups: usize = e.buckets(level).map(|b| b.group_count()).sum();
        println!(
            "  {:<8} {:>8} {:>10}",
            format!("{level:?}"),
            e.bucket_count(level),
            groups
        );
    }
    let per_group = four.0.0;
    println!(
        "  => at ~{per_group:.0} B/group, a coarse level costs 1 group per period per series; Second dominates."
    );
    match rss() {
        Some(r) => println!(
            "  process RSS {} for {} live requested bytes: real memory is about {:.2}x the requested bytes here",
            kb(r),
            kb(live().0),
            r as f64 / live().0 as f64
        ),
        None => {
            println!("  (compare with the process memory shown by Task Manager / your OS tools)")
        }
    }
    drop(e);

    println!(
        "\n== 6. Steady state with retention (64 groups, 1 sample/group/s, keep Second 10 s) =="
    );
    let base = live().0;
    let retention = Retention::new().keep(BucketLevel::Second, Duration::seconds(10));
    let mut e = Engine::with_retention(schema(Kind::Four), retention);
    let mut r = RollupEngine::with_retention(
        e.schema().clone(),
        Retention::new()
            .keep(BucketLevel::Second, Duration::seconds(10))
            .keep(BucketLevel::Minute, Duration::minutes(5)),
    );
    print!("  engine + rollup live memory at t = ");
    for s in 0..1200i64 {
        for k in &ks {
            e.ingest(t0() + Duration::seconds(s), [s as f64], [k.as_str()])
                .unwrap();
        }
        if s % 20 == 19 {
            r.apply(e.seal()).unwrap();
            e.prune();
            r.prune();
        }
        if s % 200 == 199 {
            print!("{}s: {}   ", s + 1, kb(live().0 - base));
        }
    }
    println!();

    println!("\n== 7. Pipeline overheads ==");
    let (batch, bb, bc) = {
        for s in 0..20i64 {
            for k in &ks {
                e.ingest(t0() + Duration::seconds(2000 + s), [1.0], [k.as_str()])
                    .unwrap();
            }
        }
        delta(|| e.seal())
    };
    println!(
        "  one sealed batch (20 s x 64 groups = {} contributions): {} in {} allocations",
        batch.delta_count(),
        kb(bb),
        bc
    );
    let (snap, sb, _) = delta(|| r.snapshot());
    println!(
        "  RollupEngine::snapshot() while nothing changed:        {} (shares every bucket)",
        kb(sb)
    );
    let (_, with_snap, _) = delta(|| r.apply(batch).unwrap());
    println!(
        "  next apply while that snapshot is alive:               {} (copy-on-write of touched buckets)",
        kb(with_snap)
    );
    drop(snap);
    for s in 0..20i64 {
        for k in &ks {
            e.ingest(t0() + Duration::seconds(2100 + s), [1.0], [k.as_str()])
                .unwrap();
        }
    }
    let batch2 = e.seal();
    let (_, no_snap, _) = delta(|| r.apply(batch2).unwrap());
    println!(
        "  the same kind of apply with no snapshot alive:         {}",
        kb(no_snap)
    );

    drop((e, r));

    println!(
        "\n== 8. Engine + RollupEngine hold the same second-level data twice unless the engine prunes =="
    );
    let ks = keys(64);
    for (label, keep_second) in [
        ("engine never prunes", None),
        ("engine keeps Second 10 s", Some(10)),
    ] {
        let base = live().0;
        let mut e = match keep_second {
            None => Engine::new(schema(Kind::Four)),
            Some(sec) => Engine::with_retention(
                schema(Kind::Four),
                Retention::new().keep(BucketLevel::Second, Duration::seconds(sec)),
            ),
        };
        let mut r = RollupEngine::new(e.schema().clone());
        for s in 0..3600i64 {
            for k in &ks {
                e.ingest(t0() + Duration::seconds(s), [s as f64], [k.as_str()])
                    .unwrap();
            }
            if s % 20 == 19 {
                r.apply(e.seal()).unwrap();
                e.prune();
            }
        }
        let total = live().0 - base;
        let (snap, snap_b, _) = delta(|| r.snapshot());
        println!(
            "  {label:<26} engine + rollup (1 h of data): {}   snapshot of the rollup: {}",
            kb(total),
            kb(snap_b)
        );
        drop((snap, e, r));
    }

    println!("\n== 9. Copy-on-write cost of a live snapshot grows with the number of groups ==");
    for groups in [64usize, 1024, 8192] {
        let ks = keys(groups);
        let mut e = Engine::new(schema(Kind::Four));
        let mut r = RollupEngine::new(e.schema().clone());
        let feed = |e: &mut Engine, r: &mut RollupEngine, sec: i64, snapshot: bool| -> i64 {
            for k in &ks {
                e.ingest(t0() + Duration::seconds(sec), [1.0], [k.as_str()])
                    .unwrap();
            }
            let batch = e.seal();
            let snap = snapshot.then(|| r.snapshot());
            let (_, b, _) = delta(|| r.apply(batch).unwrap());
            drop(snap);
            b
        };
        feed(&mut e, &mut r, 0, false);
        feed(&mut e, &mut r, 1, false);
        let plain = feed(&mut e, &mut r, 2, false);
        let cow = feed(&mut e, &mut r, 3, true);
        let extra = cow - plain;
        println!(
            "  {groups:>5} groups: a live snapshot makes the next apply hold {:>9} extra ({:.2} KB per group)",
            kb(extra),
            extra as f64 / groups as f64 / 1e3
        );
    }
}
