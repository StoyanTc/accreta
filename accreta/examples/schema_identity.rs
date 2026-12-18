//! Schema identity: is it the same instance, is it equivalent, and what is its stable id?
//!
//! Run with:
//! ```text
//! cargo run --example schema_identity
//! ```

use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Sum};
use accreta::{Aggregator, Monoid};

/// Two schemas built by different parts of a program (or different processes) are different
/// allocations even when they define the same thing.
fn build_schema(measure: &str) -> Schema {
    let mut builder = Schema::builder();
    builder.dimension("host").dimension("region");
    builder
        .measure::<f64>(measure)
        .with::<Sum<f64>>()
        .with_any::<Count>();
    builder.build().unwrap()
}

/// A custom aggregate. `NAME` and `VERSION` identify its semantics across processes, because a
/// Rust type cannot. Bump `VERSION` whenever a change alters the results it produces.
#[derive(Debug, Clone, PartialEq)]
struct Hits<const VERSION_NUMBER: u32>(u64);

impl<const V: u32> Monoid for Hits<V> {
    fn identity() -> Self {
        Hits(0)
    }
    fn merge(&self, other: &Self) -> Self {
        Hits(self.0 + other.0)
    }
}

impl<const V: u32> Aggregator for Hits<V> {
    type Input = f64;
    const NAME: &'static str = "hits";
    const VERSION: u32 = V;
    // Settings that change results (a precision, a compression factor) go here as fixed-width,
    // deterministic bytes. This aggregate has none.
    fn canonical_config() -> Vec<u8> {
        Vec::new()
    }
    fn update(&self, _: f64) -> Self {
        Hits(self.0 + 1)
    }
}

fn hits_schema<const V: u32>() -> Schema {
    let mut builder = Schema::builder();
    builder.dimension("host");
    builder.measure::<f64>("v").with::<Hits<V>>();
    builder.build().unwrap()
}

fn main() {
    let a = build_schema("latency");
    let b = build_schema("latency");
    let other = build_schema("bytes");

    // 1. Same instance? A clone shares its allocation; an independently built twin does not.
    println!(
        "clone is the same instance:        {}",
        a.same_instance(&a.clone())
    );
    println!("twin is the same instance:         {}", a.same_instance(&b));

    // 2. Equivalent definition? This is what decides whether results can be merged.
    println!(
        "twin is compatible:                {}",
        a.is_compatible_with(&b)
    );
    println!(
        "renamed measure is compatible:     {}",
        a.is_compatible_with(&other)
    );

    // 3. A stable id, the same in every process that builds the same definition. It is derived
    //    from `a.descriptor()`: exchange both where correctness depends on the match.
    println!("\nid of a:     {}", a.id());
    println!("id of twin:  {}", b.id());
    println!("id of other: {}", other.id());
    println!("descriptors equal: {}", a.descriptor() == b.descriptor());

    // 4. A new aggregate version makes the schema a different one, even though the code
    //    compiles and the name is unchanged.
    let v1 = hits_schema::<1>();
    let v2 = hits_schema::<2>();
    println!(
        "\naggregate version 1 vs 2 compatible: {}",
        v1.is_compatible_with(&v2)
    );
    println!(
        "aggregate version 1 vs 2 same id:    {}",
        v1.id() == v2.id()
    );
}
