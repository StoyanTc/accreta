//! `SchemaId`: stable, definition-derived fingerprints.

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Sum, TDigest};
use accreta::schema_id::SchemaId;
use accreta::{Aggregator, Monoid};

fn schema(dims: &[&str], measure: &str) -> Schema {
    let mut b = Schema::builder();
    for dim in dims {
        b.dimension(*dim);
    }
    b.measure::<f64>(measure)
        .with::<Sum<f64>>()
        .with_any::<Count>()
        .with::<TDigest>();
    b.build().unwrap()
}

/// Pinned values, computed independently from the layout documented in `schema_id`. If this
/// fails, the descriptor format changed: bump `DESCRIPTOR_FORMAT_VERSION` and update the pins.
#[test]
fn descriptor_and_id_are_pinned() {
    let schema = schema(&["host", "region"], "latency");
    let hex: String = schema
        .descriptor()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        hex,
        "616363726574612e736368656d61010002000000000000000400000000000000686f73740600000000000000726567696f6e010000000000000007000000000000006c6174656e6379030300000000000000030000000000000073756d0100000000000000000000000500000000000000636f756e740100000000000000000000000700000000000000746469676573740100000008000000000000006400000000000000"
    );
    assert_eq!(
        schema.id().to_string(),
        "4a9ba4605f946eb15d3e3dbdf35ab8e8d5109e5806d63b8e2722f425cfc72d13"
    );
}

#[test]
fn independently_built_equivalent_schemas_share_an_id() {
    let a = schema(&["host", "region"], "latency");
    let b = schema(&["host", "region"], "latency");
    assert!(!a.same_instance(&b));
    assert_eq!(a.id(), b.id());
    assert_eq!(a.descriptor(), b.descriptor());
    assert_eq!(a.clone().id(), a.id());
}

#[test]
fn id_matches_the_fingerprint_of_the_descriptor() {
    let a = schema(&["host"], "latency");
    assert_eq!(SchemaId::of_descriptor(a.descriptor()), a.id());
    assert_eq!(SchemaId::from_bytes(*a.id().as_bytes()), a.id());
    assert_eq!(a.id().to_string().len(), 64);
}

#[test]
fn any_definition_change_changes_the_id() {
    let base = schema(&["host", "region"], "latency").id();
    assert_ne!(
        base,
        schema(&["region", "host"], "latency").id(),
        "dimension order"
    );
    assert_ne!(base, schema(&["host"], "latency").id(), "dimension count");
    assert_ne!(
        base,
        schema(&["host", "region"], "bytes").id(),
        "measure name"
    );

    let mut other_type = Schema::builder();
    other_type.dimension("host").dimension("region");
    other_type
        .measure::<i64>("latency")
        .with::<Sum<i64>>()
        .with_any::<Count>();
    assert_ne!(
        base,
        other_type.build().unwrap().id(),
        "measure type and aggregates"
    );

    let mut other_aggs = Schema::builder();
    other_aggs.dimension("host").dimension("region");
    other_aggs
        .measure::<f64>("latency")
        .with::<Sum<f64>>()
        .with_any::<Count>()
        .with::<Max<f64>>();
    assert_ne!(base, other_aggs.build().unwrap().id(), "aggregate set");
}

macro_rules! scaled {
    ($name:ident, $ver:expr, $cfg:expr) => {
        #[derive(Debug, Clone, PartialEq)]
        struct $name(u64);
        impl Monoid for $name {
            fn identity() -> Self {
                $name(0)
            }
            fn merge(&self, o: &Self) -> Self {
                $name(self.0 + o.0)
            }
        }
        impl Aggregator for $name {
            type Input = ();
            const NAME: &'static str = "scaled";
            const VERSION: u32 = $ver;
            fn canonical_config() -> Vec<u8> {
                $cfg.to_vec()
            }
            fn update(&self, _: ()) -> Self {
                $name(self.0 + 1)
            }
        }
    };
}
scaled!(V1, 1, [1u8]);
scaled!(V1Other, 1, [2u8]);
scaled!(V2, 2, [1u8]);

fn custom<A: Aggregator<Input = ()> + Clone + 'static>() -> Schema {
    let mut b = Schema::builder();
    b.dimension("host").measure::<f64>("v").with_any::<A>();
    b.build().unwrap()
}

#[test]
fn aggregator_version_and_config_are_part_of_identity_and_compatibility() {
    let v1 = custom::<V1>();
    assert_eq!(v1.id(), custom::<V1>().id());
    assert!(v1.is_compatible_with(&custom::<V1>()));

    assert_ne!(v1.id(), custom::<V2>().id());
    assert!(!v1.is_compatible_with(&custom::<V2>()));

    assert_ne!(v1.id(), custom::<V1Other>().id());
    assert!(!v1.is_compatible_with(&custom::<V1Other>()));
}

#[test]
fn equal_ids_for_every_compatible_pair_built_independently() {
    let a = schema(&["host", "region"], "latency");
    let b = schema(&["host", "region"], "latency");
    assert!(a.is_compatible_with(&b));
    assert_eq!(a.id(), b.id());
}
