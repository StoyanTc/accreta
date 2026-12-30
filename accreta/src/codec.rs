//! Checkpoints: the binary form of buckets, aggregates and dictionaries.
//!
//! [`RollupEngine::checkpoint`](crate::RollupEngine::checkpoint) and
//! [`Engine::encode_state`](crate::Engine::encode_state) write it;
//! [`RollupEngine::restore`](crate::RollupEngine::restore) and
//! [`Engine::restore`](crate::Engine::restore) read it.
//!
//! Layout, all integers little-endian:
//!
//! ```text
//! magic "accreta.state" | format u16 | kind u8 | schema id [32]
//! per dimension: count u64, then (length u64, UTF-8 bytes) per value, in id order
//! 7 retention floors: flag u8, and if 1 the Unix seconds i64
//! 3 counters u64
//! per level, Second to Year: bucket count u64, then per bucket:
//!     start i64 | group count u64 | per group: value ids u32..., states (length u64, bytes)...
//! SHA-256 of everything above [32]
//! ```
//!
//! The schema must match by [`SchemaId`](crate::SchemaId). The checksum detects damage, not
//! tampering. Each aggregate owns the layout of its own state: see
//! [`Aggregator::encode_state`](crate::Aggregator::encode_state).

use std::any::Any;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::aggregate_set::Schema;
use crate::bucket::BucketLevel;
use crate::errors::StateError;
use crate::measures::{MeasureNumber, MeasureType, MeasureValue};
use crate::pipeline::{RollupSnapshot, RollupStats};

const MAGIC: &[u8] = b"accreta.state";
const CHECKSUM_LEN: usize = 32;

/// Version of the layout written by this crate.
pub const STATE_FORMAT_VERSION: u16 = 1;

type Floors = [Option<DateTime<Utc>>; BucketLevel::ALL.len()];

/// A point-in-time copy of a [`RollupEngine`](crate::RollupEngine), taken by
/// [`checkpoint`](crate::RollupEngine::checkpoint).
#[derive(Debug, Clone)]
pub struct RollupCheckpoint {
    pub(crate) view: RollupSnapshot,
    pub(crate) floors: Floors,
    pub(crate) stats: RollupStats,
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Rollup = 1,
    Engine = 2,
}

pub(crate) fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Writes an `i64`, `u64` or `f64` in 8 bytes.
pub(crate) fn put_number<T: MeasureNumber>(out: &mut Vec<u8>, value: T) -> Result<(), StateError> {
    let value: &dyn Any = &value;
    let bytes = if let Some(v) = value.downcast_ref::<i64>() {
        v.to_le_bytes()
    } else if let Some(v) = value.downcast_ref::<u64>() {
        v.to_le_bytes()
    } else if let Some(v) = value.downcast_ref::<f64>() {
        v.to_le_bytes()
    } else {
        return Err(StateError::Malformed("unsupported number type"));
    };
    out.extend_from_slice(&bytes);
    Ok(())
}

pub(crate) fn put_names<S: AsRef<str>>(
    out: &mut Vec<u8>,
    count: usize,
    names: impl IntoIterator<Item = S>,
) {
    put_u64(out, count as u64);
    for name in names {
        put_u64(out, name.as_ref().len() as u64);
        out.extend_from_slice(name.as_ref().as_bytes());
    }
}

pub(crate) fn put_floors(out: &mut Vec<u8>, floors: &Floors) {
    for floor in floors {
        out.push(u8::from(floor.is_some()));
        if let Some(at) = floor {
            // Compared only as `bucket_end <= floor` with whole-second ends, so dropping
            // the fraction (of a sub-second retention age) changes nothing.
            out.extend_from_slice(&at.timestamp().to_le_bytes());
        }
    }
}

pub(crate) fn header(kind: Kind, schema: &Schema) -> Vec<u8> {
    let mut out = Vec::with_capacity(4096);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&STATE_FORMAT_VERSION.to_le_bytes());
    out.push(kind as u8);
    out.extend_from_slice(schema.id().as_bytes());
    out
}

pub(crate) fn seal_checksum(mut out: Vec<u8>) -> Vec<u8> {
    let digest = Sha256::digest(&out);
    out.extend_from_slice(&digest);
    out
}

/// Checks magic, version, checksum, kind and schema, and returns a reader over the payload.
pub(crate) fn open<'a>(
    kind: Kind,
    schema: &Schema,
    bytes: &'a [u8],
) -> Result<Reader<'a>, StateError> {
    let mut input = Reader::new(bytes);
    if input.take(MAGIC.len())? != MAGIC {
        return Err(StateError::Malformed("not accreta state"));
    }
    let version = u16::from_le_bytes(input.array()?);
    if version != STATE_FORMAT_VERSION {
        return Err(StateError::UnsupportedFormat(version));
    }
    let body_len = input
        .rest
        .len()
        .checked_sub(CHECKSUM_LEN)
        .ok_or(StateError::Malformed("truncated"))?;
    let (body, checksum) = input.rest.split_at(body_len);
    if Sha256::digest(&bytes[..bytes.len() - CHECKSUM_LEN])[..] != *checksum {
        return Err(StateError::ChecksumMismatch);
    }
    input.rest = body;
    if input.u8()? != kind as u8 {
        return Err(StateError::Malformed("wrong kind of state"));
    }
    if input.take(32)? != schema.id().as_bytes() {
        return Err(StateError::SchemaMismatch);
    }
    Ok(input)
}

/// Bounds-checked reader: damaged input gives an error, never a panic or a huge allocation.
pub(crate) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(rest: &'a [u8]) -> Self {
        Self { rest }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], StateError> {
        let (head, rest) = self
            .rest
            .split_at_checked(len)
            .ok_or(StateError::Malformed("truncated"))?;
        self.rest = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], StateError> {
        Ok(self.take(N)?.try_into().expect("length checked by take"))
    }

    pub(crate) fn u8(&mut self) -> Result<u8, StateError> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn u32(&mut self) -> Result<u32, StateError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, StateError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub(crate) fn f64(&mut self) -> Result<f64, StateError> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    pub(crate) fn number<T: MeasureNumber>(&mut self) -> Result<T, StateError> {
        let bytes = self.array()?;
        let value = match T::TYPE {
            MeasureType::I64 => MeasureValue::I64(i64::from_le_bytes(bytes)),
            MeasureType::U64 => MeasureValue::U64(u64::from_le_bytes(bytes)),
            MeasureType::F64 => MeasureValue::F64(f64::from_le_bytes(bytes)),
        };
        T::from_value(value).ok_or(StateError::Malformed("unsupported number type"))
    }

    /// Reads an element count and checks the remaining input can hold that many.
    pub(crate) fn count(&mut self, min_element_len: usize) -> Result<usize, StateError> {
        let count = self.u64()?;
        let max = (self.rest.len() / min_element_len.max(1)) as u64;
        if count > max {
            return Err(StateError::Malformed("count exceeds input"));
        }
        Ok(count as usize)
    }

    pub(crate) fn bytes(&mut self) -> Result<&'a [u8], StateError> {
        let len = self.count(1)?;
        self.take(len)
    }

    pub(crate) fn names(&mut self) -> Result<Vec<&'a str>, StateError> {
        (0..self.count(8)?)
            .map(|_| {
                std::str::from_utf8(self.bytes()?)
                    .map_err(|_| StateError::Malformed("dimension value is not UTF-8"))
            })
            .collect()
    }

    pub(crate) fn timestamp(&mut self) -> Result<DateTime<Utc>, StateError> {
        let seconds = i64::from_le_bytes(self.array()?);
        DateTime::from_timestamp(seconds, 0).ok_or(StateError::Malformed("bad timestamp"))
    }

    pub(crate) fn floors(&mut self) -> Result<Floors, StateError> {
        let mut floors = Floors::default();
        for floor in &mut floors {
            *floor = match self.u8()? {
                0 => None,
                1 => Some(self.timestamp()?),
                _ => return Err(StateError::Malformed("bad option tag")),
            };
        }
        Ok(floors)
    }

    pub(crate) fn finish(&self) -> Result<(), StateError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(StateError::Malformed("trailing bytes"))
        }
    }
}
