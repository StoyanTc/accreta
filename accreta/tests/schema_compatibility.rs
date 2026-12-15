//! Schema identity (same instance) versus semantic compatibility.

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Sum};
use accreta::{Aggregator, Monoid};

fn schema(dim: &str, measure: &str) -> Schema {
    let mut b = Schema::builder();
    b.dimension(dim)
        .measure::<f64>(measure)
        .with::<Sum<f64>>()
        .with_any::<Count>();
    b.build().unwrap()
}

#[test]
fn clone_is_same_instance_and_compatible() {
    let a = schema("host", "latency");
    let b = a.clone();
    assert!(a.same_instance(&b));
    assert!(a.same_as(&b));
    assert!(a.is_compatible_with(&b));
}

#[test]
fn independently_built_equivalent_schemas_are_compatible_but_not_the_same_instance() {
    let a = schema("host", "latency");
    let b = schema("host", "latency");
    assert!(!a.same_instance(&b));
    assert!(
        !a.same_as(&b),
        "same_as keeps its instance-identity meaning"
    );
    assert!(a.is_compatible_with(&b));
    assert!(b.is_compatible_with(&a));
}

#[test]
fn different_names_are_incompatible() {
    let a = schema("host", "latency");
    assert!(!a.is_compatible_with(&schema("region", "latency")));
    assert!(!a.is_compatible_with(&schema("host", "bytes")));
}

#[test]
fn different_dimension_order_or_count_is_incompatible() {
    let mut x = Schema::builder();
    x.dimension("a")
        .dimension("b")
        .measure::<f64>("v")
        .with::<Sum<f64>>();
    let x = x.build().unwrap();
    let mut y = Schema::builder();
    y.dimension("b")
        .dimension("a")
        .measure::<f64>("v")
        .with::<Sum<f64>>();
    let y = y.build().unwrap();
    let mut z = Schema::builder();
    z.dimension("a").measure::<f64>("v").with::<Sum<f64>>();
    let z = z.build().unwrap();
    assert!(!x.is_compatible_with(&y));
    assert!(!x.is_compatible_with(&z));
}

#[test]
fn different_measure_type_or_aggregates_are_incompatible() {
    let a = schema("host", "latency");

    let mut b = Schema::builder();
    b.dimension("host")
        .measure::<i64>("latency")
        .with::<Sum<i64>>()
        .with_any::<Count>();
    assert!(!a.is_compatible_with(&b.build().unwrap()));

    let mut c = Schema::builder();
    c.dimension("host")
        .measure::<f64>("latency")
        .with::<Sum<f64>>()
        .with::<Max<f64>>();
    assert!(!a.is_compatible_with(&c.build().unwrap()));

    // Same aggregates in a different order are not interchangeable positionally.
    let mut d = Schema::builder();
    d.dimension("host")
        .measure::<f64>("latency")
        .with_any::<Count>()
        .with::<Sum<f64>>();
    assert!(!a.is_compatible_with(&d.build().unwrap()));
}

/// Two custom aggregators sharing a name but differing in version.
#[derive(Debug, Clone, PartialEq)]
struct CountV1(u64);
#[derive(Debug, Clone, PartialEq)]
struct CountV2(u64);

macro_rules! counter {
    ($t:ident, $ver:expr) => {
        impl Monoid for $t {
            fn identity() -> Self {
                $t(0)
            }
            fn merge(&self, o: &Self) -> Self {
                $t(self.0 + o.0)
            }
        }
        impl Aggregator for $t {
            type Input = ();
            const NAME: &'static str = "custom_count";
            const VERSION: u32 = $ver;
            fn update(&self, _: ()) -> Self {
                $t(self.0 + 1)
            }
        }
    };
}
counter!(CountV1, 1);
counter!(CountV2, 2);

fn custom<A: Aggregator<Input = ()> + Clone + 'static>() -> Schema {
    let mut b = Schema::builder();
    b.dimension("host").measure::<f64>("v").with_any::<A>();
    b.build().unwrap()
}

#[test]
fn custom_aggregator_version_must_match() {
    assert!(custom::<CountV1>().is_compatible_with(&custom::<CountV1>()));
    assert!(!custom::<CountV1>().is_compatible_with(&custom::<CountV2>()));
}
