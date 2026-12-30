use accreta::aggregates::{Count, Max, Min, Sum, TDigest};
use accreta::measures::MeasureId;
use accreta::{
    BucketLevel, DimensionId, DimensionMask, Engine, Retention, RollupEngine, Schema, StateError,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use std::collections::BTreeMap;

fn schema() -> Schema {
    let mut builder = Schema::builder();
    builder.dimension("host").dimension("region");
    builder
        .measure::<f64>("latency")
        .with::<Sum<f64>>()
        .with::<Min<f64>>()
        .with::<Max<f64>>()
        .with::<TDigest>()
        .with_any::<Count>();
    builder.measure::<i64>("delta").with::<Sum<i64>>();
    builder.build().unwrap()
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 15, 10, 0, 0).unwrap()
}

fn fill(engine: &mut Engine, range: std::ops::Range<i64>) {
    for i in range {
        engine
            .ingest(
                t0() + Duration::seconds(i),
                [
                    accreta::measures::MeasureValue::F64((i % 97) as f64),
                    accreta::measures::MeasureValue::I64(-i),
                ],
                [format!("web-{}", i % 5), "eu".to_string()],
            )
            .unwrap();
    }
}

fn totals(rollup: &RollupEngine) -> (u64, f64, i64) {
    let end = t0() + Duration::days(400);
    let start = BucketLevel::Year.truncate(t0());
    let latency = rollup
        .query_range(BucketLevel::Year, start, end, MeasureId(0))
        .unwrap();
    let delta = rollup
        .query_range(BucketLevel::Year, start, end, MeasureId(1))
        .unwrap();
    (
        latency.get::<Count>().unwrap().value(),
        latency.get::<Sum<f64>>().unwrap().value(),
        delta.get::<Sum<i64>>().unwrap().value(),
    )
}

fn medians(rollup: &RollupEngine) -> BTreeMap<Vec<String>, u64> {
    let start = BucketLevel::Year.truncate(t0());
    let every_dimension = DimensionMask::new()
        .with(DimensionId(0))
        .with(DimensionId(1));
    rollup
        .query_range_by_value(
            BucketLevel::Year,
            start,
            t0() + Duration::days(400),
            MeasureId(0),
            every_dimension,
        )
        .unwrap()
        .into_iter()
        .map(|(key, set)| (key, set.get::<TDigest>().unwrap().quantile(0.5).to_bits()))
        .collect()
}

#[test]
fn rollup_survives_a_restart_and_keeps_accepting_batches() {
    let mut engine = Engine::new(schema());
    let mut rollup = RollupEngine::new(engine.schema().clone());
    fill(&mut engine, 0..5_000);
    rollup.apply(engine.seal()).unwrap();

    let bytes = rollup.checkpoint().encode().unwrap();
    let mut restored = RollupEngine::restore(schema(), Retention::new(), &bytes).unwrap();
    // Exact per group. A quantile merged *across* groups depends on hash map iteration order,
    // because TDigest merging is approximate.
    assert_eq!(medians(&restored), medians(&rollup));
    assert_eq!(totals(&restored), totals(&rollup));
    assert_eq!(restored.stats(), rollup.stats());
    for level in BucketLevel::ALL {
        assert_eq!(restored.bucket_count(level), rollup.bucket_count(level));
    }
    // Deterministic: the same state gives the same bytes.
    assert_eq!(restored.checkpoint().encode().unwrap(), bytes);

    // A fresh engine after the restart, seeing the hosts in another order.
    let mut fresh = Engine::new(restored.schema().clone());
    fill(&mut fresh, 5_003..6_000);
    restored.apply(fresh.seal()).unwrap();
    fill(&mut engine, 5_003..6_000);
    rollup.apply(engine.seal()).unwrap();

    assert_eq!(totals(&restored), totals(&rollup));
}

#[test]
fn engine_roundtrip_does_not_replay_restored_data_in_the_next_delta() {
    let mut engine = Engine::new(schema());
    fill(&mut engine, 0..100);
    assert_eq!(engine.encode_state(), Err(StateError::PendingDeltas));
    engine.rollup();

    let bytes = engine.encode_state().unwrap();
    let mut restored = Engine::restore(schema(), Retention::new(), &bytes).unwrap();
    assert_eq!(restored.encode_state().unwrap(), bytes);

    // Same second as existing data: only the new sample may travel.
    fill(&mut restored, 5..6);
    fill(&mut engine, 5..6);
    restored.rollup();
    engine.rollup();
    assert_eq!(
        restored.encode_state().unwrap(),
        engine.encode_state().unwrap()
    );
}

#[test]
fn retention_floor_survives() {
    let retention = Retention::new().keep(BucketLevel::Second, Duration::seconds(10));
    let mut engine = Engine::with_retention(schema(), retention);
    fill(&mut engine, 0..100);
    engine.rollup();
    engine.prune();
    let bytes = engine.encode_state().unwrap();
    let mut restored = Engine::restore(schema(), retention, &bytes).unwrap();
    fill(&mut restored, 0..1);
    assert_eq!(restored.stats().late_folded, 1);
}

#[test]
fn damaged_or_foreign_input_is_rejected() {
    let mut engine = Engine::new(schema());
    fill(&mut engine, 0..10);
    engine.rollup();
    let bytes = engine.encode_state().unwrap();
    let restore = |b: &[u8]| Engine::restore(schema(), Retention::new(), b).map(|_| ());

    for len in 0..bytes.len() {
        assert!(restore(&bytes[..len]).is_err());
    }
    for index in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[index] ^= 0x40;
        assert!(restore(&damaged).is_err(), "byte {index}");
    }
    assert!(RollupEngine::restore(schema(), Retention::new(), &bytes).is_err());

    let mut other = Schema::builder();
    other
        .dimension("host")
        .measure::<f64>("x")
        .with::<Sum<f64>>();
    let result = Engine::restore(other.build().unwrap(), Retention::new(), &bytes);
    assert_eq!(result.map(|_| ()), Err(StateError::SchemaMismatch));
}
