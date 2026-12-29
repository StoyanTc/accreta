//! The [`Aggregator`] trait: turning raw samples into monoid states.

use crate::{errors::StateError, measures::FromValue, monoid::Monoid};

/// A [`Monoid`] state that additionally knows how to incorporate one raw
/// measure value.
///
/// `Aggregator` is generic over the numeric type of the measure it consumes.
/// This keeps integer measures as integers and floating-point measures as
/// floating-point values.
pub trait Aggregator: Monoid
where
    Self::Input: FromValue,
{
    type Input;

    /// The name this aggregate is registered and looked up under.
    const NAME: &'static str;

    /// The version of this aggregate's semantics.
    ///
    /// Two schemas are only [compatible](crate::aggregate_set::Schema::is_compatible_with) if
    /// every aggregate agrees on both [`NAME`](Self::NAME) and `VERSION`. Bump it whenever a
    /// change to the aggregate alters the results it produces from the same input, or makes its
    /// states unmergeable with states produced by the previous version. Defaults to `1`.
    const VERSION: u32 = 1;

    /// Canonical bytes for every setting that changes this aggregate's results or the
    /// mergeability of its states, such as a precision or a compression factor.
    ///
    /// The bytes feed [`Schema::is_compatible_with`](crate::aggregate_set::Schema::is_compatible_with)
    /// and the [`SchemaId`](crate::schema_id::SchemaId) fingerprint, so they must be
    /// deterministic: encode integers with a fixed width and byte order, and never include
    /// addresses, hash-map iteration order or anything else that varies between runs. Defaults
    /// to no configuration.
    fn canonical_config() -> Vec<u8> {
        Vec::new()
    }

    /// Appends this state to `out`, for [checkpoints](crate::codec).
    ///
    /// The bytes must be read back by [`decode_state`](Self::decode_state). Bump
    /// [`VERSION`](Self::VERSION) if the layout changes. The default reports
    /// [`StateError::Unsupported`].
    fn encode_state(&self, _out: &mut Vec<u8>) -> Result<(), StateError> {
        Err(StateError::Unsupported(Self::NAME))
    }

    /// Rebuilds a state from exactly the bytes written by [`encode_state`](Self::encode_state).
    ///
    /// Return [`StateError::Malformed`] for bad input rather than panicking.
    fn decode_state(_bytes: &[u8]) -> Result<Self, StateError>
    where
        Self: Sized,
    {
        Err(StateError::Unsupported(Self::NAME))
    }

    /// Fold one raw measure value into this state.
    fn update(&self, value: Self::Input) -> Self
    where
        Self: Sized;

    /// Fold one raw measure value into this state in place.
    fn update_in_place(&mut self, value: Self::Input) {
        *self = self.update(value);
    }
}
