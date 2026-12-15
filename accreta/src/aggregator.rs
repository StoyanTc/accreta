//! The [`Aggregator`] trait: turning raw samples into monoid states.

use crate::{measures::FromValue, monoid::Monoid};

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

    /// Fold one raw measure value into this state.
    fn update(&self, value: Self::Input) -> Self
    where
        Self: Sized;

    /// Fold one raw measure value into this state in place.
    fn update_in_place(&mut self, value: Self::Input) {
        *self = self.update(value);
    }
}
