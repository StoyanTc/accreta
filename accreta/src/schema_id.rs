//! A stable fingerprint for a [`Schema`](crate::aggregate_set::Schema).
//!
//! Pointer identity ([`Schema::same_instance`](crate::aggregate_set::Schema::same_instance))
//! only means something inside one process. A [`SchemaId`] names a schema *by definition*, so
//! two processes (or two runs) that build the same schema get the same id, which is what
//! serialization and cross-process merging need.
//!
//! The id is the SHA-256 of a canonical byte encoding of the schema, its *descriptor*
//! ([`Schema::descriptor`](crate::aggregate_set::Schema::descriptor)). It does not use Rust's
//! `Hash`, `TypeId` or `type_name`, none of which are stable across builds.
//!
//! # Descriptor format (version 1)
//!
//! All integers are little-endian. A *string* or *bytes* field is a `u64` length followed by
//! that many bytes (strings are UTF-8).
//!
//! ```text
//! magic        "accreta.schema"            14 bytes
//! format       1                           u16
//! dimensions   count (u64), then per dimension in id order:
//!                name                      string
//! measures     count (u64), then per measure in id order:
//!                name                      string
//!                value type                u8   (1 = i64, 2 = u64, 3 = f64)
//!                aggregates: count (u64), then per aggregate in registration order:
//!                  Aggregator::NAME            string
//!                  Aggregator::VERSION         u32
//!                  Aggregator::canonical_config bytes
//! ```
//!
//! A change to this layout bumps the format number, so ids from different format versions
//! never collide and are not comparable.
//!
//! # What the id does and does not tell you
//!
//! - Equal descriptors mean equal definitions. Equal ids mean equal descriptors only up to
//!   SHA-256 collisions, so where correctness depends on it, exchange the descriptor and
//!   compare it too.
//! - `NAME` identifies an aggregate's semantics across processes, since a Rust type cannot.
//!   Give every distinct aggregate (including each instantiation of a generic one) its own
//!   `NAME`, and bump `VERSION` when its results change.
//! - Time-period and calendar settings belong to the engine and retention configuration, not
//!   to the schema, and are not part of the id.

use std::fmt;

use sha2::{Digest, Sha256};

use crate::aggregate_set::DimensionDefinition;
use crate::measures::{MeasureDefinition, MeasureType};

const MAGIC: &[u8] = b"accreta.schema";

/// Version of the descriptor layout documented in the [module docs](self).
pub const DESCRIPTOR_FORMAT_VERSION: u16 = 1;

/// A 256-bit fingerprint of a schema definition.
///
/// See the [module documentation](self) for how it is derived and what it guarantees.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SchemaId([u8; 32]);

impl SchemaId {
    /// The fingerprint of a descriptor, as produced by
    /// [`Schema::descriptor`](crate::aggregate_set::Schema::descriptor). Use it to identify a
    /// descriptor received from elsewhere.
    pub fn of_descriptor(descriptor: &[u8]) -> Self {
        SchemaId(Sha256::digest(descriptor).into())
    }

    /// Rebuild an id from its raw bytes, e.g. after reading it from storage.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        SchemaId(bytes)
    }

    /// The raw 32 bytes of the fingerprint.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for SchemaId {
    /// Lower-case hexadecimal, 64 characters.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for SchemaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SchemaId({self})")
    }
}

fn put_u64(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u64).to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u64(out, bytes.len());
    out.extend_from_slice(bytes);
}

fn type_tag(value_type: MeasureType) -> u8 {
    match value_type {
        MeasureType::I64 => 1,
        MeasureType::U64 => 2,
        MeasureType::F64 => 3,
    }
}

/// Encode a schema definition as its canonical descriptor.
pub(crate) fn encode_descriptor(
    dimensions: &[DimensionDefinition],
    measures: &[MeasureDefinition],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&DESCRIPTOR_FORMAT_VERSION.to_le_bytes());

    put_u64(&mut out, dimensions.len());
    for dimension in dimensions {
        put_bytes(&mut out, dimension.name.as_bytes());
    }

    put_u64(&mut out, measures.len());
    for measure in measures {
        put_bytes(&mut out, measure.name.as_bytes());
        out.push(type_tag(measure.data_type));
        put_u64(&mut out, measure.factories.len());
        for factory in &measure.factories {
            put_bytes(&mut out, factory.name().as_bytes());
            out.extend_from_slice(&factory.version().to_le_bytes());
            put_bytes(&mut out, factory.config());
        }
    }
    out
}
