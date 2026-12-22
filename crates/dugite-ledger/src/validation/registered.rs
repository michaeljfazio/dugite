//! Membership in one of the ledger's registries, read from the registry itself.

use imbl::HashMap as ImblMap;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;

/// Something with registered keys.
pub trait Contains<K>: Send + Sync {
    fn contains(&self, key: &K) -> bool;
}

impl<K: Hash + Eq + Send + Sync> Contains<K> for HashSet<K> {
    fn contains(&self, key: &K) -> bool {
        HashSet::contains(self, key)
    }
}

impl<K: Hash + Eq + Send + Sync, V: Send + Sync> Contains<K> for ImblMap<K, V> {
    fn contains(&self, key: &K) -> bool {
        self.contains_key(key)
    }
}

impl<K: Hash + Eq + Send + Sync, V: Send + Sync> Contains<K> for Arc<HashMap<K, V>> {
    fn contains(&self, key: &K) -> bool {
        self.contains_key(key)
    }
}

/// The registered keys of a registry, with the additions and removals of a transaction's own
/// certificates on top.
///
/// The base is a clone of the ledger's own persistent (or shared) map, which is O(1) to take, so
/// a context built for each transaction of a block sees what the ones before it did, and there
/// is no second copy of the registry to rebuild or to keep in step (#1898).
#[derive(Clone)]
pub struct Registered<K> {
    base: Arc<dyn Contains<K>>,
    changes: HashMap<K, bool>,
}

impl<K: Hash + Eq + Send + Sync + 'static> Registered<K> {
    pub fn keys_of(base: impl Contains<K> + 'static) -> Self {
        Registered {
            base: Arc::new(base),
            changes: HashMap::new(),
        }
    }

    pub fn insert(&mut self, key: K) {
        self.changes.insert(key, true);
    }

    pub fn remove(&mut self, key: K) {
        self.changes.insert(key, false);
    }
}

impl<K: Hash + Eq + Send + Sync + 'static> Default for Registered<K> {
    fn default() -> Self {
        Self::keys_of(HashSet::new())
    }
}

impl<K: Hash + Eq + Send + Sync> Contains<K> for Registered<K> {
    fn contains(&self, key: &K) -> bool {
        match self.changes.get(key) {
            Some(registered) => *registered,
            None => self.base.contains(key),
        }
    }
}

/// The view of an optional registry that the predicates take.
pub(super) fn view<K: Hash + Eq + Send + Sync>(
    registry: &Option<Registered<K>>,
) -> Option<&dyn Contains<K>> {
    registry.as_ref().map(|r| r as &dyn Contains<K>)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_read_over_the_base_and_never_reach_it() {
        let base: ImblMap<u8, ()> = [(1, ()), (2, ())].into_iter().collect();
        let mut keys = Registered::keys_of(base.clone());
        let before = keys.clone();
        keys.remove(1);
        keys.insert(3);
        let read = |r: &Registered<u8>| [1, 2, 3].map(|k| r.contains(&k));
        assert_eq!(read(&keys), [false, true, true]);
        assert_eq!(read(&before), [true, true, false]);
        keys.insert(1);
        keys.remove(3);
        assert_eq!(read(&keys), [true, true, false]);
        assert_eq!(base.len(), 2);
    }
}
