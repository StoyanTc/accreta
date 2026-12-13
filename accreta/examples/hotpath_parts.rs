//! Microbenchmarks of the pieces that make up one `Engine::ingest`.
use std::collections::{BTreeMap, HashMap};
use std::hint::black_box;
use std::time::Instant;

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::bucket::BucketLevel;
use accreta::engine::Engine;
use chrono::{DateTime, Duration, TimeZone, Utc};

fn time(name: &str, n: usize, mut f: impl FnMut(usize)) -> f64 {
    for i in 0..n / 10 {
        f(i);
    }
    let t = Instant::now();
    for i in 0..n {
        f(i);
    }
    let ns = t.elapsed().as_secs_f64() / n as f64 * 1e9;
    println!("{name:<52} {ns:>7.1} ns");
    ns
}

fn engine_ns(label: &str, schema: Schema, hosts: usize, regions: usize, dims: usize) -> f64 {
    let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();
    let hs: Vec<String> = (0..hosts).map(|i| format!("host-{i}")).collect();
    let rs: Vec<String> = (0..regions).map(|i| format!("region-{i}")).collect();
    let n = 1_000_000;
    let mut e = Engine::new(schema);
    let start = Instant::now();
    for i in 0..n {
        let ts = t0 + Duration::milliseconds((i % 5000) as i64); // 5 buckets, bounded memory
        if dims == 2 {
            e.ingest(
                ts,
                [i as f64],
                [hs[i % hosts].as_str(), rs[i % regions].as_str()],
            )
            .unwrap();
        } else {
            e.ingest(ts, [i as f64], [hs[i % hosts].as_str()]).unwrap();
        }
    }
    let ns = start.elapsed().as_secs_f64() / n as f64 * 1e9;
    println!("{label:<52} {ns:>7.1} ns");
    ns
}

fn schema(dims: usize, full: bool) -> Schema {
    let mut b = Schema::builder();
    b.dimension("host");
    if dims == 2 {
        b.dimension("region");
    }
    if full {
        b.measure("value")
            .with::<Sum<f64>>()
            .with_any::<Count>()
            .with::<Min<f64>>()
            .with::<Max<f64>>();
    } else {
        b.measure("value").with::<Sum<f64>>();
    }
    b.build().unwrap()
}

fn main() {
    let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();
    println!("-- primitives (each includes ~1ns loop overhead) --");
    let base = time(
        "t0 + Duration::milliseconds(i)  [baseline]",
        20_000_000,
        |i| {
            black_box(t0 + Duration::milliseconds(i as i64));
        },
    );
    let trunc = time("  + BucketLevel::Second.truncate()", 20_000_000, |i| {
        black_box(BucketLevel::Second.truncate(t0 + Duration::milliseconds(i as i64)));
    });
    println!("  => truncate alone ~ {:.1} ns", trunc - base);
    let end = time(
        "  + truncate + bucket_end (as in classify)",
        20_000_000,
        |i| {
            let s = BucketLevel::Second.truncate(t0 + Duration::milliseconds(i as i64));
            black_box(BucketLevel::Second.bucket_end(BucketLevel::Second.truncate(s)));
        },
    );
    println!(
        "  => classify-style floor check ~ {:.1} ns extra",
        end - trunc
    );

    let names: Vec<String> = (0..64).map(|i| format!("host-{i}")).collect();
    let dict: HashMap<String, u32> = names.iter().cloned().zip(0..).collect();
    time(
        "SipHash HashMap<String,u32>.get(&str)   x1",
        20_000_000,
        |i| {
            black_box(dict.get(names[i % 64].as_str()));
        },
    );
    let groups: HashMap<Vec<u32>, u64> = (0..64u32).map(|i| (vec![i, i % 4], 0)).collect();
    let keys: Vec<[u32; 2]> = (0..64u32).map(|i| [i, i % 4]).collect();
    time(
        "SipHash HashMap<Vec<u32>,_>.get(&[u32;2])",
        20_000_000,
        |i| {
            black_box(groups.get(&keys[i % 64][..]));
        },
    );
    let bt: BTreeMap<DateTime<Utc>, u64> =
        (0..10).map(|i| (t0 + Duration::seconds(i), 0)).collect();
    time(
        "BTreeMap<DateTime,_>.get_mut, 10 entries",
        20_000_000,
        |i| {
            black_box(bt.get(&(t0 + Duration::seconds((i % 10) as i64))));
        },
    );

    println!("\n-- whole ingest, varying one thing at a time (bounded memory) --");
    let a = engine_ns("4 aggregates, 2 dims, 64 groups", schema(2, true), 64, 4, 2);
    let b = engine_ns(
        "1 aggregate (Sum), 2 dims, 64 groups",
        schema(2, false),
        64,
        4,
        2,
    );
    let c = engine_ns(
        "1 aggregate (Sum), 1 dim, 64 groups",
        schema(1, false),
        64,
        1,
        1,
    );
    let d = engine_ns(
        "1 aggregate (Sum), 1 dim, 1 group",
        schema(1, false),
        1,
        1,
        1,
    );
    println!(
        "\n3 extra aggregates cost ~ {:.1} ns | 2nd dimension ~ {:.1} ns | 64 vs 1 groups ~ {:.1} ns",
        a - b,
        b - c,
        c - d
    );
}
