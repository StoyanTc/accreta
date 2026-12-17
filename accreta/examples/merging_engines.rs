//! Merging the output of several engines into one rollup.
//!
//! Every engine numbers its dimension values in the order it meets them, so id 0 means a
//! different host in each. `RollupEngine::merging` keeps a dictionary of its own and translates
//! every batch into it, so the same host from different engines lands in one group.
//!
//! Run with:
//! ```text
//! cargo run --example merging_engines
//! ```

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Sum};
use accreta::bucket::BucketLevel;
use accreta::dimensions::{DimensionId, DimensionMask};
use accreta::engine::Engine;
use accreta::measures::MeasureId;
use accreta::pipeline::RollupEngine;
use chrono::{Duration, TimeZone, Utc};

fn schema() -> Schema {
    let mut builder = Schema::builder();
    builder.dimension("host");
    builder
        .measure::<f64>("requests")
        .with::<Sum<f64>>()
        .with_any::<Count>();
    builder.build().unwrap()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let start = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();

    // Two workers, each with its own engine and its own independently built schema. They see
    // the hosts in a different order, so each numbers them differently.
    let mut worker_a = Engine::new(schema());
    let mut worker_b = Engine::new(schema());
    for (second, host, value) in [(0, "alpha", 5.0), (1, "beta", 2.0), (2, "alpha", 1.0)] {
        worker_a.ingest(start + Duration::seconds(second), [value], [host])?;
    }
    for (second, host, value) in [(0, "gamma", 7.0), (1, "beta", 4.0), (2, "alpha", 3.0)] {
        worker_b.ingest(start + Duration::seconds(second), [value], [host])?;
    }

    // One rollup that accepts batches from any number of engines. Batches of one engine must
    // arrive in the order it sealed them; engines can be interleaved freely.
    let mut rollup = RollupEngine::merging(schema());
    rollup.apply(worker_a.seal())?;
    rollup.apply(worker_b.seal())?;
    println!("engines merged: {}", rollup.source_count());

    // Read the result by value. Ids in a merging rollup belong to the rollup's own dictionary,
    // not to either engine: "gamma" was id 0 in worker_b and is id 2 here.
    let snapshot = rollup.snapshot();
    let totals = snapshot.query_range_by_value(
        BucketLevel::Year,
        start,
        start + Duration::days(1),
        MeasureId(0),
        DimensionMask::new().with(DimensionId(0)),
    )?;
    let mut hosts: Vec<_> = totals.into_iter().collect();
    hosts.sort_by(|x, y| x.0.cmp(&y.0));
    for (key, set) in &hosts {
        println!(
            "{:<6} sum = {:>4}  samples = {}",
            key[0],
            set.get::<Sum<f64>>().unwrap().value(),
            set.get::<Count>().unwrap().value()
        );
    }
    for id in 0..3 {
        println!(
            "rollup id {id} = {}",
            snapshot
                .resolve_dimension_value(DimensionId(0), id)
                .unwrap()
        );
    }

    // A rollup built with `RollupEngine::new` folds exactly one engine and does no translation.
    // Handing it a second engine's batch is refused instead of silently mixing the ids.
    let shared = schema();
    let mut first = Engine::new(shared.clone());
    let mut second = Engine::new(shared.clone());
    first.ingest(start, [1.0], ["alpha"])?;
    second.ingest(start, [1.0], ["beta"])?;
    let mut single = RollupEngine::new(shared);
    single.apply(first.seal())?;
    match single.apply(second.seal()) {
        Err(error) => println!("\nsingle-engine rollup, second engine: {error}"),
        Ok(_) => unreachable!("a second engine must be refused"),
    }
    Ok(())
}
