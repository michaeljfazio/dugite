//! Reading the tree: the lookup and the range scan, and a view that keeps
//! answering as of one moment while the tree is written to.

use std::sync::Arc;

use parking_lot::Mutex;

use crate::cache::BlockCache;
use crate::error::Result;
use crate::key::Key;
use crate::memtable::MemTable;
use crate::merge::{merge_entries, MergeInputs};
use crate::run::Run;
use crate::value::Value;

/// Pages a [`ReadView`] caches (16 MB of 64 KB pages).
const VIEW_CACHE_PAGES: usize = 256;

/// The tree as it was when [`crate::LsmTree::read_view`] was called.
///
/// Later inserts, deletes, flushes, compactions and snapshot restores do not
/// change what it answers, and none of them makes it wait: it holds the
/// memtable's entries and the open files of the runs, and has a page cache of
/// its own, so that it never waits for the lock on the tree's.
///
/// While a view is alive the disk space of the runs it reads is not freed,
/// even once their files are deleted.
pub struct ReadView {
    memtable: MemTable,
    /// Newest first.
    runs: Vec<Arc<Run>>,
    cache: Mutex<BlockCache>,
}

impl ReadView {
    pub(crate) fn new(memtable: MemTable, runs: Vec<Arc<Run>>) -> Self {
        ReadView {
            memtable,
            runs,
            cache: Mutex::new(BlockCache::new(VIEW_CACHE_PAGES)),
        }
    }

    /// See [`crate::LsmTree::get`].
    pub fn get(&self, key: &Key) -> Result<Option<Value>> {
        lookup(&self.memtable, self.runs.iter().map(Ok), &self.cache, key)
    }

    /// See [`crate::LsmTree::range`].
    pub fn range(&self, from: &Key, to: &Key) -> Result<RangeIter> {
        scan(&self.memtable, self.runs.iter().map(Ok), from, to)
    }
}

/// The value of `key`: the memtable's, or else the newest run's that has one.
/// A tombstone hides the older values.
pub(crate) fn lookup<'a>(
    memtable: &MemTable,
    newest_first: impl Iterator<Item = Result<&'a Arc<Run>>>,
    cache: &Mutex<BlockCache>,
    key: &Key,
) -> Result<Option<Value>> {
    if let Some(entry) = memtable.get(key) {
        return Ok(entry.clone());
    }
    let mut cache = cache.lock();
    for run in newest_first {
        if let Some(entry) = run?.get_with_cache_insert(key, &mut cache)? {
            return Ok(entry);
        }
    }
    Ok(None)
}

/// The live entries with a key in `[from, to]`, merged from the memtable and
/// every run (the newest value of a key wins).
pub(crate) fn scan<'a>(
    memtable: &MemTable,
    newest_first: impl DoubleEndedIterator<Item = Result<&'a Arc<Run>>>,
    from: &Key,
    to: &Key,
) -> Result<RangeIter> {
    // Oldest first: a higher sequence number is newer.
    let mut inputs: MergeInputs = Vec::new();
    for run in newest_first.rev() {
        // A run that cannot be read is an error: skipping it would answer as
        // if its keys did not exist.
        inputs.push((inputs.len(), run?.scan_range(from, to)?));
    }
    let recent: Vec<_> = memtable
        .range(from, to)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !recent.is_empty() {
        inputs.push((inputs.len(), recent));
    }

    let live: Vec<(Key, Value)> = merge_entries(inputs, true)
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .collect();
    Ok(RangeIter {
        inner: live.into_iter(),
    })
}

/// Iterator over a range of key-value pairs.
pub struct RangeIter {
    inner: std::vec::IntoIter<(Key, Value)>,
}

impl Iterator for RangeIter {
    type Item = (Key, Value);

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl ExactSizeIterator for RangeIter {}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{mpsc, Barrier};
    use std::time::Duration;

    use proptest::prelude::*;

    use super::*;
    use crate::{LsmConfig, LsmTree};

    /// Small enough that a few writes flush and a few flushes compact.
    fn small() -> LsmConfig {
        LsmConfig {
            memtable_size: 256,
            page_size: 256,
            size_ratio: 2,
            fsync: false,
            ..LsmConfig::default()
        }
    }

    fn key(k: u8) -> Key {
        Key::from([k])
    }

    fn all(view: &ReadView) -> BTreeMap<u8, Vec<u8>> {
        view.range(&key(0), &key(u8::MAX))
            .unwrap()
            .map(|(k, v)| (k.as_bytes()[0], v.into_bytes()))
            .collect()
    }

    /// The view holds exactly `model`, by lookup and by scan.
    fn holds(view: &ReadView, model: &BTreeMap<u8, Vec<u8>>) -> bool {
        (0..=u8::MAX)
            .all(|k| view.get(&key(k)).unwrap().map(Value::into_bytes) == model.get(&k).cloned())
            && all(view) == *model
    }

    #[derive(Clone, Debug)]
    enum Op {
        Insert(u8, Vec<u8>),
        Delete(u8),
        Batch(Vec<(u8, Vec<u8>)>, Vec<u8>),
        Flush,
        Save,
        Restore,
        TakeView,
        DropOldestView,
    }

    fn op() -> impl Strategy<Value = Op> {
        let value = || prop::collection::vec(any::<u8>(), 1..40);
        prop_oneof![
            8 => (any::<u8>(), value()).prop_map(|(k, v)| Op::Insert(k, v)),
            4 => any::<u8>().prop_map(Op::Delete),
            2 => (
                prop::collection::vec((any::<u8>(), value()), 0..8),
                prop::collection::vec(any::<u8>(), 0..8),
            )
                .prop_map(|(i, d)| Op::Batch(i, d)),
            1 => Just(Op::Flush),
            1 => Just(Op::Save),
            1 => Just(Op::Restore),
            3 => Just(Op::TakeView),
            1 => Just(Op::DropOldestView),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// A view answers as the tree did when it was taken, whatever is done
        /// to the tree afterwards.
        #[test]
        fn a_view_keeps_the_state_it_was_taken_at(ops in prop::collection::vec(op(), 1..150)) {
            let dir = tempfile::tempdir().unwrap();
            let mut tree = LsmTree::open(dir.path(), small()).unwrap();
            let mut model = BTreeMap::new();
            let mut saved = None;
            let mut views = Vec::new();
            for op in ops {
                match op {
                    Op::Insert(k, v) => {
                        tree.insert(&key(k), &Value::from(v.clone())).unwrap();
                        model.insert(k, v);
                    }
                    Op::Delete(k) => {
                        tree.delete(&key(k)).unwrap();
                        model.remove(&k);
                    }
                    Op::Batch(inserts, deletes) => {
                        let entries: Vec<_> = inserts
                            .iter()
                            .map(|(k, v)| (key(*k), Value::from(v.clone())))
                            .collect();
                        let gone: Vec<_> = deletes.iter().map(|k| key(*k)).collect();
                        tree.apply_batch(&entries, &gone).unwrap();
                        model.extend(inserts);
                        model.retain(|k, _| !deletes.contains(k));
                    }
                    Op::Flush => tree.flush().unwrap(),
                    Op::Save => {
                        tree.save_snapshot("s", "").unwrap();
                        saved = Some(model.clone());
                    }
                    Op::Restore => {
                        if let Some(saved) = &saved {
                            tree.restore_from_snapshot("s").unwrap();
                            model = saved.clone();
                        }
                    }
                    Op::TakeView => views.push((tree.read_view().unwrap(), model.clone())),
                    Op::DropOldestView => {
                        if !views.is_empty() {
                            views.remove(0);
                        }
                    }
                }
            }
            views.push((tree.read_view().unwrap(), model));
            drop(tree);
            for (view, model) in &views {
                prop_assert!(holds(view, model));
            }
        }
    }

    /// A tree one flush short of a compaction, and what it holds.
    fn about_to_compact(dir: &std::path::Path) -> (LsmTree, BTreeMap<u8, Vec<u8>>) {
        let config = LsmConfig {
            memtable_size: usize::MAX,
            ..small()
        };
        let mut tree = LsmTree::open(dir, config).unwrap();
        let mut model = BTreeMap::new();
        for k in 0..200 {
            tree.insert(&key(k), &Value::from([k; 20])).unwrap();
            model.insert(k, vec![k; 20]);
        }
        tree.flush().unwrap();
        for k in (0..200).step_by(3) {
            tree.delete(&key(k)).unwrap();
            model.remove(&k);
        }
        (tree, model)
    }

    /// Reads finish while a compaction is held part-way, and are right both
    /// then and after it deleted the files they read.
    #[test]
    fn a_view_reads_through_a_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, model) = about_to_compact(dir.path());
        let view = Arc::new(tree.read_view().unwrap());
        let run_files = view.runs.len();
        assert_eq!(run_files, 1);
        let old_file = crate::run::run_data_path(&dir.path().join("active"), view.runs[0].id);

        let barrier = Arc::new(Barrier::new(2));
        tree.hold_compaction = Some(barrier.clone());
        let writer = std::thread::spawn(move || {
            tree.flush().unwrap();
            tree
        });
        barrier.wait();

        // The compaction is now held. A read that waits for it never answers.
        let (done, answer) = mpsc::channel();
        let (reader, expected) = (view.clone(), model.clone());
        std::thread::spawn(move || done.send(holds(&reader, &expected)));
        let during = answer.recv_timeout(Duration::from_secs(20));

        barrier.wait();
        let tree = writer.join().unwrap();
        assert_eq!(during, Ok(true), "read while the compaction was held");

        assert!(!old_file.exists(), "the compaction deleted what it merged");
        view.cache.lock().invalidate_run(view.runs[0].id);
        assert!(holds(&view, &model), "read after the files were deleted");
        assert!(
            holds(&tree.read_view().unwrap(), &model),
            "the compacted tree"
        );
    }

    /// Taking a view copies no entry.
    #[test]
    fn a_view_shares_the_memtable() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, _) = about_to_compact(dir.path());
        let k = key(0);
        let (a, b) = (tree.read_view().unwrap(), tree.read_view().unwrap());
        assert!(!a.memtable.is_empty());
        assert!(std::ptr::eq(
            a.memtable.get(&k).unwrap(),
            b.memtable.get(&k).unwrap()
        ));
    }
}
