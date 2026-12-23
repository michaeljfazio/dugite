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

    /// Two bytes, so a model key has neighbours that are not in the tree.
    fn wide(k: u16) -> Key {
        Key::from(k.to_be_bytes())
    }

    /// A range bound: a possible key, or one that sorts just after it and is
    /// never in the tree.
    fn bound() -> impl Strategy<Value = Vec<u8>> {
        (0u16..1024, any::<bool>()).prop_map(|(k, between)| {
            let mut bytes = k.to_be_bytes().to_vec();
            if between {
                bytes.push(0);
            }
            bytes
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Any bounded range, of the tree and of a view, is what a `BTreeMap`
        /// holds between the same bounds, both included. Most entries are
        /// unflushed, and some hide or delete a flushed one.
        #[test]
        fn a_bounded_range_is_the_models(
            flushed in prop::collection::vec(0u16..1024, 0..100),
            recent in prop::collection::btree_map(0u16..1024, any::<Option<u8>>(), 300..700),
            bounds in prop::collection::vec((bound(), bound()), 64),
        ) {
            let dir = tempfile::tempdir().unwrap();
            let config = LsmConfig { memtable_size: usize::MAX, ..small() };
            let mut tree = LsmTree::open(dir.path(), config).unwrap();
            let mut model = BTreeMap::new();
            for k in flushed {
                tree.insert(&wide(k), &Value::from([0, 0])).unwrap();
                model.insert(wide(k), Value::from([0, 0]));
            }
            tree.flush().unwrap();
            for (&k, v) in &recent {
                match v {
                    Some(v) => {
                        tree.insert(&wide(k), &Value::from([*v])).unwrap();
                        model.insert(wide(k), Value::from([*v]));
                    }
                    None => {
                        tree.delete(&wide(k)).unwrap();
                        model.remove(&wide(k));
                    }
                }
            }
            let view = tree.read_view().unwrap();
            prop_assert_eq!(view.memtable.len(), recent.len());

            // Beside the random ones: a single key, the gap after a key, and
            // bounds the wrong way round.
            let fixed = bounds.iter().flat_map(|(a, b)| {
                let mut gap_end = a.clone();
                gap_end.push(1);
                let (low, high) = if a <= b { (a, b) } else { (b, a) };
                [
                    (low.clone(), high.clone()),
                    (high.clone(), low.clone()),
                    (a.clone(), a.clone()),
                    ([a.as_slice(), &[0]].concat(), gap_end),
                ]
            });
            for (from, to) in fixed {
                let (from, to) = (Key::from(from), Key::from(to));
                let expected: Vec<_> = model
                    .iter()
                    .filter(|(k, _)| **k >= from && **k <= to)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let of_tree: Vec<_> = tree.range(&from, &to).unwrap().collect();
                let of_view: Vec<_> = view.range(&from, &to).unwrap().collect();
                prop_assert_eq!(&of_tree, &expected, "tree, {:?} to {:?}", from, to);
                prop_assert_eq!(&of_view, &expected, "view, {:?} to {:?}", from, to);
            }
        }
    }

    /// The store can be closed and opened again, and written to, while a view
    /// of the closed one is still read.
    #[test]
    fn a_store_reopens_while_a_view_of_it_is_alive() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, model) = about_to_compact(dir.path());
        let view = tree.read_view().unwrap();
        // Only what was flushed is there after the store is opened again.
        tree.flush().unwrap();
        drop(tree);

        let mut tree = LsmTree::open(dir.path(), small()).unwrap();
        assert!(
            holds(&tree.read_view().unwrap(), &model),
            "the reopened store"
        );
        let mut later = model.clone();
        for k in 0..=u8::MAX {
            tree.insert(&key(k), &Value::from([1])).unwrap();
            later.insert(k, vec![1]);
        }
        tree.flush().unwrap();
        assert!(holds(&view, &model), "the view of the closed store");
        assert!(
            holds(&tree.read_view().unwrap(), &later),
            "the store written to"
        );
    }

    /// Open handles of this process on the deleted file with inode `ino`.
    #[cfg(unix)]
    fn handles_on_deleted(ino: u64) -> usize {
        use std::os::unix::fs::MetadataExt;
        std::fs::read_dir("/dev/fd")
            .unwrap()
            .filter_map(|e| std::fs::metadata(e.ok()?.path()).ok())
            .filter(|m| m.ino() == ino && m.nlink() == 0)
            .count()
    }

    /// The last view of a run that a compaction deleted closes its file, which
    /// is what frees the disk space.
    #[cfg(unix)]
    #[test]
    fn the_last_view_releases_the_files_of_deleted_runs() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, model) = about_to_compact(dir.path());
        let (first, last) = (tree.read_view().unwrap(), tree.read_view().unwrap());
        let run = Arc::downgrade(&first.runs[0]);
        let file = crate::run::run_data_path(&dir.path().join("active"), first.runs[0].id);
        let ino = std::fs::metadata(&file).unwrap().ino();

        tree.flush().unwrap();
        assert!(!file.exists(), "the compaction deleted the run");
        assert_eq!(
            handles_on_deleted(ino),
            1,
            "one handle, shared by the views"
        );
        drop(first);
        assert_eq!(handles_on_deleted(ino), 1, "the last view still reads it");
        assert!(holds(&last, &model));
        drop(last);
        assert!(run.upgrade().is_none());
        assert_eq!(handles_on_deleted(ino), 0, "the last view closed it");
    }

    /// A reader checks view after view while another thread writes, flushes
    /// and compacts without pause.
    #[test]
    fn views_are_right_during_continuous_writes() {
        /// Stops the reader when the writer ends, also by a panic: the scope
        /// waits for the reader, so the test would hang instead of failing.
        struct Done<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut tree = LsmTree::open(dir.path(), small()).unwrap();
        let mut model = BTreeMap::new();
        for k in 0..100 {
            tree.insert(&key(k), &Value::from([k; 8])).unwrap();
            model.insert(k, vec![k; 8]);
        }
        let first = (tree.read_view().unwrap(), model.clone());
        let published = Mutex::new(Arc::new((tree.read_view().unwrap(), model.clone())));
        let done = std::sync::atomic::AtomicBool::new(false);
        let start = Barrier::new(2);
        let right = std::thread::scope(|s| {
            let reader = s.spawn(|| {
                start.wait();
                loop {
                    // Read before the check, so the last view is checked too.
                    let last = done.load(std::sync::atomic::Ordering::Acquire);
                    let newest = published.lock().clone();
                    if !holds(&newest.0, &newest.1) || !holds(&first.0, &first.1) {
                        return false;
                    }
                    if last {
                        return true;
                    }
                }
            });
            start.wait();
            let writing = Done(&done);
            for round in 0..200u8 {
                for k in (round % 7..=u8::MAX).step_by(7) {
                    if k % 5 == round % 5 {
                        tree.delete(&key(k)).unwrap();
                        model.remove(&k);
                    } else {
                        tree.insert(&key(k), &Value::from([round; 8])).unwrap();
                        model.insert(k, vec![round; 8]);
                    }
                }
                *published.lock() = Arc::new((tree.read_view().unwrap(), model.clone()));
            }
            drop(writing);
            reader.join().unwrap()
        });
        assert!(right, "a view did not hold what it was taken at");
    }
}
