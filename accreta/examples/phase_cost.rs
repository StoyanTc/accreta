//! Single-thread cost breakdown of the ingest -> seal -> drop -> prune cycle, with allocation counts.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration as Std, Instant};

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::bucket::BucketLevel;
use accreta::engine::Engine;
use accreta::retention::Retention;
use chrono::{Duration, TimeZone, Utc};

struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static FREES: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(l.size() as u64, Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        FREES.fetch_add(1, Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Counting = Counting;

fn snap() -> (u64, u64, u64) {
    (
        ALLOCS.load(Relaxed),
        FREES.load(Relaxed),
        BYTES.load(Relaxed),
    )
}

fn main() {
    let hosts_n: usize = std::env::args().nth(1).map_or(64, |s| s.parse().unwrap());
    let retention_on = std::env::args().nth(2).as_deref() != Some("noprune");
    let mut b = Schema::builder();
    b.dimension("host")
        .dimension("region")
        .measure("value")
        .with::<Sum<f64>>()
        .with_any::<Count>()
        .with::<Min<f64>>()
        .with::<Max<f64>>();
    let schema = b.build().unwrap();
    let hosts: Vec<String> = (0..hosts_n).map(|i| format!("host-{i}")).collect();
    let regions = ["r0", "r1", "r2", "r3"];
    let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();
    let n = 1_500_000usize;
    let seal_every = 20_000usize;

    for rep in 0..3 {
        let mut e = if retention_on {
            Engine::with_retention(
                schema.clone(),
                Retention::new().keep(BucketLevel::Second, Duration::seconds(10)),
            )
        } else {
            Engine::new(schema.clone())
        };
        let (mut t_ing, mut t_seal, mut t_drop, mut t_prune) =
            (Std::ZERO, Std::ZERO, Std::ZERO, Std::ZERO);
        let mut a = [(0u64, 0u64, 0u64); 4];
        let mut chunk = Instant::now();
        let mut s0 = snap();
        for i in 0..n {
            e.ingest(
                t0 + Duration::milliseconds(i as i64),
                [i as f64],
                [hosts[i % hosts_n].as_str(), regions[i % 4]],
            )
            .unwrap();
            if i % seal_every == seal_every - 1 {
                t_ing += chunk.elapsed();
                let s1 = snap();
                a[0].0 += s1.0 - s0.0;
                a[0].1 += s1.1 - s0.1;
                a[0].2 += s1.2 - s0.2;
                let t = Instant::now();
                let batch = e.seal();
                t_seal += t.elapsed();
                let s2 = snap();
                a[1].0 += s2.0 - s1.0;
                a[1].1 += s2.1 - s1.1;
                a[1].2 += s2.2 - s1.2;
                let t = Instant::now();
                drop(batch);
                t_drop += t.elapsed();
                let s3 = snap();
                a[2].0 += s3.0 - s2.0;
                a[2].1 += s3.1 - s2.1;
                a[2].2 += s3.2 - s2.2;
                let t = Instant::now();
                e.prune();
                t_prune += t.elapsed();
                let s4 = snap();
                a[3].0 += s4.0 - s3.0;
                a[3].1 += s4.1 - s3.1;
                a[3].2 += s4.2 - s3.2;
                chunk = Instant::now();
                s0 = snap();
            }
        }
        if rep == 2 {
            let tot = (t_ing + t_seal + t_drop + t_prune).as_secs_f64();
            println!(
                "hosts={hosts_n} retention={retention_on}: total {:.0} ns/sample  ({:.2} M/s)",
                tot / n as f64 * 1e9,
                n as f64 / tot / 1e6
            );
            for (name, t, (al, fr, by)) in [
                ("ingest", t_ing, a[0]),
                ("seal (clone)", t_seal, a[1]),
                ("drop batch", t_drop, a[2]),
                ("prune", t_prune, a[3]),
            ] {
                println!(
                    "  {name:<13} {:>6.1} ns/sample {:>5.1}% | allocs/sample {:>5.3}  frees/sample {:>5.3}  bytes/sample {:>6.1}",
                    t.as_secs_f64() / n as f64 * 1e9,
                    t.as_secs_f64() / tot * 100.0,
                    al as f64 / n as f64,
                    fr as f64 / n as f64,
                    by as f64 / n as f64
                );
            }
        }
    }
}
