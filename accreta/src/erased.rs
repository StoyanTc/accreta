//! Type erasure that lets heterogeneous [`Monoid`]/[`Aggregator`] implementations live side by
//! side in one [`crate::aggregate_set::AggregateSet`].
//!
//! [`Monoid::identity`] returns `Self`, which makes `Monoid` (and `Aggregator`) object-safe only
//! up to a point: we can't call `identity()` on a `dyn Monoid`. To support a *registry* of
//! aggregates that's decided at runtime (so the engine architecture never has to change when a
//! new aggregate type is added), this module defines an object-safe [`ErasedState`] trait with a
//! blanket implementation for every concrete `T: Aggregator`, plus a companion
//! [`AggregateFactory`] that knows how to produce fresh identity states.

use std::any::{Any, TypeId};
use std::fmt::Debug;

use crate::aggregator::Aggregator;
use crate::errors::StateError;
use crate::measures::{FromValue, MeasureValue};
use crate::monoid::Monoid;

/// Object-safe, type-erased view of an [`Aggregator`] state.
///
/// You will not normally implement this yourself — it has a blanket implementation for every
/// `T: Aggregator`. It exists so an [`crate::aggregate_set::AggregateSet`] can hold a
/// `Box<dyn ErasedState>` per named aggregate without the engine knowing (or needing to know)
/// the concrete type.
///
/// The mutating methods here (`update_erased_in_place`, `merge_erased_in_place`) update the
/// state behind `&mut self` rather than returning a freshly boxed replacement. That distinction
/// matters on the hot path: [`AggregateSet::update`](crate::aggregate_set::AggregateSet::update)
/// is called once per aggregate per incoming sample, so an allocating `update` would mean one
/// heap allocation per aggregate per sample. Mutating in place turns that into zero allocations
/// per sample after the state's `Box` first exists.
pub trait ErasedState: Debug + Send + Sync {
    /// Fold a raw sample into this state in place.
    fn update_erased_in_place(&mut self, value: MeasureValue);

    /// Merge another erased state of the same underlying type into this one, in place.
    ///
    /// # Panics
    ///
    /// Panics if `other` does not wrap the same concrete type as `self`. Because states are
    /// always produced from a single [`AggregateFactory`] per slot, and every bucket for a given
    /// engine is built from the same set of factories, this should never happen in practice; see
    /// [`crate::aggregate_set::AggregateSet::merge`] for the invariant that guarantees it.
    fn merge_erased_in_place(&mut self, other: &dyn ErasedState);

    /// Appends the serialized state to `out`; see [`Aggregator::encode_state`].
    fn encode_erased(&self, out: &mut Vec<u8>) -> Result<(), StateError>;

    /// Access the concrete type for downcasting, e.g. via
    /// [`AggregateSet::get`](crate::aggregate_set::AggregateSet::get).
    fn as_any(&self) -> &dyn Any;

    /// Clone this state into a new box.
    fn clone_erased(&self) -> Box<dyn ErasedState>;
}

impl<T> ErasedState for T
where
    T: Aggregator + Clone + 'static,
{
    fn update_erased_in_place(&mut self, value: MeasureValue) {
        let value = T::Input::from_value(value).unwrap_or_else(|| {
            panic!("aggregate '{}' received incompatible measure type", T::NAME)
        });

        Aggregator::update_in_place(self, value);
    }

    fn merge_erased_in_place(&mut self, other: &dyn ErasedState) {
        let other = other
            .as_any()
            .downcast_ref::<T>()
            .expect("merge_erased_in_place called with mismatched aggregate types");
        // `Monoid::merge` itself returns a new value rather than mutating in place (that's the
        // right shape for the public `Monoid` trait — merging two `&self` states has no obvious
        // owner to mutate). The erased wrapper is where we can safely take that one unavoidable
        // stack-local `T` and write it over the existing `Box`'s storage instead of allocating a
        // new one: `*self = ...` reuses this box's already-allocated memory.
        *self = Monoid::merge(self, other);
    }

    fn encode_erased(&self, out: &mut Vec<u8>) -> Result<(), StateError> {
        self.encode_state(out)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn clone_erased(&self) -> Box<dyn ErasedState> {
        Box::new(self.clone())
    }
}

impl Clone for Box<dyn ErasedState> {
    fn clone(&self) -> Self {
        self.clone_erased()
    }
}

type DecodeFn = fn(&[u8]) -> Result<Box<dyn ErasedState>, StateError>;

/// A factory that produces fresh identity states for one named aggregate.
///
/// An [`AggregateSet`](crate::aggregate_set::AggregateSet) is configured with a slice of these
/// (its "schema"). Every bucket the engine creates — at every hierarchy level — builds its
/// `AggregateSet` from the same factories, which is what lets [`ErasedState::merge_erased_in_place`]
/// safely assume matching concrete types.
#[derive(Clone)]
pub struct AggregateFactory {
    name: &'static str,
    version: u32,
    config: Vec<u8>,
    type_id: TypeId,
    make: fn() -> Box<dyn ErasedState>,
    decode: DecodeFn,
}

impl AggregateFactory {
    /// Build a factory for aggregate type `T`, registered under its own [`Aggregator::NAME`].
    ///
    /// There is deliberately no `name` parameter here: accepting one would reopen exactly the
    /// hole this type exists to close (a caller registering, say, a `Count` under the string
    /// `"sum"`). The name always comes from the type itself.
    pub fn new<A>() -> Self
    where
        A: Aggregator + Clone + 'static,
    {
        Self {
            name: A::NAME,
            version: A::VERSION,
            config: A::canonical_config(),
            type_id: TypeId::of::<A>(),
            make: || Box::new(A::identity()),
            decode: |bytes| Ok(Box::new(A::decode_state(bytes)?)),
        }
    }

    /// The registered name of this aggregate.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The registered [`Aggregator::VERSION`] of this aggregate.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The registered [`Aggregator::canonical_config`] bytes of this aggregate.
    pub fn config(&self) -> &[u8] {
        &self.config
    }

    /// `true` if states built by `self` and `other` produce interchangeable results and can be
    /// merged: same name, version and configuration, and the same concrete Rust type.
    ///
    /// The `TypeId` comparison is a within-process safeguard: merging erased states of two
    /// different types that share a name would panic on the downcast. It is deliberately not
    /// part of any cross-process identity; that is what name and version are for.
    pub fn is_compatible_with(&self, other: &AggregateFactory) -> bool {
        self.name == other.name
            && self.version == other.version
            && self.config == other.config
            && self.type_id == other.type_id
    }

    /// Rebuild a state written by [`ErasedState::encode_erased`].
    pub fn decode(&self, bytes: &[u8]) -> Result<Box<dyn ErasedState>, StateError> {
        (self.decode)(bytes)
    }

    /// Produce a fresh identity state.
    pub fn identity(&self) -> Box<dyn ErasedState> {
        (self.make)()
    }
}

impl Debug for AggregateFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AggregateFactory")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("config", &self.config)
            .finish()
    }
}
