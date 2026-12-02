//! App-defined env values: EnvValue, StyleValue and AppValues.

use crate::contract::{MemoKey, MemoProps};
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// An app-defined value inherited down the tree like the library's own. `MemoProps`, because a memoized view under a
/// scope that sets it keys on it (`MemoView`): its key follows every value the view can read.
pub trait EnvValue: Clone + PartialEq + MemoProps + Send + Sync + 'static {
    /// A value that changes how components look is folded into the style key, so cached styles follow it.
    const AFFECTS_STYLE: bool = false;

    /// Whether the value feeds the key of every memoized view under a scope that sets it. A value few views read and
    /// that changes often (a container's geometry: every resize step) sets `false`: it is left out of the keys, and a
    /// run that reads it (`Scoped::get`) records the value's hash, so only a view that read it runs when it changes.
    const KEYS_VIEWS: bool = true;

    /// The value where nothing above sets one; computed at its first `get`, outside every hook.
    fn root() -> Self;

    /// The hash of the value, folded into `EnvKey` when `AFFECTS_STYLE`. Written by `#[env(style)]`; a value
    /// that does not affect style returns `None`.
    #[doc(hidden)]
    fn style_hash(&self) -> Option<u64> {
        None
    }
}

/// Marker for values `style` may read. `Hash`, because the value is folded into the style key.
pub trait StyleValue: EnvValue + Hash {}

/// The app values a root, a scope or a component's `content_env` carries: one entry per `EnvValue` type, the
/// innermost wins.
#[derive(Clone, Default)]
pub struct AppValues {
    entries: Arc<ValueEntries>,
}

/// Feeds the value behind an entry into a key.
type Keyer = fn(&(dyn Any + Send + Sync), &mut MemoKey);

fn keyer<T: EnvValue>(value: &(dyn Any + Send + Sync), key: &mut MemoKey) {
    if let Some(value) = value.downcast_ref::<T>() {
        value.key(key);
    }
}

#[derive(Clone, Default)]
struct ValueEntries {
    map: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
    /// How each value feeds a key, by type.
    keyers: HashMap<TypeId, Keyer>,
    /// The hash of each style-affecting value, by type.
    style: HashMap<TypeId, u64>,
    /// The hash of every style-affecting value, independent of the order they were set in.
    style_hash: u64,
    /// The hash of each value that keys no view (`EnvValue::KEYS_VIEWS` false), by type: what a run that read it records.
    tracked: HashMap<TypeId, u128>,
    /// The hash of every value that keys no view, independent of the order they were set in.
    tracked_hash: u64,
}

impl ValueEntries {
    fn rehash(&mut self) {
        self.style_hash = self
            .style
            .iter()
            .map(|(ty, hash)| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                (ty, hash).hash(&mut hasher);
                hasher.finish()
            })
            .fold(0, u64::wrapping_add);
        self.tracked_hash = self
            .tracked
            .iter()
            .map(|(ty, hash)| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                (ty, hash).hash(&mut hasher);
                hasher.finish()
            })
            .fold(0, u64::wrapping_add);
    }
}

/// The hash of `value` as a run that reads it records it: the same wherever it is read.
fn tracked_hash_of<T: EnvValue>(value: &T) -> u128 {
    let mut key = MemoKey::new();
    value.key(&mut key);
    key.finish()
}

impl AppValues {
    /// Sets the value of type `T`.
    pub fn set<T: EnvValue>(&mut self, value: T) -> &mut Self {
        debug_assert!(
            !T::AFFECTS_STYLE || value.style_hash().is_some(),
            "{} sets AFFECTS_STYLE but gives no style hash: use `#[env(style)]`",
            std::any::type_name::<T>()
        );
        let entries = Arc::make_mut(&mut self.entries);
        match value.style_hash().filter(|_| T::AFFECTS_STYLE) {
            Some(hash) => entries.style.insert(TypeId::of::<T>(), hash),
            None => entries.style.remove(&TypeId::of::<T>()),
        };
        if T::KEYS_VIEWS {
            entries.tracked.remove(&TypeId::of::<T>());
        } else {
            entries.tracked.insert(TypeId::of::<T>(), tracked_hash_of(&value));
        }
        entries.map.insert(TypeId::of::<T>(), Arc::new(value));
        entries.keyers.insert(TypeId::of::<T>(), keyer::<T>);
        entries.rehash();
        self
    }

    /// The hash of every style-affecting value, independent of the order they were set in.
    pub(crate) fn style_hash(&self) -> u64 {
        self.entries.style_hash
    }

    /// The hash of every value that keys no view, independent of the order they were set in: what a measure keyed on
    /// a view's version reads of them (`EnvFacts`).
    pub(crate) fn tracked_hash(&self) -> u64 {
        self.entries.tracked_hash
    }

    /// Which value of type `ty` this set holds: the address of its shared entry, 0 where none is set. A scope inside
    /// another holds the same entry unless it sets the value again.
    pub(crate) fn entry_of(&self, ty: TypeId) -> usize {
        self.entries.map.get(&ty).map_or(0, |value| Arc::as_ptr(value).cast::<()>() as usize)
    }

    /// The hash a run that reads the value of type `ty` records, for a value that keys no view; 0 where none is set (the
    /// root value) or the value keys views.
    pub(crate) fn hash_of(&self, ty: TypeId) -> u128 {
        self.entries.tracked.get(&ty).copied().unwrap_or(0)
    }

    /// Feeds every value that keys views into `key`, independent of the order they were set in: each value keys its own
    /// `MemoKey` (of `key`'s view), and the sum of those keys is fed. Returns the bytes the values fed.
    pub(crate) fn key(&self, key: &mut MemoKey) -> usize {
        let (mut sum, mut bytes) = (0u128, 0);
        for (ty, value) in &self.entries.map {
            if self.entries.tracked.contains_key(ty) {
                continue;
            }
            let Some(keyer) = self.entries.keyers.get(ty) else { continue };
            let mut one = key.child();
            one.feed_hash(ty);
            keyer(&**value, &mut one);
            sum = sum.wrapping_add(one.finish());
            bytes += one.bytes();
            key.absorb(&one);
        }
        key.write(&sum.to_le_bytes());
        bytes
    }

    /// A clone of the value, else `T::root()`.
    pub(crate) fn get<T: EnvValue>(&self) -> T {
        self.entries.map.get(&TypeId::of::<T>()).and_then(|value| value.downcast_ref::<T>()).cloned().unwrap_or_else(T::root)
    }

    /// Whether no value is set.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.map.is_empty()
    }

    /// Takes every value `other` sets over this set's.
    pub(crate) fn extend(&mut self, other: &AppValues) {
        let entries = Arc::make_mut(&mut self.entries);
        for (ty, value) in &other.entries.map {
            entries.map.insert(*ty, Arc::clone(value));
            if let Some(keyer) = other.entries.keyers.get(ty) {
                entries.keyers.insert(*ty, *keyer);
            }
            match other.entries.style.get(ty) {
                Some(hash) => entries.style.insert(*ty, *hash),
                None => entries.style.remove(ty),
            };
            match other.entries.tracked.get(ty) {
                Some(hash) => entries.tracked.insert(*ty, *hash),
                None => entries.tracked.remove(ty),
            };
        }
        entries.rehash();
    }
}
