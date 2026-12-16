//! Dimension ids are local to the engine that issued them: a `RollupEngine` folds batches from
//! exactly one engine.

use accreta::aggregate_set::Schema;
use accreta::aggregates::Count;
use accreta::dimensions::DimensionId;
use accreta::engine::Engine;
use accreta::pipeline::{ApplyError, RollupEngine};
use chrono::{DateTime, TimeZone, Utc};

fn schema() -> Schema {
    let mut b = Schema::builder();
    b.dimension("host").measure::<f64>("v").with_any::<Count>();
    b.build().unwrap()
}

fn t() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

#[test]
fn batches_from_a_second_engine_are_rejected() {
    let schema = schema();
    let mut a = Engine::new(schema.clone());
    let mut b = Engine::new(schema.clone());

    a.ingest(t(), [1.0], ["bulgaria"]).unwrap();
    let a0 = a.seal();
    b.ingest(t(), [1.0], ["germany"]).unwrap();
    let _b0 = b.seal();
    b.ingest(t(), [1.0], ["france"]).unwrap();
    let b1 = b.seal();
    assert_ne!(a0.source(), b1.source());

    let mut rollup = RollupEngine::new(schema);
    assert_eq!(rollup.source(), None);
    rollup.apply(a0.clone()).unwrap();
    assert_eq!(rollup.source(), Some(a0.source()));

    // Before this check, the batch below was accepted and its ids were read against engine A's
    // dictionary.
    assert_eq!(
        rollup.apply(b1.clone()),
        Err(ApplyError::SourceMismatch {
            expected: a0.source(),
            got: b1.source(),
        })
    );
    // Nothing changed: A's dictionary is intact.
    let snap = rollup.snapshot();
    assert_eq!(
        snap.resolve_dimension_value(DimensionId(0), 0),
        Some("bulgaria")
    );
    assert_eq!(snap.resolve_dimension_value(DimensionId(0), 1), None);
}

#[test]
fn a_rejected_first_batch_does_not_bind_the_rollup() {
    let schema = schema();
    let mut a = Engine::new(schema.clone());
    let mut b = Engine::new(schema.clone());
    a.ingest(t(), [1.0], ["x"]).unwrap();
    let a0 = a.seal();
    b.ingest(t(), [1.0], ["y"]).unwrap();
    let b0 = b.seal();

    let mut rollup = RollupEngine::new(schema);
    // Out-of-order is reported without binding to the source.
    let mut late = b.clone();
    late.ingest(t(), [1.0], ["z"]).unwrap();
    assert!(matches!(
        rollup.apply(late.seal()),
        Err(ApplyError::OutOfOrder { .. })
    ));
    assert_eq!(rollup.source(), None);

    rollup.apply(a0).unwrap();
    assert!(matches!(
        rollup.apply(b0),
        Err(ApplyError::SourceMismatch { .. })
    ));
}

#[test]
fn a_cloned_engine_is_a_new_source() {
    let mut a = Engine::new(schema());
    let mut copy = a.clone();
    a.ingest(t(), [1.0], ["x"]).unwrap();
    copy.ingest(t(), [1.0], ["y"]).unwrap();
    assert_ne!(a.seal().source(), copy.seal().source());
}

#[test]
fn consecutive_batches_from_one_engine_keep_applying() {
    let mut a = Engine::new(schema());
    let mut rollup = RollupEngine::new(a.schema().clone());
    for host in ["x", "y", "z"] {
        a.ingest(t(), [1.0], [host]).unwrap();
        rollup.apply(a.seal()).unwrap();
    }
    assert_eq!(rollup.stats().batches, 3);
}
