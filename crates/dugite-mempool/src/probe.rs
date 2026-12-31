//! A work counter for the pool's per-tx bookkeeping, compiled into this crate's own unit
//! tests only (`cfg(test)`).
//!
//! A normal build never sees any of it: every `Pool*` type below is an alias for the std (or
//! `DashMap`) type it stands for and there is no counting code at all, so layout, code and
//! speed are those of a build without this file. It is not behind the
//! `test-support` feature on purpose: that feature is enabled for dependants' tests and for
//! `cargo build --all-targets` / `cargo bench` by feature unification, and a counting
//! wrapper must not reach the node binary built there or the benches. `cfg(test)` is set only
//! when this crate itself is compiled as a test harness, which nothing else links.
//!
//! In a test build each wrapper counts one unit of work per entry it probes, writes or
//! visits (a scan counts its length), on the calling thread. Every collection the pool keeps
//! per tx is wrapped, so a new walk over any of them is counted without its author
//! remembering to count it. A test reads the tally with [`work_done`] and asserts what one
//! add costs in these units, which does not vary with host load as a wall-clock ratio does.

#[cfg(not(test))]
mod plain {
    pub(crate) type PoolMap<K, V> = dashmap::DashMap<K, V>;
    pub(crate) type PoolDeque<T> = std::collections::VecDeque<T>;
    pub(crate) type PoolVec<T> = Vec<T>;
    pub(crate) type PoolSet<T> = std::collections::HashSet<T>;
    pub(crate) type PoolBTree<T> = std::collections::BTreeSet<T>;
    pub(crate) type PoolHashMap<K, V> = std::collections::HashMap<K, V>;
}
#[cfg(not(test))]
pub(crate) use plain::*;

/// How many submissions have found an admission lock held and are about to wait for it. A
/// zero-sized no-op outside this crate's unit tests; in them an atomic count that a test waits on
/// to know every submitter has reached the lock, without a clock.
#[cfg(not(test))]
pub(crate) struct LockWaits;

#[cfg(not(test))]
impl LockWaits {
    pub(crate) const fn new() -> Self {
        Self
    }
    #[inline(always)]
    pub(crate) fn about_to_block(&self) {}
}

#[cfg(test)]
pub(crate) struct LockWaits(std::sync::atomic::AtomicUsize);

#[cfg(test)]
impl LockWaits {
    pub(crate) const fn new() -> Self {
        Self(std::sync::atomic::AtomicUsize::new(0))
    }
    pub(crate) fn about_to_block(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    pub(crate) fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
pub(crate) use counted::*;

// Each wrapper mirrors the std surface the pool may use, not only what it uses today: a walk
// added later through any of it is counted, and that surface is the point.
#[cfg(test)]
#[allow(dead_code)]
mod counted {
    use dashmap::mapref::multiple::RefMulti;
    use dashmap::mapref::one::{Ref, RefMut};
    use dashmap::DashMap;
    use std::cell::Cell;
    use std::collections::{hash_map, BTreeSet, HashMap, HashSet, VecDeque};
    use std::hash::Hash;

    thread_local! {
        static WORK: Cell<u64> = const { Cell::new(0) };
    }

    /// Count `n` units of work on this thread.
    pub(crate) fn tick(n: usize) {
        WORK.with(|w| w.set(w.get().saturating_add(n as u64)));
    }

    /// The units of work counted on this thread since the last [`reset_work`].
    pub(crate) fn work_done() -> u64 {
        WORK.with(Cell::get)
    }

    /// Zero this thread's tally.
    pub(crate) fn reset_work() {
        WORK.with(|w| w.set(0));
    }

    /// An iterator that counts one unit per item it yields.
    pub(crate) struct Counting<I>(I);

    impl<I: Iterator> Iterator for Counting<I> {
        type Item = I::Item;
        fn next(&mut self) -> Option<I::Item> {
            let item = self.0.next();
            if item.is_some() {
                tick(1);
            }
            item
        }
        fn size_hint(&self) -> (usize, Option<usize>) {
            self.0.size_hint()
        }
    }

    impl<I: DoubleEndedIterator> DoubleEndedIterator for Counting<I> {
        fn next_back(&mut self) -> Option<I::Item> {
            let item = self.0.next_back();
            if item.is_some() {
                tick(1);
            }
            item
        }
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
        pub(crate) fn remove_if(&self, k: &K, f: impl FnOnce(&K, &V) -> bool) -> Option<(K, V)> {
            tick(1);
            self.0.remove_if(k, f)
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

    /// `VecDeque` with the calls the pool makes; a scan counts its length.
    pub(crate) struct PoolDeque<T>(VecDeque<T>);

    impl<T> PoolDeque<T> {
        pub(crate) fn new() -> Self {
            Self(VecDeque::new())
        }
        pub(crate) fn len(&self) -> usize {
            self.0.len()
        }
        pub(crate) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
        pub(crate) fn push_back(&mut self, v: T) {
            tick(1);
            self.0.push_back(v);
        }
        pub(crate) fn pop_front(&mut self) -> Option<T> {
            tick(1);
            self.0.pop_front()
        }
        pub(crate) fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
            self.0.extend(Counting(items.into_iter()));
        }
        pub(crate) fn iter(&self) -> Counting<std::collections::vec_deque::Iter<'_, T>> {
            Counting(self.0.iter())
        }
        pub(crate) fn retain(&mut self, f: impl FnMut(&T) -> bool) {
            tick(self.0.len());
            self.0.retain(f);
        }
        pub(crate) fn drain(
            &mut self,
            r: std::ops::RangeFull,
        ) -> std::collections::vec_deque::Drain<'_, T> {
            tick(self.0.len());
            self.0.drain(r)
        }
        pub(crate) fn clear(&mut self) {
            tick(self.0.len());
            self.0.clear();
        }
    }
    impl<T: PartialEq> PoolDeque<T> {
        pub(crate) fn contains(&self, v: &T) -> bool {
            tick(self.0.len());
            self.0.contains(v)
        }
    }

    /// `Vec` with the calls the pool makes; a scan counts its length, a push or an extended
    /// item counts one.
    pub(crate) struct PoolVec<T>(Vec<T>);

    impl<T> PoolVec<T> {
        pub(crate) fn new() -> Self {
            Self(Vec::new())
        }
        pub(crate) fn with_capacity(n: usize) -> Self {
            Self(Vec::with_capacity(n))
        }
        pub(crate) fn len(&self) -> usize {
            self.0.len()
        }
        pub(crate) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
        pub(crate) fn push(&mut self, v: T) {
            tick(1);
            self.0.push(v);
        }
        pub(crate) fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
            self.0.extend(Counting(items.into_iter()));
        }
        pub(crate) fn iter(&self) -> Counting<std::slice::Iter<'_, T>> {
            Counting(self.0.iter())
        }
    }
    impl<T: PartialEq> PoolVec<T> {
        pub(crate) fn contains(&self, v: &T) -> bool {
            tick(self.0.len());
            self.0.contains(v)
        }
    }
    impl<T> IntoIterator for PoolVec<T> {
        type Item = T;
        type IntoIter = Counting<std::vec::IntoIter<T>>;
        fn into_iter(self) -> Self::IntoIter {
            Counting(self.0.into_iter())
        }
    }
    impl<'a, T> IntoIterator for &'a PoolVec<T> {
        type Item = &'a T;
        type IntoIter = Counting<std::slice::Iter<'a, T>>;
        fn into_iter(self) -> Self::IntoIter {
            Counting(self.0.iter())
        }
    }

    /// `HashSet` with the calls the pool makes.
    pub(crate) struct PoolSet<T>(HashSet<T>);

    impl<T: Eq + Hash> PoolSet<T> {
        pub(crate) fn new() -> Self {
            Self(HashSet::new())
        }
        pub(crate) fn len(&self) -> usize {
            self.0.len()
        }
        pub(crate) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
        pub(crate) fn insert(&mut self, v: T) -> bool {
            tick(1);
            self.0.insert(v)
        }
        pub(crate) fn remove(&mut self, v: &T) -> bool {
            tick(1);
            self.0.remove(v)
        }
        pub(crate) fn contains(&self, v: &T) -> bool {
            tick(1);
            self.0.contains(v)
        }
        pub(crate) fn iter(&self) -> Counting<std::collections::hash_set::Iter<'_, T>> {
            Counting(self.0.iter())
        }
        pub(crate) fn clear(&mut self) {
            tick(self.0.len());
            self.0.clear();
        }
    }
    impl<T: Eq + Hash> Default for PoolSet<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    /// `BTreeSet` with the calls the pool makes.
    pub(crate) struct PoolBTree<T>(BTreeSet<T>);

    impl<T: Ord> PoolBTree<T> {
        pub(crate) fn new() -> Self {
            Self(BTreeSet::new())
        }
        pub(crate) fn len(&self) -> usize {
            self.0.len()
        }
        pub(crate) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
        pub(crate) fn insert(&mut self, v: T) -> bool {
            tick(1);
            self.0.insert(v)
        }
        pub(crate) fn remove(&mut self, v: &T) -> bool {
            tick(1);
            self.0.remove(v)
        }
        pub(crate) fn iter(&self) -> Counting<std::collections::btree_set::Iter<'_, T>> {
            Counting(self.0.iter())
        }
        pub(crate) fn clear(&mut self) {
            tick(self.0.len());
            self.0.clear();
        }
    }

    impl<T> IntoIterator for PoolSet<T> {
        type Item = T;
        type IntoIter = Counting<std::collections::hash_set::IntoIter<T>>;
        fn into_iter(self) -> Self::IntoIter {
            Counting(self.0.into_iter())
        }
    }
    impl<'a, T> IntoIterator for &'a PoolSet<T> {
        type Item = &'a T;
        type IntoIter = Counting<std::collections::hash_set::Iter<'a, T>>;
        fn into_iter(self) -> Self::IntoIter {
            Counting(self.0.iter())
        }
    }

    impl<K: Eq + Hash, V> std::ops::Index<&K> for PoolHashMap<K, V> {
        type Output = V;
        fn index(&self, k: &K) -> &V {
            tick(1);
            &self.0[k]
        }
    }

    /// `HashMap` with the calls the pool makes.
    pub(crate) struct PoolHashMap<K, V>(HashMap<K, V>);

    impl<K: Eq + Hash, V> PoolHashMap<K, V> {
        pub(crate) fn new() -> Self {
            Self(HashMap::new())
        }
        pub(crate) fn len(&self) -> usize {
            self.0.len()
        }
        pub(crate) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
        pub(crate) fn get(&self, k: &K) -> Option<&V> {
            tick(1);
            self.0.get(k)
        }
        pub(crate) fn get_mut(&mut self, k: &K) -> Option<&mut V> {
            tick(1);
            self.0.get_mut(k)
        }
        pub(crate) fn contains_key(&self, k: &K) -> bool {
            tick(1);
            self.0.contains_key(k)
        }
        pub(crate) fn entry(&mut self, k: K) -> hash_map::Entry<'_, K, V> {
            tick(1);
            self.0.entry(k)
        }
        pub(crate) fn remove(&mut self, k: &K) -> Option<V> {
            tick(1);
            self.0.remove(k)
        }
        pub(crate) fn iter(&self) -> Counting<hash_map::Iter<'_, K, V>> {
            Counting(self.0.iter())
        }
        pub(crate) fn clear(&mut self) {
            tick(self.0.len());
            self.0.clear();
        }
    }
}
