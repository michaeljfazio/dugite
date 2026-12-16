//! A work counter for the pool's per-tx bookkeeping, compiled only for this crate's own tests
//! and under the `test-support` feature.
//!
//! A release build never sees any of it: [`PoolMap`] is a plain alias for `DashMap` and
//! [`tick`] is an empty function the compiler removes, so the layout, the code and the speed
//! are exactly those of a build without this file.
//!
//! In a test build [`PoolMap`] is a thin wrapper that counts one unit of work per entry it
//! probes, writes or visits, on the calling thread. The pool's admission path adds the
//! `dependents` edges, the fee index and the order list to the same tally (`tick`). A test then
//! asserts what one add costs in these units, which does not vary with host load the way a
//! wall-clock ratio does. Because the three big maps count themselves, a walk added to
//! admission that touches them is counted without its author remembering to count it.

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) type PoolMap<K, V> = dashmap::DashMap<K, V>;

/// Count `n` units of work on this thread. Empty in a release build.
#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
pub(crate) fn tick(_n: usize) {}

#[cfg(any(test, feature = "test-support"))]
pub use counted::{reset_work, work_done};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use counted::{tick, PoolMap};

#[cfg(any(test, feature = "test-support"))]
mod counted {
    use dashmap::mapref::multiple::RefMulti;
    use dashmap::mapref::one::{Ref, RefMut};
    use dashmap::DashMap;
    use std::cell::Cell;
    use std::hash::Hash;

    thread_local! {
        static WORK: Cell<u64> = const { Cell::new(0) };
    }

    /// Count `n` units of work on this thread.
    pub(crate) fn tick(n: usize) {
        WORK.with(|w| w.set(w.get().saturating_add(n as u64)));
    }

    /// The units of work counted on this thread since the last [`reset_work`].
    pub fn work_done() -> u64 {
        WORK.with(Cell::get)
    }

    /// Zero this thread's tally.
    pub fn reset_work() {
        WORK.with(|w| w.set(0));
    }

    /// `DashMap` with the calls the pool makes, each counted.
    pub(crate) struct PoolMap<K, V>(DashMap<K, V>);

    impl<K: Eq + Hash, V> PoolMap<K, V> {
        pub(crate) fn new() -> Self {
            Self(DashMap::new())
        }
        pub(crate) fn get(&self, k: &K) -> Option<Ref<'_, K, V>> {
            tick(1);
            self.0.get(k)
        }
        pub(crate) fn get_mut(&self, k: &K) -> Option<RefMut<'_, K, V>> {
            tick(1);
            self.0.get_mut(k)
        }
        pub(crate) fn contains_key(&self, k: &K) -> bool {
            tick(1);
            self.0.contains_key(k)
        }
        pub(crate) fn insert(&self, k: K, v: V) -> Option<V> {
            tick(1);
            self.0.insert(k, v)
        }
        pub(crate) fn remove(&self, k: &K) -> Option<(K, V)> {
            tick(1);
            self.0.remove(k)
        }
        pub(crate) fn iter(&self) -> impl Iterator<Item = RefMulti<'_, K, V>> {
            self.0.iter().inspect(|_| tick(1))
        }
        pub(crate) fn len(&self) -> usize {
            self.0.len()
        }
        pub(crate) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
        pub(crate) fn clear(&self) {
            tick(self.0.len());
            self.0.clear();
        }
    }
}
