use std::sync::Arc;

use thiserror::Error;

use crate::measures::{MeasureId, MeasureType};

#[derive(Debug, Error)]
pub enum IngestError {
    #[error("expected {expected} measures, got {actual}")]
    MeasureCount { expected: usize, actual: usize },

    #[error("measure {id:?} ('{name}') expects {expected}, got {actual}")]
    MeasureType {
        id: MeasureId,
        name: Arc<str>,
        expected: MeasureType,
        actual: MeasureType,
    },

    #[error("expected {expected} dimensions, got {actual}")]
    DimensionCount { expected: usize, actual: usize },
}

#[derive(Debug, Error)]
pub enum SchemaError {
    #[error("schema must define at least one dimension")]
    NoDimensions,

    #[error("schema must define at least one measure")]
    NoMeasures,

    #[error("invalid measure id: {0:?}")]
    InvalidMeasureId(MeasureId),
}

/// Errors from writing or reading serialized state (see [`crate::codec`]).
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StateError {
    /// An aggregate in the schema does not implement state serialization.
    #[error("aggregate '{0}' does not support state serialization")]
    Unsupported(&'static str),
    /// The bytes are truncated or internally inconsistent.
    #[error("malformed state: {0}")]
    Malformed(&'static str),
    /// The checksum does not match the content.
    #[error("state checksum mismatch")]
    ChecksumMismatch,
    /// The state was written in a format this version cannot read.
    #[error("unsupported state format version {0}")]
    UnsupportedFormat(u16),
    /// The state was written under a different schema.
    #[error("state was written with a different schema")]
    SchemaMismatch,
    /// The engine holds samples that have not been rolled up or sealed.
    #[error("engine has pending deltas; call rollup() or seal() first")]
    PendingDeltas,
}
