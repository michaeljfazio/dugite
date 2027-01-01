//! Core LsmTree implementation wiring all components together.
//!
//! Orchestrates: memtable → flush → runs → compaction → snapshots.
//!
//! ## Thread safety
//!
//! - The public API uses `&self` for reads and `&mut self` for writes.
//! - Internal `BlockCache` uses `parking_lot::Mutex` for safe interior mutation
//!   during reads (cache inserts on cache miss).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::cache::BlockCache;
use crate::compaction::{find_compaction_level, MergeOptions, MergePlan, OngoingMerge};
use crate::config::LsmConfig;
use crate::error::{Error, Result};
use crate::fault::{point, Step};
use crate::fsync::{sync_dir, sync_file};
use crate::key::Key;
use crate::level::Level;
use crate::memtable::MemTable;
use crate::read_view::{lookup, scan, RangeIter, ReadView};
use crate::run::{run_file_id, Run};
use crate::session_lock::SessionLock;
use crate::snapshot::{self, SnapshotMetadata};
use crate::value::Value;

/// Where a test simulates a process crash inside `open_snapshot`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
enum SnapCrash {
    AfterLock,
    AfterMarker,
    MidWipe,
    AfterRestore,
    AfterManifest,
}

#[cfg(test)]
thread_local! {
    static SNAP_CRASH: std::cell::Cell<Option<SnapCrash>> = const { std::cell::Cell::new(None) };
}

/// Fail with an injected error when a test armed a crash at `point`.
#[cfg(test)]
fn snap_crash_point(point: SnapCrash) -> Result<()> {
    if SNAP_CRASH.with(|c| c.get()) == Some(point) {
        return Err(Error::Io(std::io::Error::other("injected crash")));
    }
    Ok(())
}

#[cfg(not(test))]
#[inline(always)]
fn snap_crash_point(_point: SnapCrash) -> Result<()> {
    Ok(())
}

/// Manifest file name.
const MANIFEST_FILE: &str = "MANIFEST";

/// What a new manifest is written to before it is renamed into place.
const MANIFEST_TMP_FILE: &str = "MANIFEST.tmp";

/// Present while an `open_snapshot` restore is in progress.
const RESTORE_MARKER_FILE: &str = "RESTORE-IN-PROGRESS";

/// Where earlier versions kept a write-ahead log.
const OLD_LOG_DIR: &str = "wal";

/// Delete the write-ahead log that an earlier version left in the store. It is
/// never read, so one that cannot be deleted only takes up space.
fn remove_old_log(db_path: &Path) {
    let dir = db_path.join(OLD_LOG_DIR);
    match fs::remove_dir_all(&dir) {
        Ok(()) => tracing::info!(
            path = %dir.display(),
            "Deleted the write-ahead log of an earlier version; it is not read"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            path = %dir.display(),
            "The write-ahead log of an earlier version cannot be deleted; it is not read: {e}"
        ),
    }
}

/// The length of a key is a `u16` in the runs.
fn check_key_len(key: &Key) -> Result<()> {
    let (size, max) = (key.len(), u16::MAX as usize);
    if size > max {
        return Err(Error::KeyTooLarge { size, max });
    }
    Ok(())
}

/// Write the restore marker durably.
fn write_restore_marker(db_path: &Path, fsync: bool) -> Result<()> {
    let f = fs::File::create(db_path.join(RESTORE_MARKER_FILE))?;
    if fsync {
        sync_file(&f)?;
        sync_dir(db_path)?;
    }
    Ok(())
}

/// Remove the restore marker and make the removal durable.
fn remove_restore_marker(db_path: &Path, fsync: bool) -> Result<()> {
    fs::remove_file(db_path.join(RESTORE_MARKER_FILE))?;
    if fsync {
        sync_dir(db_path)?;
    }
    Ok(())
}

/// An LSM-tree database.
///
/// Provides a key-value store with:
/// - Writes to a memtable only
/// - O(log N) reads (memtable + bloom/fence/page lookup)
/// - Persistent snapshots via hard links
/// - Bounded write amplification via lazy levelling compaction
///
/// There is no write-ahead log, as in Haskell's lsm-tree, whose tables are lost
/// when they are closed unless a snapshot was saved. After a crash a store
/// opens as its last flush left it, which can be any time before the crash.
/// Only a snapshot is a state of the caller's choice: whoever needs one after a
/// crash saves it and restores it.
pub struct LsmTree {
    /// Database root directory.
    db_path: PathBuf,
    /// Active runs directory.
    active_dir: PathBuf,
    /// Configuration.
    config: LsmConfig,
    /// In-memory sorted write buffer.
    memtable: MemTable,
    /// On-disk sorted runs, keyed by run ID.
    runs: HashMap<u64, Arc<Run>>,
    /// Level structure (which runs at which level).
    levels: Vec<Level>,
    /// Next run ID to allocate.
    next_run_id: u64,
    /// The merge that the writes are doing, a piece each. There is never more than
    /// one. It is not on disk: a store that is opened again starts it over.
    merge: Option<OngoingMerge>,
    /// Work the writes owe it, see [`LsmConfig::merge_work_per_write`].
    merge_work: usize,
    /// Block cache for SSTable pages (interior mutability for reads).
    cache: Mutex<BlockCache>,
    /// How long this tree's flushes and compactions took.
    timings: crate::timing::Timings,
    /// Exclusive session lock. `None` only for a read-only tree of a store
    /// that has no lock file (nothing can hold it).
    _lock: Option<SessionLock>,
    /// Opened with [`LsmTree::open_snapshot_read_only`]: every write is refused
    /// and nothing under the store directory is created or changed.
    read_only: bool,
    /// An in-place restore has begun and has not finished: the memtable and
    /// the runs are of neither state. Every read and write fails with
    /// [`Error::RestoreInProgress`] until a restore succeeds.
    restoring: bool,
    /// Test-only: simulate a process crash at this point of a compaction.
    #[cfg(test)]
    crash_at: Option<CrashPoint>,
    /// Test-only: a compaction waits here twice, once its inputs are merged
    /// and before their files are deleted, with the page cache locked.
    #[cfg(test)]
    pub(crate) hold_compaction: Option<Arc<std::sync::Barrier>>,
}

/// Of the work of a write: a byte written is merged at most once for each level it
/// passes, and together with four to five times as much at the last one. With this
/// much for each byte, and something for each write, the merges keep up with the
/// flushes.
const MERGE_WORK_PER_BYTE: usize = 16;

/// A flush does the merge work of this many writes. A small merge ends with the flush
/// that set it off.
const WRITES_OF_A_FLUSH: usize = 64;

/// One call does the merge work of at most this many writes. What a large batch owes
/// beyond it is done by the calls that follow.
const WRITES_OF_MOST_WORK: usize = 4096;

/// A store with too many runs merges at most this many times as fast. The writes of one
/// block hold the ledger back together, so the factor has to have an end.
const MOST_HURRY: usize = 4;

/// From 64 runs on (at a size ratio of 4) the next write does the merges that are due to
/// their end, however long that takes, so that the number of runs has a limit in any case.
/// Not the flush that makes the 64th run: that can be the save of a shutdown, which a
/// supervisor ends with a kill if it takes too long.
const SIZE_RATIOS_OF_MOST_RUNS: usize = 16;

/// Writes save up the merge work they owe until it is that of this many writes.
const WRITES_OF_LEAST_WORK: usize = 16;

/// The compactions that one write completed, for the log line of a slow write.
#[derive(Debug, Default)]
struct Compacted {
    /// How many, one after the other.
    count: usize,
    /// The runs they merged.
    input_runs: usize,
    /// The bytes of those runs (pages times page size).
    input_bytes: usize,
    /// The bytes of the runs they wrote.
    output_bytes: usize,
    /// The time of the longest of them, in all the writes that did a part of it.
    longest: std::time::Duration,
}

/// What a flush did, for the same line.
#[derive(Debug, Default)]
struct Flushed {
    took: std::time::Duration,
    entries: usize,
    memtable_bytes: usize,
    run_bytes: usize,
}

/// Where a test simulates a process crash during `work_on_merges`.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CrashPoint {
    /// The merged run is written, the manifest on disk is still the old one.
    AfterCompaction,
    /// The new manifest is saved, the consumed run files are not yet deleted.
    AfterManifest,
    /// A flush wrote its run, but the manifest does not name it yet.
    FlushBeforeManifest,
    /// A flush saved the manifest naming its run and did nothing more.
    FlushAfterManifest,
}

impl LsmTree {
    /// Open or create an LSM tree database at the given path.
    pub fn open(path: impl AsRef<Path>, config: LsmConfig) -> Result<Self> {
        let db_path = path.as_ref().to_path_buf();
        fs::create_dir_all(&db_path)?;

        let active_dir = db_path.join("active");
        fs::create_dir_all(&active_dir)?;

        // Acquire exclusive lock
        let lock = SessionLock::acquire(&db_path)?;

        // An interrupted `open_snapshot` left the store in neither state.
        if db_path.join(RESTORE_MARKER_FILE).exists() {
            return Err(Error::RestoreInProgress);
        }

        // Load manifest or start fresh
        // `try_exists`: a stat that fails (permissions, I/O) is an error, not
        // "no manifest", which would read a damaged store as a new one.
        let manifest_absent = !db_path.join(MANIFEST_FILE).try_exists()?;
        let (mut levels, next_run_id, runs, named_run_ids) =
            load_manifest(&db_path, &active_dir, config.page_size)?;

        // A crash can leave run files no manifest names: the output of a
        // compaction that died before its manifest was saved, or the inputs
        // of one that died before they were deleted.
        remove_orphan_runs(&active_dir, &named_run_ids)?;
        remove_old_log(&db_path);

        // Ensure at least one level exists
        if levels.is_empty() {
            levels.push(Level::new(0));
        }

        let cache = Mutex::new(BlockCache::new(config.cache_capacity()));

        let tree = LsmTree {
            db_path,
            active_dir,
            config,
            memtable: MemTable::new(),
            runs,
            levels,
            next_run_id,
            merge: None,
            merge_work: 0,
            cache,
            timings: crate::timing::Timings::new(),
            _lock: Some(lock),
            read_only: false,
            restoring: false,
            #[cfg(test)]
            crash_at: None,
            #[cfg(test)]
            hold_compaction: None,
        };
        if manifest_absent {
            // Written now, so that a manifest which is gone LATER is
            // recognisable as damage (see `load_manifest`). A first flush that
            // dies before saving its manifest then still finds this one.
            tree.save_manifest()?;
        }
        Ok(tree)
    }

    /// Open an LSM tree from a named snapshot.
    ///
    /// The snapshot's runs are restored to the active directory, and the tree
    /// is opened with the state captured at snapshot time.
    ///
    /// The restored state also becomes the store's durable state: a manifest
    /// naming exactly the restored runs is saved, so a later plain
    /// [`LsmTree::open`] reads the snapshot's state.
    ///
    /// The replacement is not one atomic step, so it is bracketed by a
    /// durable marker file. The snapshot is validated first; then the marker
    /// is written (file and directory fsynced) BEFORE anything is wiped, and
    /// removed only after the new manifest is durable.
    /// While the marker exists a plain `open` fails with
    /// [`Error::RestoreInProgress`]: a crash part-way leaves a store that is
    /// neither the old state nor the snapshot's (the old manifest over an
    /// emptied `active/`, or over some of the restored runs), and no check of
    /// the manifest alone can tell. Calling `open_snapshot` again completes it.
    ///
    /// `next_run_id` never moves back below the replaced state's, so an id
    /// the old state used is not handed out again.
    pub fn open_snapshot(path: impl AsRef<Path>, name: &str) -> Result<Self> {
        let db_path = path.as_ref().to_path_buf();
        fs::create_dir_all(&db_path)?;

        let active_dir = db_path.join("active");
        let snapshots_dir = snapshot::snapshot_dir(&db_path);

        // Acquire lock
        let lock = SessionLock::acquire(&db_path)?;
        snap_crash_point(SnapCrash::AfterLock)?;

        // Validate the snapshot BEFORE anything is wiped: an unknown name or
        // a snapshot missing a run file must leave the store as it was.
        let config = LsmConfig::default();
        let (metadata, _) = validate_snapshot(&snapshots_dir, name, config.page_size)?;

        // The highest next_run_id the replaced state could have used: its
        // manifest's, and one past any run file still on disk.
        let mut next_run_id = metadata.next_run_id;
        if let Ok(bytes) = fs::read(db_path.join(MANIFEST_FILE)) {
            if let Ok(old) = SnapshotMetadata::from_bytes(&bytes) {
                next_run_id = next_run_id.max(old.next_run_id);
            }
        }
        if let Ok(entries) = fs::read_dir(&active_dir) {
            for entry in entries.flatten() {
                if let Some(id) = entry.file_name().to_str().and_then(run_file_id) {
                    next_run_id = next_run_id.max(id + 1);
                }
            }
        }

        // From here the store is in neither state until the marker is gone.
        write_restore_marker(&db_path, config.fsync)?;
        snap_crash_point(SnapCrash::AfterMarker)?;

        if active_dir.exists() {
            let mut removed = 0;
            for entry in fs::read_dir(&active_dir)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
                removed += 1;
                if removed == 2 {
                    snap_crash_point(SnapCrash::MidWipe)?;
                }
            }
            fs::remove_dir_all(&active_dir)?;
        }
        fs::create_dir_all(&active_dir)?;

        // Link the snapshot's runs in.
        snapshot::open_snapshot(&snapshots_dir, &active_dir, name)?;

        // Reconstruct levels and runs
        let mut levels: Vec<Level> = Vec::new();
        let mut runs = HashMap::new();

        for &(level_num, run_id) in &metadata.runs {
            while levels.len() <= level_num {
                levels.push(Level::new(levels.len()));
            }
            levels[level_num].add_run(run_id);

            let run = Run::open(&active_dir, run_id, config.page_size)?;
            runs.insert(run_id, Arc::new(run));
        }

        if levels.is_empty() {
            levels.push(Level::new(0));
        }
        snap_crash_point(SnapCrash::AfterRestore)?;

        let cache = Mutex::new(BlockCache::new(config.cache_capacity()));

        let tree = LsmTree {
            db_path,
            active_dir,
            config,
            memtable: MemTable::new(),
            runs,
            levels,
            next_run_id,
            merge: None,
            merge_work: 0,
            cache,
            timings: crate::timing::Timings::new(),
            _lock: Some(lock),
            read_only: false,
            restoring: false,
            #[cfg(test)]
            crash_at: None,
            #[cfg(test)]
            hold_compaction: None,
        };

        // Make the restored state the durable one: the runs' names first, then
        // the manifest that names them.
        if tree.config.fsync {
            sync_dir(&tree.active_dir)?;
        }
        tree.save_manifest()?;
        snap_crash_point(SnapCrash::AfterManifest)?;

        // Only now is the restore complete.
        remove_restore_marker(&tree.db_path, tree.config.fsync)?;
        remove_old_log(&tree.db_path);
        Ok(tree)
    }

    /// Open a named snapshot for reading only.
    ///
    /// The tree reads the snapshot's runs where they are, in
    /// `snapshots/<name>/`: nothing is linked, wiped, created or written, so
    /// the store directory is byte-identical afterwards (the file system's
    /// access times aside). The live state of the store is not read at all.
    /// Use it to read a snapshot without disturbing a store a node will resume
    /// from, where [`LsmTree::open_snapshot`] REPLACES the live state with the
    /// snapshot's.
    ///
    /// The session lock is taken when the store has a lock file, so a store a
    /// node holds is refused (`DatabaseLocked`) exactly as for `open`; a store
    /// with no lock file is read without one, and none is created. Every write
    /// fails with [`Error::ReadOnly`].
    ///
    /// Without a lock file nothing is held, so a writer that opens the store
    /// while this tree is alive can delete the snapshot's run files under it
    /// (for example by saving a snapshot of the same name). The tree holds the
    /// files open, so it goes on reading the snapshot it opened; only `open`
    /// itself can then fail. Do not read a store a node may start on
    /// concurrently.
    pub fn open_snapshot_read_only(path: impl AsRef<Path>, name: &str) -> Result<Self> {
        let db_path = path.as_ref().to_path_buf();
        let snapshots_dir = snapshot::snapshot_dir(&db_path);
        let lock = SessionLock::acquire_existing(&db_path)?;

        let config = LsmConfig::default();
        let (metadata, _) = validate_snapshot(&snapshots_dir, name, config.page_size)?;
        let snap_dir = snapshots_dir.join(name);

        let mut levels: Vec<Level> = Vec::new();
        let mut runs = HashMap::new();
        for &(level_num, run_id) in &metadata.runs {
            while levels.len() <= level_num {
                levels.push(Level::new(levels.len()));
            }
            levels[level_num].add_run(run_id);
            let run = Run::open(&snap_dir, run_id, config.page_size).map_err(|e| {
                Error::RunUnavailable {
                    run_id,
                    source: Box::new(e),
                }
            })?;
            runs.insert(run_id, Arc::new(run));
        }
        if levels.is_empty() {
            levels.push(Level::new(0));
        }

        let cache = Mutex::new(BlockCache::new(config.cache_capacity()));
        Ok(LsmTree {
            active_dir: db_path.join("active"),
            db_path,
            config,
            memtable: MemTable::new(),
            runs,
            levels,
            next_run_id: metadata.next_run_id,
            merge: None,
            merge_work: 0,
            cache,
            timings: crate::timing::Timings::new(),
            _lock: lock,
            read_only: true,
            restoring: false,
            #[cfg(test)]
            crash_at: None,
            #[cfg(test)]
            hold_compaction: None,
        })
    }

    fn check_writable(&self) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        self.check_state()
    }

    /// Fail while the tree holds no state that could be read or saved.
    fn check_state(&self) -> Result<()> {
        if self.restoring {
            return Err(Error::RestoreInProgress);
        }
        Ok(())
    }

    /// The open run `run_id`, which a level names. Not having it is an error:
    /// going on without it would answer as if its keys did not exist.
    fn run(&self, run_id: u64) -> Result<&Arc<Run>> {
        self.runs.get(&run_id).ok_or_else(|| {
            Error::Manifest(format!("run {run_id} is named by a level but not open"))
        })
    }

    /// Look up a key. Returns `Some(value)` if found, `None` if not found.
    ///
    /// Search order: memtable → levels (newest to oldest). The first match
    /// wins. A tombstone in the memtable or a newer run shadows older values.
    pub fn get(&self, key: &Key) -> Result<Option<Value>> {
        self.check_state()?;
        lookup(&self.memtable, self.runs_newest_first(), &self.cache, key)
    }

    /// The runs in the order a lookup searches them.
    fn runs_newest_first(&self) -> impl DoubleEndedIterator<Item = Result<&Arc<Run>>> {
        self.levels
            .iter()
            .flat_map(|level| level.run_ids.iter().rev())
            .map(|&id| self.run(id))
    }

    /// The tree as it is now, for reading while the tree is written to.
    ///
    /// O(number of runs): the memtable and the runs are shared, not copied.
    pub fn read_view(&self) -> Result<ReadView> {
        self.check_state()?;
        let runs = self
            .runs_newest_first()
            .map(|run| run.cloned())
            .collect::<Result<_>>()?;
        Ok(ReadView::new(self.memtable.clone(), runs))
    }

    /// How long this tree's flushes and compactions took, since it was opened.
    pub fn timings(&self) -> &crate::timing::Timings {
        &self.timings
    }

    /// Insert a key-value pair.
    ///
    /// A memtable that has reached the configured size is flushed to disk
    /// first, and a piece of the merge that is going on, if any, is done. The write
    /// is then applied to the memtable: a crash before the next
    /// flush loses it. On an error the write has not happened.
    pub fn insert(&mut self, key: &Key, value: &Value) -> Result<()> {
        self.check_writable()?;
        check_key_len(key)?;
        self.before_writes(1, key.len() + value.len())?;
        self.memtable.insert(key.clone(), value.clone());
        Ok(())
    }

    /// Delete a key (write a tombstone).
    ///
    /// The tombstone is applied to the memtable. Tombstones are cleaned up during
    /// compaction at the last level. As with [`LsmTree::insert`], on an error the
    /// delete has not happened.
    pub fn delete(&mut self, key: &Key) -> Result<()> {
        self.check_writable()?;
        check_key_len(key)?;
        self.before_writes(1, key.len())?;
        self.memtable.delete(key.clone());
        Ok(())
    }

    /// Iterate over entries in the key range [from, to] (inclusive both ends).
    ///
    /// Merges results from the memtable and all runs, deduplicating by key
    /// (newest value wins). Tombstones are filtered out.
    ///
    /// Returns a collected Vec because the merged result requires processing
    /// all sources. For the UTxO use case, ranges are rare (full scans at
    /// epoch boundaries) so this is acceptable.
    pub fn range(&self, from: &Key, to: &Key) -> Result<RangeIter> {
        self.check_state()?;
        scan(&self.memtable, self.runs_newest_first(), from, to)
    }

    /// Save a persistent snapshot of the current tree state. On an error the
    /// tree is unchanged, and so is an older snapshot of that name.
    pub fn save_snapshot(&mut self, name: &str, label: &str) -> Result<()> {
        self.check_writable()?;
        // Flush memtable first to ensure all data is on disk
        if !self.memtable.is_empty() {
            self.flush_memtable()?;
        }

        let snapshots_dir = snapshot::snapshot_dir(&self.db_path);

        // Build metadata
        let mut runs_meta = Vec::new();
        for level in &self.levels {
            for &run_id in &level.run_ids {
                runs_meta.push((level.number, run_id));
            }
        }

        let metadata = SnapshotMetadata {
            label: label.to_string(),
            runs: runs_meta,
            next_run_id: self.next_run_id,
        };

        snapshot::save_snapshot(
            &self.active_dir,
            &snapshots_dir,
            name,
            label,
            &metadata,
            self.config.fsync,
        )
    }

    /// Delete a named snapshot.
    pub fn delete_snapshot(&self, name: &str) -> Result<()> {
        self.check_writable()?;
        let snapshots_dir = snapshot::snapshot_dir(&self.db_path);
        snapshot::delete_snapshot(&snapshots_dir, name)
    }

    /// Rename snapshot `from` to `to`, replacing any snapshot named `to`.
    pub fn rename_snapshot(&self, from: &str, to: &str) -> Result<()> {
        self.check_writable()?;
        let snapshots_dir = snapshot::snapshot_dir(&self.db_path);
        snapshot::rename_snapshot(&snapshots_dir, from, to)
    }

    /// Restore this already-open tree to the state recorded in a named snapshot.
    ///
    /// Unlike `open_snapshot`, this operates on the existing open instance and
    /// does NOT acquire a new lock — the caller already holds the session lock.
    /// This is the correct path for in-place rollback when the tree is already
    /// open: calling `open_snapshot` on the same path would fail with a lock
    /// conflict because the process already owns the lock file.
    ///
    /// The result survives a process crash: the manifest names the snapshot's
    /// runs, so the next open comes up at the snapshot too. The steps are
    /// ordered so that every manifest on disk names run files that exist. A
    /// crash part-way leaves the tree at its old runs or at the snapshot's, and
    /// a repeated restore completes it. The links are not fsynced, so a power
    /// loss can still lose or reorder these writes.
    ///
    /// The snapshot is validated first, and an error there has changed
    /// nothing. After an error in a later step the tree is of neither state:
    /// every read and write fails with [`Error::RestoreInProgress`] until a
    /// repeated restore succeeds or the tree is opened again.
    ///
    /// Steps:
    ///   1. Discard the memtable.
    ///   2. Link the snapshot's run files into active/, replacing (by rename)
    ///      any same-id file that is not already the snapshot's.
    ///   3. Save a manifest that names the snapshot's runs.
    ///   4. Delete the run files that only the old state used.
    ///   5. Clear the block cache.
    ///
    /// `next_run_id` never moves back, so a run written later cannot reuse
    /// the id of a run file that still exists somewhere.
    pub fn restore_from_snapshot(&mut self, name: &str) -> Result<()> {
        // Allowed while an earlier restore is unfinished: this completes it.
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let snapshots_dir = snapshot::snapshot_dir(&self.db_path);
        let (_, mut validated) = validate_snapshot(&snapshots_dir, name, self.config.page_size)?;
        self.restoring = true;

        // A merge is of runs of the old state.
        self.merge_work = 0;
        if let Some(id) = self.merge.take().map(|merge| merge.new_id) {
            self.delete_run_files(id);
        }

        // Discard the memtable — snapshot state is authoritative.
        self.memtable = MemTable::new();

        // Same-id files are replaced: an id can have been reused after an
        // older restore moved `next_run_id` back, so an existing file is not
        // necessarily the snapshot's. Each replacement is a rename, so a path
        // the old manifest names is never missing.
        let metadata =
            snapshot::link_snapshot_runs_replacing(&snapshots_dir, &self.active_dir, name)?;
        let snapshot_ids: std::collections::HashSet<u64> =
            metadata.runs.iter().map(|&(_, id)| id).collect();
        let old_ids: Vec<u64> = self
            .runs
            .keys()
            .copied()
            .filter(|id| !snapshot_ids.contains(id))
            .collect();

        // Reconstruct levels and runs from the restored metadata.
        let mut levels: Vec<Level> = Vec::new();
        let mut runs = HashMap::new();
        for &(level_num, run_id) in &metadata.runs {
            while levels.len() <= level_num {
                levels.push(Level::new(levels.len()));
            }
            levels[level_num].add_run(run_id);
            point(Step::RestoreOpen)?;
            // Opening a run reads all of it, and the validation has done that.
            // Only a file that had to be copied is another one than it read.
            let snap_dir = snapshots_dir.join(name);
            let run = match validated.remove(&run_id) {
                Some(run) if snapshot::same_run_files(&snap_dir, &self.active_dir, run_id) => {
                    run.moved_to(&self.active_dir)
                }
                _ => Run::open(&self.active_dir, run_id, self.config.page_size)?,
            };
            runs.insert(run_id, Arc::new(run));
        }
        if levels.is_empty() {
            levels.push(Level::new(0));
        }
        self.levels = levels;
        self.runs = runs;
        self.next_run_id = self.next_run_id.max(metadata.next_run_id);

        self.save_manifest()?;

        for run_id in old_ids {
            self.delete_run_files(run_id);
        }

        // Invalidate the block cache — entries from the old state are stale.
        *self.cache.lock() = BlockCache::new(self.config.cache_capacity());

        self.restoring = false;
        Ok(())
    }

    /// The names of this tree's complete snapshots, sorted.
    pub fn list_snapshots(&self) -> Vec<String> {
        snapshot::list_snapshots(&snapshot::snapshot_dir(&self.db_path))
    }

    /// The label a named snapshot was saved with.
    pub fn snapshot_label(&self, name: &str) -> Result<String> {
        let snapshots_dir = snapshot::snapshot_dir(&self.db_path);
        Ok(snapshot::load_snapshot_metadata(&snapshots_dir, name)?.label)
    }

    /// Apply a batch of inserts and deletes atomically.
    ///
    /// On an error nothing of the batch has been applied.
    ///
    /// The flush threshold is checked once, before anything is written, so the
    /// operations of a batch always reach the disk in the same flush.
    ///
    /// Operations are applied in the order supplied:
    ///   1. All inserts (new UTxO outputs)
    ///   2. All deletes (spent UTxO inputs as tombstones)
    ///
    /// This ordering does not matter for correctness in the LSM model because
    /// the memtable is an ordered map — the last write to a key wins regardless
    /// of application order within the same "generation" — but inserts first
    /// is safer against any future optimisation that reorders within a batch.
    pub fn apply_batch(&mut self, inserts: &[(Key, Value)], deletes: &[Key]) -> Result<()> {
        self.check_writable()?;
        let mut bytes = 0;
        for key in inserts.iter().map(|(key, _)| key).chain(deletes) {
            check_key_len(key)?;
            bytes += key.len();
        }
        bytes += inserts.iter().map(|(_, value)| value.len()).sum::<usize>();
        self.before_writes(inserts.len() + deletes.len(), bytes)?;

        // Apply all inserts then all deletes. In the memtable (an ordered map)
        // writes are O(log N) per key; collecting them in one pass avoids
        // the per-key flush-threshold check overhead.
        for (key, value) in inserts {
            self.memtable.insert(key.clone(), value.clone());
        }
        for key in deletes {
            self.memtable.delete(key.clone());
        }

        Ok(())
    }

    /// Whether an in-place restore has begun and not finished. Every read and
    /// write then fails with [`Error::RestoreInProgress`].
    pub fn is_restoring(&self) -> bool {
        self.restoring
    }

    /// Flush the memtable to disk as a new sorted run. On an error the tree
    /// holds what it held before, and the flush can be repeated.
    pub fn flush(&mut self) -> Result<()> {
        self.check_writable()?;
        if !self.memtable.is_empty() {
            self.flush_memtable()?;
        }
        Ok(())
    }

    /// What `writes` writes of `bytes` bytes do before they are applied, so that a
    /// failure refuses them: flush a memtable that has reached its size, and do
    /// their part of the merge that is going on.
    fn before_writes(&mut self, writes: usize, bytes: usize) -> Result<()> {
        if self.merge.is_some()
            || find_compaction_level(&self.levels, self.config.size_ratio).is_some()
        {
            // Runs pile up only when merges are lost again and again. Each start of a
            // node replays k blocks at least, and with this factor their writes do a
            // merge of the whole set.
            let usual = self.config.size_ratio.saturating_mul(4);
            let hurry = (self.runs.len().saturating_sub(usual) + 1).min(MOST_HURRY);
            let work = writes
                .saturating_mul(self.config.merge_work_per_write)
                .saturating_add(bytes.saturating_mul(MERGE_WORK_PER_BYTE))
                .saturating_mul(hurry);
            let most_runs = self
                .config
                .size_ratio
                .saturating_mul(SIZE_RATIOS_OF_MOST_RUNS);
            self.merge_work = if self.runs.len() >= most_runs {
                usize::MAX
            } else {
                self.merge_work.saturating_add(work)
            };
        }
        if self.memtable.approx_bytes() >= self.config.memtable_size {
            return self.flush_memtable();
        }
        let least = self
            .config
            .merge_work_per_write
            .saturating_mul(WRITES_OF_LEAST_WORK);
        if self.merge_work == 0 || self.merge_work < least {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let compacted = self.work_on_merges()?;
        self.record_stall(started.elapsed(), None, &compacted);
        Ok(())
    }

    /// Internal: flush the memtable to a new run, and begin or go on with a merge.
    ///
    /// The memtable is the only copy of its entries. It is emptied once the run
    /// is named by a durable manifest, so a failure leaves it as it was.
    fn flush_memtable(&mut self) -> Result<()> {
        if self.memtable.is_empty() {
            return Ok(());
        }

        let started = std::time::Instant::now();
        let entries = self.memtable.len();
        let memtable_bytes = self.memtable.approx_bytes();
        let run_id = self.next_run_id;
        let run = match Run::write_from(
            &self.active_dir,
            run_id,
            self.memtable.iter(),
            self.config.page_size,
            self.config.bloom_filter_bits_per_key,
        ) {
            Ok(run) => run,
            Err(e) => {
                self.delete_run_files(run_id);
                return Err(e);
            }
        };
        #[cfg(test)]
        if self.crash_at == Some(CrashPoint::FlushBeforeManifest) {
            return Err(Error::Manifest("injected crash".to_string()));
        }

        let run_bytes = run.page_count.saturating_mul(self.config.page_size);
        let mut levels = self.levels.clone();
        levels[0].add_run(run_id);
        self.commit(levels, Some(run), &[], run_id)?;
        #[cfg(test)]
        if self.crash_at == Some(CrashPoint::FlushAfterManifest) {
            return Err(Error::Manifest("injected crash".to_string()));
        }
        self.memtable.clear();

        // The flush alone; each compaction is counted on its own as well.
        let flush_took = started.elapsed();
        self.timings.flush.record(flush_took);
        crate::timing::PROCESS.flush.record(flush_took);

        let work = self
            .config
            .merge_work_per_write
            .saturating_mul(WRITES_OF_A_FLUSH);
        self.merge_work = self.merge_work.saturating_add(work);
        let compacted = self.work_on_merges()?;

        let flushed = Flushed {
            took: flush_took,
            entries,
            memtable_bytes,
            run_bytes,
        };
        self.record_stall(started.elapsed(), Some(flushed), &compacted);
        Ok(())
    }

    /// Count what one write waited for in all: a flush, if it made one, and its part
    /// of a merge. Almost every write does a part, so one that did nothing else is
    /// counted only if that took long.
    fn record_stall(
        &self,
        took: std::time::Duration,
        flushed: Option<Flushed>,
        compacted: &Compacted,
    ) {
        if flushed.is_none() && took < crate::timing::STALL {
            return;
        }
        self.timings.stall.record(took);
        crate::timing::PROCESS.stall.record(took);
        if took < crate::timing::SLOW {
            return;
        }
        let flushed = flushed.unwrap_or_default();
        tracing::info!(
            duration_ms = took.as_millis() as u64,
            flush_ms = flushed.took.as_millis() as u64,
            flushed_entries = flushed.entries,
            memtable_bytes = flushed.memtable_bytes,
            flushed_run_bytes = flushed.run_bytes,
            compactions_ended = compacted.count,
            compacted_runs = compacted.input_runs,
            compacted_input_bytes = compacted.input_bytes,
            compacted_output_bytes = compacted.output_bytes,
            longest_compaction_ms = compacted.longest.as_millis() as u64,
            "LSM flush and merge work took over a second; the write that did them \
             waited for all of it"
        );
    }

    /// Delete the files of a run that no manifest names. A failure is only
    /// reported: a file that stays is overwritten by the next run with this id,
    /// or deleted by the next open.
    fn delete_run_files(&self, run_id: u64) {
        if let Err(e) = Run::delete_files(&self.active_dir, run_id) {
            tracing::warn!("Failed to delete the files of unused run {run_id}: {e}");
        }
    }

    /// Do the merge work that is owed: go on with the merge there is, and begin one
    /// where a level has reached its number of runs.
    ///
    /// On an error that merge is given up, and the tree is at the levels of the last
    /// one that was completed. The next work begins it again.
    fn work_on_merges(&mut self) -> Result<Compacted> {
        let mut compacted = Compacted::default();
        let owed = std::mem::take(&mut self.merge_work);
        // Only too many runs owe this much.
        let most = if owed == usize::MAX {
            owed
        } else {
            self.config
                .merge_work_per_write
                .saturating_mul(WRITES_OF_MOST_WORK)
        };
        let mut work = owed.min(most);
        let later = owed - work;
        while work > 0 {
            let started = std::time::Instant::now();
            let mut merge = match self.merge.take() {
                Some(merge) => merge,
                None => match self.begin_merge()? {
                    Some(merge) => merge,
                    // Nothing to merge, so nothing is owed.
                    None => return Ok(compacted),
                },
            };
            if !merge.is_written() {
                if let Err(e) = merge.step(&mut work) {
                    let id = merge.new_id;
                    drop(merge);
                    self.delete_run_files(id);
                    return Err(e);
                }
                merge.took += started.elapsed();
                // What is left of the work can be nothing: the rest, with its syncs,
                // is for the next write then.
                self.merge = Some(merge);
                continue;
            }
            self.end_merge(merge, started, &mut compacted)?;
        }
        self.merge_work = later;
        Ok(compacted)
    }

    fn begin_merge(&mut self) -> Result<Option<OngoingMerge>> {
        let Some(level) = find_compaction_level(&self.levels, self.config.size_ratio) else {
            return Ok(None);
        };
        let plan = MergePlan::new(&self.levels, &self.runs, level, self.config.size_ratio)?;
        let options = MergeOptions {
            dir: self.active_dir.clone(),
            page_size: self.config.page_size,
            bloom_bits_per_key: self.config.bloom_filter_bits_per_key,
            fsync: self.config.fsync,
        };
        let merge = OngoingMerge::start(plan, &self.runs, self.next_run_id, options)?;
        // Flushes go on meanwhile and take the ids after it.
        self.next_run_id += 1;
        Ok(Some(merge))
    }

    /// Put the run of a merge that is written in the place of its inputs.
    fn end_merge(
        &mut self,
        merge: OngoingMerge,
        started: std::time::Instant,
        compacted: &mut Compacted,
    ) -> Result<()> {
        #[cfg(test)]
        if self.crash_at == Some(CrashPoint::AfterCompaction) {
            return Err(Error::Manifest("injected crash".to_string()));
        }
        let (new_id, before) = (merge.new_id, merge.took);
        let (input_entries, input_pages) = (merge.input_entries, merge.input_pages);
        let consumed = merge.plan.consumed.clone();
        let plan_levels = |output| merge.plan.apply(&self.levels, output);
        let (with, without) = (plan_levels(Some(new_id)), plan_levels(None));
        let new_run = merge.into_run();
        let levels = if new_run.is_some() { with } else { without };
        let (output_entries, output_pages) = new_run
            .as_ref()
            .map_or((0, 0), |run| (run.entry_count, run.page_count));

        // Save (and fsync) the manifest that no longer names the consumed
        // runs BEFORE deleting their files: a crash in between leaves
        // orphan files (removed at the next open), never a manifest that
        // names a missing run (#1301).
        self.commit(levels, new_run, &consumed, new_id)?;

        #[cfg(test)]
        if self.crash_at == Some(CrashPoint::AfterManifest) {
            return Err(Error::Manifest("injected crash".to_string()));
        }

        let input_runs = consumed.len();
        for id in consumed {
            self.delete_run_files(id);
        }

        let took = before + started.elapsed();
        let page_size = self.config.page_size;
        self.timings.compaction.record(took);
        crate::timing::PROCESS.compaction.record(took);
        compacted.count += 1;
        compacted.input_runs += input_runs;
        compacted.input_bytes += input_pages.saturating_mul(page_size);
        compacted.output_bytes += output_pages.saturating_mul(page_size);
        compacted.longest = compacted.longest.max(took);
        tracing::debug!(
            duration_ms = took.as_millis() as u64,
            input_runs,
            input_entries,
            output_entries,
            "LSM compaction done"
        );
        Ok(())
    }

    /// Make `levels` the state of the tree, on disk first and then in memory.
    /// `new_run`, with the id `new_id`, is written but not yet synced;
    /// `consumed` are the runs the new levels no longer name.
    ///
    /// On an error before the new manifest is in place the tree is unchanged
    /// and the new run's files are deleted. When the rename itself fails the
    /// tree is unchanged too, but the files stay and `new_id` is not used
    /// again, in case the manifest on disk names it after all. When only the
    /// sync of the rename fails, memory follows the manifest that is in place,
    /// and the error keeps the caller from deleting what the old one needs.
    fn commit(
        &mut self,
        levels: Vec<Level>,
        new_run: Option<Run>,
        consumed: &[u64],
        new_id: u64,
    ) -> Result<()> {
        // A merge has taken its id before the flushes that went on beside it.
        let next_run_id = self.next_run_id.max(new_id + 1);
        let staged = match &new_run {
            Some(_) if self.config.fsync => Run::sync_files(&self.active_dir, new_id),
            _ => Ok(()),
        }
        .and_then(|()| self.stage_manifest(&levels, next_run_id));
        if let Err(e) = staged {
            self.delete_run_files(new_id);
            return Err(e);
        }
        self.next_run_id = next_run_id;
        self.publish_manifest()?;

        self.levels = levels;
        let mut cache = self.cache.lock();
        #[cfg(test)]
        if let Some(barrier) = self
            .hold_compaction
            .as_ref()
            .filter(|_| !consumed.is_empty())
        {
            barrier.wait();
            barrier.wait();
        }
        for id in consumed {
            self.runs.remove(id);
            cache.invalidate_run(*id);
        }
        drop(cache);
        if let Some(run) = new_run {
            self.runs.insert(new_id, Arc::new(run));
        }
        self.sync_manifest()
    }

    /// Save the manifest (level structure + run IDs + next_run_id).
    fn save_manifest(&self) -> Result<()> {
        self.stage_manifest(&self.levels, self.next_run_id)?;
        self.publish_manifest()?;
        self.sync_manifest()
    }

    /// Write a manifest under its temporary name, durable before the rename.
    fn stage_manifest(&self, levels: &[Level], next_run_id: u64) -> Result<()> {
        use std::io::Write;
        let metadata = SnapshotMetadata {
            label: "manifest".to_string(),
            runs: levels
                .iter()
                .flat_map(|l| l.run_ids.iter().map(move |&id| (l.number, id)))
                .collect(),
            next_run_id,
        };
        let bytes = metadata.to_bytes()?;
        point(Step::ManifestWrite)?;
        let mut f = fs::File::create(self.db_path.join(MANIFEST_TMP_FILE))?;
        f.write_all(&bytes)?;
        if self.config.fsync {
            sync_file(&f)?;
        }
        Ok(())
    }

    /// Rename the staged manifest into place.
    fn publish_manifest(&self) -> Result<()> {
        point(Step::ManifestRename)?;
        fs::rename(
            self.db_path.join(MANIFEST_TMP_FILE),
            self.db_path.join(MANIFEST_FILE),
        )?;
        Ok(())
    }

    /// Make the rename durable, before the caller deletes anything the old
    /// manifest named.
    fn sync_manifest(&self) -> Result<()> {
        point(Step::ManifestDirSync)?;
        if self.config.fsync {
            sync_dir(&self.db_path)?;
        }
        Ok(())
    }
}

/// Delete the run files in `active_dir` whose id the manifest does not name.
///
/// Called at open, under the session lock, so no run is being written.
fn remove_orphan_runs(active_dir: &Path, named: &std::collections::HashSet<u64>) -> Result<()> {
    for entry in fs::read_dir(active_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(run_file_id) else {
            continue;
        };
        if !named.contains(&id) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// File handles a restore needs besides one for each run: the marker, the
/// listings of a wipe, a copy where no link is possible, the manifest.
const RESTORE_SPARE_HANDLES: usize = 8;

/// Validate the snapshot `name` without changing anything, and return its
/// metadata and its opened runs: it exists, every run file is present, every
/// run opens (page count, fence index, file length), and there are file handles
/// enough to hold all of them open and restore. A caller that wipes the store
/// after this must not run out part-way.
fn validate_snapshot(
    snapshots_dir: &Path,
    name: &str,
    page_size: usize,
) -> Result<(SnapshotMetadata, HashMap<u64, Run>)> {
    if !snapshots_dir.join(name).exists() {
        return Err(Error::SnapshotNotFound(name.to_string()));
    }
    let metadata = snapshot::load_snapshot_metadata(snapshots_dir, name)?;
    for &(_, run_id) in &metadata.runs {
        for file in snapshot::run_file_paths(&snapshots_dir.join(name), run_id) {
            if !file.exists() {
                return Err(Error::Manifest(format!(
                    "snapshot {name} is missing {}",
                    file.display()
                )));
            }
        }
    }
    let mut runs = HashMap::new();
    for &(_, run_id) in &metadata.runs {
        let run = Run::open(&snapshots_dir.join(name), run_id, page_size).map_err(|e| {
            Error::RunUnavailable {
                run_id,
                source: Box::new(e),
            }
        })?;
        runs.insert(run_id, run);
    }
    let metadata_file = snapshot::metadata_path(snapshots_dir, name);
    let _spare = (0..RESTORE_SPARE_HANDLES)
        .map(|_| fs::File::open(&metadata_file))
        .collect::<std::io::Result<Vec<_>>>()?;
    Ok((metadata, runs))
}

/// Load the manifest and reconstruct levels/runs. With no manifest the state is
/// empty only when the store has no run files; otherwise it fails with
/// [`Error::ManifestMissing`].
///
/// Fails with [`Error::RunUnavailable`] when a run the manifest names cannot be
/// opened. The last element is every run id the manifest names.
#[allow(clippy::type_complexity)]
fn load_manifest(
    db_path: &Path,
    active_dir: &Path,
    page_size: usize,
) -> Result<(
    Vec<Level>,
    u64,
    HashMap<u64, Arc<Run>>,
    std::collections::HashSet<u64>,
)> {
    let manifest_path = db_path.join(MANIFEST_FILE);

    if !manifest_path.try_exists()? {
        // A store writes its manifest when it is created, so a store with run
        // files and no manifest has lost it. Opening it as empty would answer
        // every read as absent, and `remove_orphan_runs` would then delete
        // every run as unnamed.
        let mut ids = std::collections::HashSet::new();
        // A listing that fails is an error: skipping it would count no runs
        // and open the store as empty. A directory that does not exist has none.
        match fs::read_dir(active_dir) {
            Ok(entries) => {
                for entry in entries {
                    if let Some(id) = entry?.file_name().to_str().and_then(run_file_id) {
                        ids.insert(id);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if !ids.is_empty() {
            return Err(Error::ManifestMissing {
                dir: db_path.display().to_string(),
                run_files: ids.len(),
            });
        }
        return Ok((
            Vec::new(),
            0,
            HashMap::new(),
            std::collections::HashSet::new(),
        ));
    }

    let bytes = fs::read(&manifest_path)?;
    let metadata = SnapshotMetadata::from_bytes(&bytes)
        .map_err(|e| Error::Manifest(format!("failed to load manifest: {e}")))?;

    let mut levels: Vec<Level> = Vec::new();
    let mut runs = HashMap::new();

    for &(level_num, run_id) in &metadata.runs {
        while levels.len() <= level_num {
            levels.push(Level::new(levels.len()));
        }
        levels[level_num].add_run(run_id);

        // A run the manifest names must open. Opening the tree without it
        // would answer reads as if its keys had never existed.
        let run = Run::open(active_dir, run_id, page_size).map_err(|e| Error::RunUnavailable {
            run_id,
            source: Box::new(e),
        })?;
        runs.insert(run_id, Arc::new(run));
    }

    let named: std::collections::HashSet<u64> = metadata.runs.iter().map(|&(_, id)| id).collect();
    Ok((levels, metadata.next_run_id, runs, named))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_tree() -> (tempfile::TempDir, LsmTree) {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 4096, // Small for testing flush behavior
            ..LsmConfig::default()
        };
        let tree = LsmTree::open(dir.path(), config).unwrap();
        (dir, tree)
    }

    /// Saving a snapshot writes the memtable, and the bytes of that are counted.
    #[test]
    fn a_snapshot_counts_the_bytes_it_writes() {
        let (_dir, mut tree) = temp_tree();
        let value = Value::from([7; 100]);
        for key in 0..20u8 {
            tree.insert(&Key::from([key]), &value).unwrap();
        }
        // Other tests may write at the same time.
        let before = crate::timing::run_bytes_moved();
        tree.save_snapshot("one", "label").unwrap();
        assert!(crate::timing::run_bytes_moved() - before >= 20 * 100);
    }

    #[test]
    fn test_basic_insert_get() {
        let (_dir, mut tree) = temp_tree();

        tree.insert(&Key::from([1, 2, 3]), &Value::from([10, 20, 30]))
            .unwrap();

        let result = tree.get(&Key::from([1, 2, 3])).unwrap();
        assert_eq!(result.unwrap().as_ref(), &[10, 20, 30]);

        // Key not found
        assert!(tree.get(&Key::from([4, 5, 6])).unwrap().is_none());
    }

    #[test]
    fn test_delete() {
        let (_dir, mut tree) = temp_tree();

        tree.insert(&Key::from([1]), &Value::from([10])).unwrap();
        assert!(tree.get(&Key::from([1])).unwrap().is_some());

        tree.delete(&Key::from([1])).unwrap();
        assert!(tree.get(&Key::from([1])).unwrap().is_none());
    }

    #[test]
    fn test_overwrite() {
        let (_dir, mut tree) = temp_tree();

        tree.insert(&Key::from([1]), &Value::from([10])).unwrap();
        tree.insert(&Key::from([1]), &Value::from([20])).unwrap();

        let result = tree.get(&Key::from([1])).unwrap().unwrap();
        assert_eq!(result.as_ref(), &[20]);
    }

    #[test]
    fn test_range_scan() {
        let (_dir, mut tree) = temp_tree();

        for i in 0u8..10 {
            tree.insert(&Key::from([i]), &Value::from([i * 10]))
                .unwrap();
        }

        let results: Vec<_> = tree
            .range(&Key::from([3]), &Key::from([7]))
            .unwrap()
            .collect();
        assert_eq!(results.len(), 5);
        assert_eq!(results[0].0.as_ref(), &[3]);
        assert_eq!(results[4].0.as_ref(), &[7]);
    }

    #[test]
    fn test_flush_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 1024, // Very small to force flushes
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        // Insert enough data to trigger a flush
        for i in 0u16..100 {
            let key = Key::from(i.to_be_bytes());
            let value = Value::from(vec![i as u8; 50]);
            tree.insert(&key, &value).unwrap();
        }

        // All entries should still be readable
        for i in 0u16..100 {
            let key = Key::from(i.to_be_bytes());
            let result = tree.get(&key).unwrap();
            assert!(result.is_some(), "key {i} not found");
        }
    }

    /// A restore must survive the next open: before the fix the
    /// manifest still named the deleted runs, so a reopen failed.
    #[test]
    fn test_restore_from_snapshot_is_durable_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().to_path_buf();
        let config = || LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        let (a, b, c) = (Key::from([1u8]), Key::from([2u8]), Key::from([3u8]));
        {
            let mut tree = LsmTree::open(&db_path, config()).unwrap();
            tree.insert(&a, &Value::from([10u8])).unwrap();
            tree.save_snapshot("ledger", "utxo tip=7").unwrap();
            // After the snapshot: one change flushed to a run, two only in
            // the memtable.
            tree.insert(&c, &Value::from([30u8])).unwrap();
            tree.flush().unwrap();
            tree.insert(&b, &Value::from([20u8])).unwrap();
            tree.delete(&a).unwrap();

            tree.restore_from_snapshot("ledger").unwrap();
            assert_eq!(tree.get(&a).unwrap().unwrap().as_ref(), &[10]);
            assert!(tree.get(&b).unwrap().is_none());
            assert!(tree.get(&c).unwrap().is_none());
            assert_eq!(tree.snapshot_label("ledger").unwrap(), "utxo tip=7");
            // Dropped without a flush: a crash right after the restore.
        }
        let mut tree = LsmTree::open(&db_path, config()).unwrap();
        assert_eq!(tree.get(&a).unwrap().unwrap().as_ref(), &[10]);
        assert!(
            tree.get(&b).unwrap().is_none(),
            "unflushed write survived the restore"
        );
        assert!(
            tree.get(&c).unwrap().is_none(),
            "old run survived the restore"
        );
        // A run written after the restore must not clobber a snapshot file.
        tree.insert(&b, &Value::from([21u8])).unwrap();
        tree.flush().unwrap();
        tree.restore_from_snapshot("ledger").unwrap();
        assert_eq!(tree.get(&a).unwrap().unwrap().as_ref(), &[10]);
        assert!(tree.get(&b).unwrap().is_none());
    }

    /// Copy a directory tree, to take a crash image of the store.
    fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).unwrap();
        for e in std::fs::read_dir(src).unwrap() {
            let e = e.unwrap();
            let to = dst.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy_dir(&e.path(), &to);
            } else {
                std::fs::copy(e.path(), &to).unwrap();
            }
        }
    }

    /// A restore that dies after any of its steps must still complete on the
    /// next open and restore, and leave a tree that takes new writes.
    #[test]
    fn test_restore_survives_a_crash_at_each_step() {
        let config = || LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        let (a, b, c) = (Key::from([1u8]), Key::from([2u8]), Key::from([3u8]));
        let base = tempfile::tempdir().unwrap();
        let db = base.path().join("db");
        {
            let mut tree = LsmTree::open(&db, config()).unwrap();
            tree.insert(&a, &Value::from([10u8])).unwrap();
            tree.save_snapshot("ledger", "utxo tip=7").unwrap();
            tree.insert(&c, &Value::from([30u8])).unwrap();
            tree.flush().unwrap();
            tree.insert(&b, &Value::from([20u8])).unwrap();
            tree.delete(&a).unwrap();
            tree.flush().unwrap();
        }
        let state = |t: &LsmTree| {
            (
                t.get(&a).unwrap().map(|v| v.as_ref().to_vec()),
                t.get(&b).unwrap().map(|v| v.as_ref().to_vec()),
                t.get(&c).unwrap().map(|v| v.as_ref().to_vec()),
            )
        };
        let snap = (Some(vec![10u8]), None, None);
        let finish = |dir: &std::path::Path, label: &str| {
            let mut t = LsmTree::open(dir, config()).unwrap();
            t.restore_from_snapshot("ledger").unwrap();
            assert_eq!(state(&t), snap, "{label}: restore completes");
            drop(t);
            let mut t = LsmTree::open(dir, config()).unwrap();
            assert_eq!(state(&t), snap, "{label}: durable");
            // New writes after the completed restore must not collide.
            t.insert(&b, &Value::from([21u8])).unwrap();
            t.flush().unwrap();
            drop(t);
            let t = LsmTree::open(dir, config()).unwrap();
            assert_eq!(
                state(&t),
                (Some(vec![10u8]), Some(vec![21u8]), None),
                "{label}: writable"
            );
        };

        // Crash 1: snapshot runs linked into active/, manifest untouched.
        let d1 = base.path().join("d1");
        copy_dir(&db, &d1);
        snapshot::link_snapshot_runs_replacing(
            &snapshot::snapshot_dir(&d1),
            &d1.join("active"),
            "ledger",
        )
        .unwrap();
        finish(&d1, "crash after link");

        // Crash 2: manifest saved, old-only run files not yet deleted.
        let d2 = base.path().join("d2");
        copy_dir(&db, &d2);
        let keep = base.path().join("old-active");
        copy_dir(&d2.join("active"), &keep);
        {
            let mut t = LsmTree::open(&d2, config()).unwrap();
            t.restore_from_snapshot("ledger").unwrap();
        }
        for e in std::fs::read_dir(&keep).unwrap() {
            let e = e.unwrap();
            let to = d2.join("active").join(e.file_name());
            if !to.exists() {
                std::fs::copy(e.path(), &to).unwrap();
            }
        }
        finish(&d2, "crash before old-run deletion");
    }

    /// Every key of `batches` batches of 20 keys reads back with its value.
    fn assert_all_keys_present(tree: &LsmTree, batches: u8, label: &str) {
        for b in 0..batches {
            for i in 0u8..20 {
                let key = Key::from([b, i]);
                let got = tree.get(&key).unwrap();
                assert_eq!(
                    got.as_ref().map(|v| v.as_ref().to_vec()),
                    Some(vec![b; 30]),
                    "{label}: key [{b}, {i}] lost"
                );
            }
        }
    }

    /// Insert `[b, 0..20) -> [b; 30]` and flush, for each `b` in `batches`.
    fn flush_batches(tree: &mut LsmTree, batches: std::ops::Range<u8>) {
        for b in batches {
            for i in 0u8..20 {
                tree.insert(&Key::from([b, i]), &Value::from(vec![b; 30]))
                    .unwrap();
            }
            tree.flush().unwrap();
        }
    }

    fn quiet_config() -> LsmConfig {
        LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        }
    }

    /// Flush, snapshot, compact (which consumes the snapshot-time runs'
    /// files and renumbers), `open_snapshot`, then a PLAIN `open`: the plain
    /// open reads exactly the snapshot's state. Before the fix `open_snapshot`
    /// wrote no manifest, so the plain open read the manifest of the compacted
    /// state, failed to open the runs that `open_snapshot` had deleted, logged
    /// it, and came up with zero runs and zero keys.
    #[test]
    fn test_plain_open_after_open_snapshot_sees_exactly_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..1);
            tree.save_snapshot("snap", "label").unwrap();
            // Enough further flushes to trigger compaction, which deletes
            // the runs the snapshot holds from `active/`.
            let more = tree.config.size_ratio as u8;
            flush_batches(&mut tree, 1..1 + more);
            // The last write belongs to the replaced state too.
            tree.insert(&Key::from([200, 0]), &Value::from([1]))
                .unwrap();
            tree.flush().unwrap();
        }
        {
            let tree = LsmTree::open_snapshot(&db, "snap").unwrap();
            assert_all_keys_present(&tree, 1, "open_snapshot");
        }
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert!(
            !tree.runs.is_empty(),
            "the plain open must name the snapshot's runs"
        );
        assert_all_keys_present(&tree, 1, "plain open after open_snapshot");
        assert_eq!(
            tree.get(&Key::from([1, 0])).unwrap(),
            None,
            "a key written after the snapshot is not in the snapshot's state"
        );
        assert_eq!(
            tree.get(&Key::from([200, 0])).unwrap(),
            None,
            "the last write of the replaced state is gone"
        );
    }

    /// The manifest `open_snapshot` saves names exactly the restored runs.
    #[test]
    fn test_open_snapshot_manifest_names_exactly_the_restored_runs() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..2);
            tree.save_snapshot("snap", "label").unwrap();
            flush_batches(&mut tree, 2..3);
        }
        let restored: std::collections::BTreeSet<u64> = {
            let tree = LsmTree::open_snapshot(&db, "snap").unwrap();
            tree.runs.keys().copied().collect()
        };
        let bytes = fs::read(db.join(MANIFEST_FILE)).unwrap();
        let manifest = SnapshotMetadata::from_bytes(&bytes).unwrap();
        let named: std::collections::BTreeSet<u64> =
            manifest.runs.iter().map(|&(_, id)| id).collect();
        assert_eq!(named, restored);
        assert!(!named.is_empty());
    }

    /// A manifest-named run that is gone is a typed error, never a tree that
    /// opens without it. Before the fix the run was skipped with a log line
    /// and every key in it read as absent.
    #[test]
    fn test_open_with_a_missing_named_run_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let id = {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..2);
            *tree.runs.keys().next().unwrap()
        };
        let victim: Vec<PathBuf> = fs::read_dir(db.join("active"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| run_file_id(p.file_name().unwrap().to_str().unwrap()) == Some(id))
            .collect();
        assert!(!victim.is_empty());
        for p in &victim {
            fs::remove_file(p).unwrap();
        }
        match LsmTree::open(&db, quiet_config()) {
            Err(Error::RunUnavailable { run_id, .. }) => assert_eq!(run_id, id),
            Err(e) => panic!("wrong error: {e}"),
            Ok(_) => panic!("opened a tree whose named run {id} is missing"),
        }
    }

    /// Every file under `dir` with its bytes, by relative path (directories
    /// by their own entry), to compare two states of a store exactly.
    fn dir_image(dir: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn walk(
            root: &Path,
            dir: &Path,
            out: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
        ) {
            for e in fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let rel = e.path().strip_prefix(root).unwrap().to_path_buf();
                if e.file_type().unwrap().is_dir() {
                    out.insert(rel, None);
                    walk(root, &e.path(), out);
                } else {
                    out.insert(rel, Some(fs::read(e.path()).unwrap()));
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    /// A store with runs and no `MANIFEST` is damage, not a new store. It fails
    /// with the typed error and every run file is still on disk; before, it
    /// opened empty and `remove_orphan_runs` deleted all of them. The test
    /// damages a COPY, and the original still opens.
    #[test]
    fn test_open_with_a_deleted_manifest_is_a_typed_error_and_deletes_nothing() {
        let base = tempfile::tempdir().unwrap();
        let db = base.path().join("db");
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..3);
        }
        let copy = base.path().join("copy");
        copy_dir(&db, &copy);
        fs::remove_file(copy.join(MANIFEST_FILE)).unwrap();
        let before = dir_image(&copy);
        assert!(
            before.keys().any(|p| p.starts_with("active")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(run_file_id)
                    .is_some()),
            "control: the copy has run files"
        );

        match LsmTree::open(&copy, quiet_config()) {
            Err(Error::ManifestMissing { run_files, .. }) => assert_eq!(run_files, 3),
            Err(e) => panic!("wrong error: {e}"),
            Ok(_) => panic!("opened a store with runs and no manifest as an empty one"),
        }
        // The refusal changed nothing but the lock file, which `open` creates.
        let mut after = dir_image(&copy);
        after.remove(Path::new("lock"));
        let mut before = before;
        before.remove(Path::new("lock"));
        assert_eq!(
            before, after,
            "no run file was deleted, nothing was written"
        );

        // The undamaged original is unaffected.
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert_all_keys_present(&tree, 3, "the original");
    }

    /// The same damaged copy is repaired by restoring a snapshot: the
    /// restore does not need the manifest it replaces.
    #[test]
    fn test_a_snapshot_restore_repairs_a_store_whose_manifest_is_gone() {
        let base = tempfile::tempdir().unwrap();
        let db = base.path().join("db");
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..3);
            tree.save_snapshot("snap", "label").unwrap();
        }
        let copy = base.path().join("copy");
        copy_dir(&db, &copy);
        fs::remove_file(copy.join(MANIFEST_FILE)).unwrap();
        assert!(matches!(
            LsmTree::open(&copy, quiet_config()),
            Err(Error::ManifestMissing { .. })
        ));
        drop(LsmTree::open_snapshot(&copy, "snap").unwrap());
        let tree = LsmTree::open(&copy, quiet_config()).unwrap();
        assert_all_keys_present(&tree, 3, "the repaired copy");
    }

    /// A new store, or one that never flushed, has no run files: it opens, and
    /// writes its manifest so that losing it later is recognisable. A store
    /// from before the manifest was written at creation, with no runs, gets one
    /// too.
    #[test]
    fn test_a_store_without_runs_opens_and_gets_a_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            tree.insert(&Key::from([1u8]), &Value::from(vec![1u8]))
                .unwrap();
        }
        assert!(db.join(MANIFEST_FILE).exists(), "created with a manifest");
        fs::remove_file(db.join(MANIFEST_FILE)).unwrap();
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert!(db.join(MANIFEST_FILE).exists(), "legacy store: rewritten");
        assert!(
            tree.get(&Key::from([1u8])).unwrap().is_none(),
            "a write that was never flushed is not kept"
        );
    }

    /// The first flush of a new store dies after writing its run and before
    /// saving a manifest. The store never had a manifest on disk before that
    /// flush if it is not written at creation, and the reopen would refuse it
    /// as damaged: a false halt. With the manifest written at creation the reopen
    /// sweeps the unnamed run, and the store is empty as before the flush.
    #[test]
    fn test_a_crash_in_the_first_flush_reopens_as_an_empty_store() {
        let base = tempfile::tempdir().unwrap();
        let db = base.path().join("db");
        let image = base.path().join("image");
        let config = || LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        {
            let mut tree = LsmTree::open(&db, config()).unwrap();
            for i in 0u8..20 {
                tree.insert(&Key::from([0u8, i]), &Value::from(vec![0u8; 30]))
                    .unwrap();
            }
            tree.crash_at = Some(CrashPoint::FlushBeforeManifest);
            assert!(tree.flush().is_err(), "the crash must fire");
            copy_dir(&db, &image);
        }
        assert!(
            fs::read_dir(image.join("active"))
                .unwrap()
                .any(|e| run_file_id(e.unwrap().file_name().to_str().unwrap()).is_some()),
            "control: the crash left a run no manifest names"
        );
        let tree = LsmTree::open(&image, config()).expect("a first-flush crash is not damage");
        assert!(full_state(&tree).unwrap().is_empty());
        assert_no_stray_run(&tree, "after a crash in the first flush");
    }

    /// A read-only open of a store that has no lock file creates no lock file
    /// and writes nothing: the directory is byte-identical, lock file absent.
    #[test]
    fn test_open_snapshot_read_only_without_a_lock_file_takes_and_creates_none() {
        let base = tempfile::tempdir().unwrap();
        let db = base.path().join("db");
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..2);
            tree.save_snapshot("snap", "label").unwrap();
        }
        fs::remove_file(db.join("lock")).unwrap();
        let before = dir_image(&db);
        let tree = LsmTree::open_snapshot_read_only(&db, "snap").unwrap();
        assert!(tree._lock.is_none(), "no lock file: no lock is held");
        assert_all_keys_present(&tree, 2, "the snapshot");
        drop(tree);
        assert!(!db.join("lock").exists(), "no lock file was created");
        assert_eq!(before, dir_image(&db), "nothing was written");
    }

    /// `open_snapshot_read_only` reads the snapshot's keys and leaves the store
    /// directory byte-identical, though the live state differs from the
    /// snapshot's (which `open_snapshot` would replace). Every write fails.
    #[test]
    fn test_open_snapshot_read_only_reads_and_changes_nothing() {
        let base = tempfile::tempdir().unwrap();
        let db = base.path().join("db");
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..2);
            tree.save_snapshot("snap", "label").unwrap();
            // Live state moves on past the snapshot, in runs and in the memtable.
            flush_batches(&mut tree, 2..4);
            tree.insert(&Key::from([9u8, 9]), &Value::from(vec![9u8]))
                .unwrap();
        }
        let before = dir_image(&db);

        let mut tree = LsmTree::open_snapshot_read_only(&db, "snap").unwrap();
        assert_all_keys_present(&tree, 2, "the snapshot");
        assert!(
            tree.get(&Key::from([3u8, 0])).unwrap().is_none(),
            "the live state past the snapshot is not read"
        );
        assert!(matches!(
            tree.insert(&Key::from([0u8]), &Value::from(vec![0u8])),
            Err(Error::ReadOnly)
        ));
        assert!(matches!(
            tree.delete(&Key::from([0u8])),
            Err(Error::ReadOnly)
        ));
        assert!(matches!(tree.flush(), Err(Error::ReadOnly)));
        assert!(matches!(tree.save_snapshot("x", "y"), Err(Error::ReadOnly)));
        assert!(matches!(
            tree.restore_from_snapshot("snap"),
            Err(Error::ReadOnly)
        ));
        drop(tree);

        assert_eq!(before, dir_image(&db), "the store is byte-identical");

        // Unknown name, and a store directory that does not exist: refused, and
        // nothing is created.
        assert!(matches!(
            LsmTree::open_snapshot_read_only(&db, "nope"),
            Err(Error::SnapshotNotFound(_))
        ));
        let absent = base.path().join("absent");
        assert!(LsmTree::open_snapshot_read_only(&absent, "snap").is_err());
        assert!(!absent.exists(), "a read-only open creates no directory");
        assert_eq!(before, dir_image(&db));
    }

    /// A store a live session holds is refused by the read-only open, as by
    /// `open`.
    #[test]
    fn test_open_snapshot_read_only_refuses_a_held_store() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let mut held = LsmTree::open(&db, quiet_config()).unwrap();
        flush_batches(&mut held, 0..1);
        held.save_snapshot("snap", "label").unwrap();
        assert!(matches!(
            LsmTree::open_snapshot_read_only(&db, "snap"),
            Err(Error::DatabaseLocked(_))
        ));
    }

    /// A named run whose file is corrupt is the same typed error.
    #[test]
    fn test_open_with_a_corrupt_named_run_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let id = {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..1);
            *tree.runs.keys().next().unwrap()
        };
        for e in fs::read_dir(db.join("active")).unwrap() {
            let p = e.unwrap().path();
            if run_file_id(p.file_name().unwrap().to_str().unwrap()) == Some(id) {
                fs::write(&p, b"garbage").unwrap();
            }
        }
        assert!(matches!(
            LsmTree::open(&db, quiet_config()),
            Err(Error::RunUnavailable { run_id, .. }) if run_id == id
        ));
    }

    /// An open that runs out of file handles says so, though the run it could
    /// not open is `RunUnavailable` too, and the store opens once there are
    /// enough. The limit is set in a process of its own.
    #[cfg(unix)]
    #[test]
    fn test_open_without_enough_file_handles_is_not_damage() {
        const STORE: &str = "DUGITE_LSM_TEST_FEW_HANDLES";
        const RUNS: u8 = 40;
        if let Some(db) = std::env::var_os(STORE) {
            let Err(e) = LsmTree::open(db, quiet_config()) else {
                panic!("opened {RUNS} runs with 30 handles");
            };
            assert!(matches!(e, Error::RunUnavailable { .. }), "{e}");
            assert!(e.is_out_of_file_handles(), "{e}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let config = LsmConfig {
            size_ratio: usize::MAX, // never compacts
            ..quiet_config()
        };
        let mut tree = LsmTree::open(&db, config).unwrap();
        flush_batches(&mut tree, 0..RUNS);
        assert_eq!(tree.runs.len(), usize::from(RUNS));
        drop(tree);

        run_with_handles(
            30,
            "test_open_without_enough_file_handles_is_not_damage",
            (STORE, &db),
        );
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert_eq!(tree.runs.len(), usize::from(RUNS));
    }

    /// Run the test `name` of this module in a process of its own that may
    /// have `limit` files open, and return what it printed.
    #[cfg(unix)]
    fn run_with_handles(limit: usize, name: &str, env: (&str, &Path)) -> String {
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("ulimit -n {limit} && exec \"$0\" \"$@\""))
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg(format!("tree::tests::{name}"))
            .env(env.0, env.1)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&child.stdout).into_owned();
        let err = String::from_utf8_lossy(&child.stderr);
        assert!(child.status.success(), "limit {limit}: {out}{err}");
        assert!(out.contains("1 passed"), "limit {limit}: {out}{err}");
        out
    }

    /// `open_snapshot` wipes the store, so it must not run out of file handles
    /// after that. Whatever the limit, it restores the snapshot or leaves every
    /// file as it was.
    #[cfg(unix)]
    #[test]
    fn test_a_restore_without_enough_file_handles_changes_nothing() {
        const STORE: &str = "DUGITE_LSM_TEST_RESTORE_FEW_HANDLES";
        const RUNS: u8 = 30;
        if let Some(db) = std::env::var_os(STORE) {
            match LsmTree::open_snapshot(db, "s") {
                Ok(_) => println!("RESTORED"),
                Err(e) => {
                    assert!(e.is_out_of_file_handles(), "{e}");
                    println!("REFUSED");
                }
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let config = LsmConfig {
            size_ratio: usize::MAX, // never compacts
            ..quiet_config()
        };
        let mut tree = LsmTree::open(&db, config).unwrap();
        flush_batches(&mut tree, 0..RUNS);
        tree.save_snapshot("s", "label").unwrap();
        flush_batches(&mut tree, RUNS..RUNS + 1);
        drop(tree);
        let image = || {
            let mut files = dir_image(&db);
            files.remove(Path::new("lock"));
            files
        };

        let before = image();
        let mut refused = 0;
        for limit in 25.. {
            let out = run_with_handles(
                limit,
                "test_a_restore_without_enough_file_handles_changes_nothing",
                (STORE, &db),
            );
            if out.contains("RESTORED") {
                break;
            }
            assert!(out.contains("REFUSED"), "limit {limit}: {out}");
            assert!(image() == before, "limit {limit}: the store was changed");
            refused += 1;
        }
        assert!(refused > 10, "control: only {refused} limits were too low");
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert_eq!(tree.runs.len(), usize::from(RUNS));
    }

    /// An in-place restore has the old runs and the snapshot's open together.
    /// When there are not enough file handles for both it says so, and the next
    /// process completes it.
    #[cfg(unix)]
    #[test]
    fn test_an_in_place_restore_without_enough_file_handles_can_be_repeated() {
        const STORE: &str = "DUGITE_LSM_TEST_IN_PLACE_FEW_HANDLES";
        const RUNS: u8 = 30;
        if let Some(db) = std::env::var_os(STORE) {
            let mut tree = LsmTree::open(db, quiet_config()).expect("enough for the runs alone");
            let e = tree.restore_from_snapshot("s").unwrap_err();
            assert!(e.is_out_of_file_handles(), "{e}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let config = LsmConfig {
            size_ratio: usize::MAX, // never compacts
            ..quiet_config()
        };
        let mut tree = LsmTree::open(&db, config).unwrap();
        flush_batches(&mut tree, 0..RUNS);
        tree.save_snapshot("s", "label").unwrap();
        flush_batches(&mut tree, RUNS..RUNS + 1);
        drop(tree);
        run_with_handles(
            usize::from(RUNS) + 25,
            "test_an_in_place_restore_without_enough_file_handles_can_be_repeated",
            (STORE, &db),
        );
        let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
        tree.restore_from_snapshot("s").unwrap();
        assert_eq!(tree.runs.len(), usize::from(RUNS));
        for b in 0..=RUNS {
            let found = tree.get(&Key::from([b, 0])).unwrap();
            assert_eq!(found.is_some(), b < RUNS, "batch {b}");
        }
    }

    type State = std::collections::BTreeMap<Vec<u8>, Vec<u8>>;

    /// Every live entry of `tree`, through the real range scan.
    fn full_state(tree: &LsmTree) -> Result<State> {
        let it = tree.range(&Key::new(vec![]), &Key::new(vec![0xff; 16]))?;
        Ok(it
            .map(|(k, v)| (k.as_ref().to_vec(), v.as_ref().to_vec()))
            .collect())
    }

    /// A store with snapshot "snap" holding batch 0, then compacted past it,
    /// then one more write. Returns `(db, old state, snapshot state)`; the tree
    /// is closed.
    fn snapshot_scenario(base: &Path) -> (PathBuf, State, State) {
        let db = base.join("db");
        let (old, snap);
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..1);
            snap = full_state(&tree).unwrap();
            tree.save_snapshot("snap", "label").unwrap();
            let more = tree.config.size_ratio as u8;
            flush_batches(&mut tree, 1..1 + more);
            tree.insert(&Key::from([200, 0]), &Value::from([1]))
                .unwrap();
            tree.flush().unwrap();
            old = full_state(&tree).unwrap();
        }
        assert_ne!(old, snap);
        (db, old, snap)
    }

    fn arm(point: Option<SnapCrash>) {
        SNAP_CRASH.with(|c| c.set(point));
    }

    /// A crash at each step of `open_snapshot`: the next plain open either
    /// is a typed error or is exactly the old state or exactly the
    /// snapshot's, never a mix, and a repeated `open_snapshot` completes it.
    fn crash_matrix(scenario: fn(&Path) -> (PathBuf, State, State)) {
        for point in [
            SnapCrash::AfterLock,
            SnapCrash::AfterMarker,
            SnapCrash::MidWipe,
            SnapCrash::AfterRestore,
            SnapCrash::AfterManifest,
        ] {
            let base = tempfile::tempdir().unwrap();
            let (db, old, snap) = scenario(base.path());
            arm(Some(point));
            assert!(LsmTree::open_snapshot(&db, "snap").is_err(), "{point:?}");
            arm(None);
            match LsmTree::open(&db, quiet_config()) {
                Err(Error::RestoreInProgress) => {
                    assert_ne!(
                        point,
                        SnapCrash::AfterLock,
                        "{point:?}: nothing was touched"
                    )
                }
                Err(e) => panic!("{point:?}: untyped or wrong error: {e}"),
                Ok(tree) => {
                    let got = full_state(&tree).unwrap();
                    assert!(
                        got == old || got == snap,
                        "{point:?}: a mix of both states ({} keys)",
                        got.len()
                    );
                    assert_eq!(point, SnapCrash::AfterLock, "{point:?}: opened mid-restore");
                    assert_eq!(got, old, "{point:?}");
                }
            }
            drop(LsmTree::open_snapshot(&db, "snap").unwrap());
            let tree = LsmTree::open(&db, quiet_config()).unwrap();
            assert_eq!(full_state(&tree).unwrap(), snap, "{point:?}: not completed");
        }
    }

    #[test]
    fn test_open_snapshot_crash_at_each_step_never_mixes_states() {
        crash_matrix(snapshot_scenario);
    }

    /// The old state's runs are a subset of the snapshot's (old {0},
    /// snapshot {0, 1}): the old manifest names only files that a half-finished
    /// restore has too, so a plain open would delete the extra restored run as an
    /// orphan.
    #[test]
    fn test_open_snapshot_crash_matrix_with_old_runs_a_subset_of_the_snapshots() {
        crash_matrix(subset_scenario);
    }

    /// Old manifest {0}; snapshot "snap" {0, 1}. Returns
    /// `(db, old state, snapshot state)`.
    fn subset_scenario(base: &Path) -> (PathBuf, State, State) {
        let db = base.join("db");
        let snap;
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_batches(&mut tree, 0..2);
            snap = full_state(&tree).unwrap();
            tree.save_snapshot("snap", "label").unwrap();
        }
        // Make the live manifest name only run 0.
        let bytes = fs::read(db.join(MANIFEST_FILE)).unwrap();
        let mut manifest = SnapshotMetadata::from_bytes(&bytes).unwrap();
        manifest.runs.retain(|&(_, id)| id == 0);
        assert_eq!(manifest.runs.len(), 1);
        fs::write(db.join(MANIFEST_FILE), manifest.to_bytes().unwrap()).unwrap();
        let old = full_state(&LsmTree::open(&db, quiet_config()).unwrap()).unwrap();
        assert_ne!(old, snap);
        (db, old, snap)
    }

    /// A subdirectory in `active/` does not stop a restore.
    #[test]
    fn test_open_snapshot_tolerates_a_subdirectory_in_active() {
        let base = tempfile::tempdir().unwrap();
        let (db, _old, snap) = snapshot_scenario(base.path());
        let sub = db.join("active").join("stray");
        fs::create_dir_all(sub.join("nested")).unwrap();
        fs::write(sub.join("nested").join("f"), b"x").unwrap();
        drop(LsmTree::open_snapshot(&db, "snap").unwrap());
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert_eq!(full_state(&tree).unwrap(), snap);
    }

    /// A snapshot run that no longer opens is refused while the old state is
    /// still intact.
    #[test]
    fn test_open_snapshot_refuses_a_corrupt_snapshot_run_and_keeps_the_old_state() {
        let base = tempfile::tempdir().unwrap();
        let (db, old, _snap) = snapshot_scenario(base.path());
        let snap_dir = snapshot::snapshot_dir(&db).join("snap");
        let data = fs::read_dir(&snap_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "data"))
            .expect("the snapshot holds a run");
        truncate(&data, 0);
        assert!(LsmTree::open_snapshot(&db, "snap").is_err());
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert_eq!(full_state(&tree).unwrap(), old);
    }

    /// An unknown snapshot name changes nothing.
    #[test]
    fn test_open_snapshot_of_an_unknown_name_touches_nothing() {
        let base = tempfile::tempdir().unwrap();
        let (db, old, _snap) = snapshot_scenario(base.path());
        assert!(matches!(
            LsmTree::open_snapshot(&db, "nope"),
            Err(Error::SnapshotNotFound(_))
        ));
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert_eq!(full_state(&tree).unwrap(), old);
    }

    /// `next_run_id` never moves back: a snapshot older than the store would
    /// otherwise hand out an id the replaced state's runs used, and a crash
    /// could then pair a reused id with the wrong file.
    #[test]
    fn test_open_snapshot_never_moves_next_run_id_back() {
        let base = tempfile::tempdir().unwrap();
        let (db, _old, _snap) = snapshot_scenario(base.path());
        let before = {
            let bytes = fs::read(db.join(MANIFEST_FILE)).unwrap();
            SnapshotMetadata::from_bytes(&bytes).unwrap().next_run_id
        };
        let tree = LsmTree::open_snapshot(&db, "snap").unwrap();
        assert!(
            tree.next_run_id >= before,
            "next_run_id went back from {before} to {}",
            tree.next_run_id
        );
    }

    /// Insert enough to make a run of several pages and flush it.
    fn flush_multi_page(tree: &mut LsmTree) {
        for i in 0u16..3000 {
            tree.insert(&Key::from(i.to_be_bytes()), &Value::from(vec![7u8; 100]))
                .unwrap();
        }
        tree.flush().unwrap();
    }

    fn data_file_of(db: &Path, tree: &LsmTree) -> PathBuf {
        let id = *tree.runs.keys().next().unwrap();
        db.join("active").join(format!("run-{id:06}.data"))
    }

    fn truncate(path: &Path, to: u64) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_len(to).unwrap();
    }

    /// A data file cut at a page boundary, or to nothing, is a named run that
    /// cannot be opened, not a smaller run.
    #[test]
    fn test_open_with_a_truncated_named_run_is_a_typed_error() {
        for cut in [None, Some(0u64)] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("db");
            let (path, len) = {
                let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
                flush_multi_page(&mut tree);
                let path = data_file_of(&db, &tree);
                (path.clone(), fs::metadata(&path).unwrap().len())
            };
            let page = quiet_config().page_size as u64;
            assert!(len > page, "the run must span several pages");
            truncate(&path, cut.unwrap_or(len - page));
            assert!(
                matches!(
                    LsmTree::open(&db, quiet_config()),
                    Err(Error::RunUnavailable { .. })
                ),
                "cut {cut:?}"
            );
        }
    }

    /// Nor is a data file with more pages than its index names a larger run. Every
    /// page in it is good, and all that the index names is there: only the number
    /// of pages tells.
    #[test]
    fn test_open_with_a_page_the_index_does_not_name_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let path = {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_multi_page(&mut tree);
            // Links the run: what is appended below is in both.
            tree.save_snapshot("s", "").unwrap();
            data_file_of(&db, &tree)
        };
        let good = fs::read(&path).unwrap();
        let page = quiet_config().page_size;
        assert_eq!(good.len() % page, 0, "whole pages");
        let pages = good.len() / page;
        let last = &good[good.len() - page..];
        fs::write(&path, [&good[..], last].concat()).unwrap();

        let opened = [
            LsmTree::open(&db, quiet_config()),
            LsmTree::open_snapshot_read_only(&db, "s"),
            LsmTree::open_snapshot(&db, "s"),
        ];
        for (how, opened) in opened.into_iter().enumerate() {
            let Err(Error::RunUnavailable { source, .. }) = opened else {
                panic!("way {how}: opened, or another error");
            };
            let says = format!("holds {} pages, the fence index names {pages}", pages + 1);
            assert!(source.to_string().contains(&says), "way {how}: {source}");
        }
        fs::write(&path, good).unwrap();
        assert_eq!(LsmTree::open(&db, quiet_config()).unwrap().runs.len(), 1);
    }

    /// A bad checksum on any page of a run is found when the store is opened, and
    /// a snapshot with such a run is refused.
    #[test]
    fn test_open_checks_every_page_of_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let path = {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            flush_multi_page(&mut tree);
            // Links the run: what is damaged below is damaged in both.
            tree.save_snapshot("s", "").unwrap();
            data_file_of(&db, &tree)
        };
        let good = fs::read(&path).unwrap();
        let page = quiet_config().page_size;
        let pages = good.len() / page;
        assert!(pages > 2, "{pages} pages");
        for n in 0..pages {
            let mut bad = good.clone();
            bad[n * page + 100] ^= 1;
            fs::write(&path, bad).unwrap();
            let opened = [
                LsmTree::open(&db, quiet_config()),
                LsmTree::open_snapshot_read_only(&db, "s"),
                LsmTree::open_snapshot(&db, "s"),
            ];
            for (how, opened) in opened.into_iter().enumerate() {
                let Err(Error::RunUnavailable { source, .. }) = opened else {
                    panic!("page {n}, way {how}: opened, or another error");
                };
                assert!(
                    matches!(*source, Error::ChecksumMismatch { .. }),
                    "{source}"
                );
            }
        }
        fs::write(&path, good).unwrap();
        assert_eq!(LsmTree::open(&db, quiet_config()).unwrap().runs.len(), 1);
    }

    /// A store of one run with a small page and one of two page sizes, and the
    /// snapshot "s" of it. A file of the run is the same file in both.
    fn a_store_to_damage(base: &Path) -> (PathBuf, u64) {
        let db = base.join("db");
        let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
        for i in 0u8..20 {
            tree.insert(&Key::from([i]), &Value::from([i])).unwrap();
        }
        let large = vec![7u8; quiet_config().page_size + 100];
        tree.insert(&Key::from([200]), &Value::from(large)).unwrap();
        tree.save_snapshot("s", "label").unwrap();
        (db, *tree.runs.keys().next().unwrap())
    }

    /// No way to open the store takes the damage for good.
    fn assert_damage_is_found(db: &Path, ways: &[&str], label: &str) {
        for way in ways {
            let opened = match *way {
                "store" => LsmTree::open(db, quiet_config()),
                "snapshot" => LsmTree::open_snapshot(db, "s"),
                _ => LsmTree::open_snapshot_read_only(db, "s"),
            };
            let Err(e) = opened else {
                panic!("{label}: opened as {way}");
            };
            assert!(
                matches!(
                    e,
                    Error::RunUnavailable { .. } | Error::Manifest(_) | Error::FileDamaged { .. }
                ),
                "{label}, {way}: {e:?}"
            );
        }
    }

    /// One changed byte in a file of a run, a cut, or a missing file is found when
    /// the store is opened, and when its snapshot is.
    #[test]
    fn test_open_finds_damage_in_every_file_of_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let (db, id) = a_store_to_damage(dir.path());
        let all = ["store", "snapshot", "read only"];
        let live = crate::run::run_file_paths(&db.join("active"), id);
        let linked = crate::run::run_file_paths(&db.join("snapshots").join("s"), id);
        for (file, link) in live.iter().zip(&linked) {
            let name = file.extension().unwrap().to_str().unwrap();
            let good = fs::read(file).unwrap();
            let places: Vec<usize> = if name == "data" {
                let page = quiet_config().page_size;
                assert_eq!(good.len(), 3 * page, "control: one page, one of two");
                assert_eq!(good[good.len() - 1], 0, "control: it ends in padding");
                // The header, an entry, the padding, and the same in the last page.
                let mut places: Vec<usize> = (0..14).collect();
                places.extend([page - 1, page, page + 1, page + 50]);
                places.extend([2 * page + 50, good.len() - 1]);
                places
            } else {
                (0..good.len()).collect()
            };
            assert!(!places.is_empty());
            for at in places {
                let mut bad = good.clone();
                bad[at] ^= 1;
                // In place: the link sees it too.
                fs::write(file, bad).unwrap();
                assert_damage_is_found(&db, &all, &format!("{name}, byte {at}"));
            }
            for len in [good.len() - 1, good.len() / 2, 0] {
                fs::write(file, &good[..len]).unwrap();
                assert_damage_is_found(&db, &all, &format!("{name}, cut to {len}"));
            }
            fs::remove_file(file).unwrap();
            assert_damage_is_found(&db, &["store"], &format!("{name}, gone"));
            fs::remove_file(link).unwrap();
            assert_damage_is_found(&db, &all[1..], &format!("{name}, link gone"));
            fs::write(file, &good).unwrap();
            fs::hard_link(file, link).unwrap();
        }
        // Control: with every file as it was, all three open.
        assert_eq!(
            contents(&LsmTree::open(&db, quiet_config()).unwrap()).len(),
            21
        );
        drop(LsmTree::open_snapshot_read_only(&db, "s").unwrap());
        drop(LsmTree::open_snapshot(&db, "s").unwrap());
    }

    /// What the checksums are for: a bloom filter of zeros is well formed, and
    /// under checksums of its own the store opens and denies a key it holds.
    #[test]
    fn test_a_zeroed_bloom_filter_would_hide_every_key() {
        let dir = tempfile::tempdir().unwrap();
        let (db, id) = a_store_to_damage(dir.path());
        let active = db.join("active");
        let bloom = crate::run::run_bloom_path(&active, id);
        let len = fs::metadata(&bloom).unwrap().len() as usize;
        fs::write(&bloom, vec![0; len]).unwrap();
        assert_damage_is_found(&db, &["store", "snapshot", "read only"], "zeros");
        crate::run::rewrite_checksums(&active, id);
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        // Not `contents`: it looks up every key it scans, and fails here.
        let scan = tree.range(&Key::from([0]), &Key::from([200])).unwrap();
        let hidden = scan.filter(|(k, _)| tree.get(k).unwrap().is_none());
        assert_eq!(hidden.count(), 21, "a scan finds the keys, a lookup none");
    }

    /// The same for the metadata of a snapshot and for the manifest.
    #[test]
    fn test_open_finds_damage_in_the_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = a_store_to_damage(dir.path());
        let meta = snapshot::metadata_path(&db.join("snapshots"), "s");
        let ways: [(PathBuf, &[&str]); 2] = [
            (meta, &["snapshot", "read only"]),
            (db.join(MANIFEST_FILE), &["store"]),
        ];
        for (file, ways) in ways {
            let good = fs::read(&file).unwrap();
            for at in 0..good.len() {
                let mut bad = good.clone();
                bad[at] ^= 1;
                fs::write(&file, bad).unwrap();
                assert_damage_is_found(&db, ways, &format!("{}, byte {at}", file.display()));
                fs::write(&file, &good[..at]).unwrap();
                assert_damage_is_found(&db, ways, &format!("{}, cut to {at}", file.display()));
            }
            fs::write(&file, vec![0; good.len()]).unwrap();
            assert_damage_is_found(&db, ways, &format!("{}, zeros", file.display()));
            fs::write(&file, good).unwrap();
        }
        drop(LsmTree::open(&db, quiet_config()).unwrap());
        drop(LsmTree::open_snapshot(&db, "s").unwrap());
    }

    /// A snapshot whose last sync fails is reported, though it is in place: its
    /// caller must not go on as if it would survive a power loss.
    #[test]
    fn test_a_snapshot_that_cannot_be_made_durable_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let (mut tree, model) = tree_before_a_flush(&db);
        tree.save_snapshot("s", "old").unwrap();
        crate::fault::arm(Step::SnapshotDirSync, 0);
        assert!(tree.save_snapshot("s", "new").is_err());
        assert_eq!(crate::fault::disarm(), 1);
        assert_eq!(tree.list_snapshots(), ["s"]);
        assert_eq!(tree.snapshot_label("s").unwrap(), "new");
        assert_eq!(contents(&tree), model);
        tree.save_snapshot("s", "again").unwrap();
        assert_eq!(fs::read_dir(db.join("snapshots")).unwrap().count(), 1);
    }

    /// Where the file system cannot sync a directory, everything goes on. A directory
    /// sync that fails is an error everywhere.
    #[test]
    fn test_a_file_system_that_cannot_sync_a_directory_is_no_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let (mut tree, model) = tree_before_a_flush(&db);
        assert!(tree.config.fsync, "control");

        crate::fault::fail_dir_syncs(Some(libc::EINVAL));
        tree.flush().unwrap();
        tree.save_snapshot("s", "old").unwrap();
        tree.save_snapshot("s", "new").unwrap();
        assert_eq!(tree.snapshot_label("s").unwrap(), "new");
        assert_eq!(fs::read_dir(db.join("snapshots")).unwrap().count(), 1);
        drop(tree);
        let mut tree = LsmTree::open_snapshot(&db, "s").unwrap();
        assert_eq!(contents(&tree), model);

        crate::fault::fail_dir_syncs(Some(libc::EIO));
        assert!(tree.save_snapshot("s", "failed").is_err());
        crate::fault::fail_dir_syncs(None);
        tree.save_snapshot("s", "again").unwrap();
    }

    /// A run that goes bad after open makes `range` fail, not shrink.
    #[test]
    fn test_range_over_a_truncated_run_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
        flush_multi_page(&mut tree);
        assert_eq!(full_state(&tree).unwrap().len(), 3000);
        let path = data_file_of(&db, &tree);
        let len = fs::metadata(&path).unwrap().len();
        truncate(&path, len - quiet_config().page_size as u64);
        assert!(full_state(&tree).is_err(), "a truncated run was skipped");
    }

    /// Run a store through `size_ratio - 1` flushed runs, then a flush whose
    /// compaction "crashes" at `crash`. Returns the crash image: a copy of the
    /// directory exactly as the dead process left it.
    fn crash_during_compaction(crash: CrashPoint) -> (tempfile::TempDir, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let db = base.path().join("db");
        let config = LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        let image = base.path().join("image");
        {
            let mut tree = LsmTree::open(&db, config).unwrap();
            let batches = tree.config.size_ratio as u8;
            for b in 0..batches {
                for i in 0u8..20 {
                    tree.insert(&Key::from([b, i]), &Value::from(vec![b; 30]))
                        .unwrap();
                }
                if b + 1 == batches {
                    tree.crash_at = Some(crash);
                    // The compaction this flush triggers dies at `crash`.
                    assert!(tree.flush().is_err(), "the injected crash must fire");
                } else {
                    tree.flush().unwrap();
                }
            }
            copy_dir(&db, &image);
            // The process is gone: nothing else runs against `db`.
        }
        (base, image)
    }

    /// A crash after the merged run is written but before the manifest is
    /// saved must leave a store whose every key is still readable. Before the
    /// fix the consumed runs were already deleted, the manifest still named
    /// them, and `load_manifest` skipped them: every key vanished.
    #[test]
    fn test_compaction_crash_before_manifest_loses_no_key() {
        let (_base, image) = crash_during_compaction(CrashPoint::AfterCompaction);
        let config = LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        let tree = LsmTree::open(&image, config).unwrap();
        let batches = tree.config.size_ratio as u8;
        assert_all_keys_present(&tree, batches, "crash before manifest");
    }

    /// A crash after the new manifest is saved but before the consumed run
    /// files are deleted reopens at the compacted state, reads every key, and
    /// removes the orphaned files so they do not accumulate.
    #[test]
    fn test_compaction_crash_after_manifest_reads_every_key_and_collects_orphans() {
        let (_base, image) = crash_during_compaction(CrashPoint::AfterManifest);
        let on_disk = |dir: &Path| -> std::collections::BTreeSet<u64> {
            fs::read_dir(dir.join("active"))
                .unwrap()
                .filter_map(|e| run_file_id(e.unwrap().file_name().to_str().unwrap()))
                .collect()
        };
        assert!(
            on_disk(&image).len() > 1,
            "the image must still hold the consumed runs' files"
        );
        let config = LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        let tree = LsmTree::open(&image, config).unwrap();
        let batches = tree.config.size_ratio as u8;
        assert_all_keys_present(&tree, batches, "crash after manifest");
        let named: std::collections::BTreeSet<u64> = tree.runs.keys().copied().collect();
        assert_eq!(named.len(), 1, "compaction merged the runs into one");
        assert_eq!(
            on_disk(&image),
            named,
            "orphaned run files must be removed at open"
        );
    }

    /// Four flushes of 40 entries of 100 bytes each, on 256-byte pages; the last
    /// one, which sets off the compaction, is left to the caller.
    fn about_to_merge_many_pages(db: &Path) -> (LsmTree, Contents) {
        let config = LsmConfig {
            page_size: 256,
            fsync: false,
            ..quiet_config()
        };
        let mut tree = LsmTree::open(db, config).unwrap();
        for run in 0..4u8 {
            for i in 0..40 {
                tree.insert(&Key::from([i, run]), &Value::from([run; 100]))
                    .unwrap();
            }
            if run < 3 {
                tree.flush().unwrap();
            }
        }
        let all = contents(&tree);
        (tree, all)
    }

    /// The flush went through and the compaction after it failed: the tree and
    /// the store on disk go on with the four runs, and nothing is left of the
    /// output.
    fn assert_the_inputs_are_in_use(tree: &LsmTree, label: &str) {
        assert_eq!(tree.levels[0].run_ids, [0, 1, 2, 3], "{label}");
        let manifest = fs::read(tree.db_path.join(MANIFEST_FILE)).unwrap();
        let named = SnapshotMetadata::from_bytes(&manifest).unwrap().runs;
        assert_eq!(named, [(0, 0), (0, 1), (0, 2), (0, 3)], "{label}");
        assert_no_stray_run(tree, label);
    }

    /// A read that fails when the output is partly written leaves the inputs in
    /// use, wherever it happens, and the merge can be repeated.
    #[test]
    fn test_a_read_error_in_the_middle_of_a_merge_leaves_its_inputs_in_use() {
        let mut failures = 0;
        for skip in 0.. {
            let label = format!("after {skip} reads");
            let dir = tempfile::tempdir().unwrap();
            let (mut tree, all) = about_to_merge_many_pages(dir.path());
            crate::fault::arm(Step::CompactionRead, skip);
            let result = tree.flush();
            if crate::fault::disarm() == 0 {
                result.unwrap();
                assert_eq!(tree.levels[0].num_runs(), 0);
                break;
            }
            failures += 1;
            assert!(result.is_err(), "{label}");
            assert_the_inputs_are_in_use(&tree, &label);
            assert_eq!(contents(&tree), all, "{label}");

            tree.insert(&Key::from([99]), &Value::from([1])).unwrap();
            tree.flush().unwrap();
            assert_eq!(tree.levels[0].num_runs(), 0, "{label}: merged after all");
            assert_eq!(contents(&tree).len(), all.len() + 1, "{label}");
        }
        // Two entries to a page: 20 pages of each run, and the end of each.
        assert!(failures >= 80, "{failures} reads failed");
    }

    /// Nor does an input that is damaged after some good pages, or shorter than
    /// it was, get into a merge.
    #[test]
    fn test_a_damaged_input_leaves_the_inputs_of_a_merge_in_use() {
        for cut in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut tree, _) = about_to_merge_many_pages(dir.path());
            let path = crate::run::run_data_path(&tree.active_dir, 1);
            let page = tree.config.page_size;
            let whole = fs::read(&path).unwrap();
            assert!(whole.len() > 12 * page);
            if cut {
                truncate(&path, 10 * page as u64);
            } else {
                // In place: the tree holds the file open.
                let mut bad = whole.clone();
                bad[10 * page + 20] ^= 1;
                fs::write(&path, bad).unwrap();
            }
            let error = tree.flush().unwrap_err();
            match error {
                Error::ChecksumMismatch { .. } if !cut => {}
                Error::Io(e) if cut => {
                    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
                    let file = path.display().to_string();
                    assert!(e.to_string().starts_with(&file), "names the file: {e}");
                }
                other => panic!("cut {cut}: {other:?}"),
            }
            assert_the_inputs_are_in_use(&tree, &format!("cut {cut}"));
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum MergeOp {
        Put(u8, u8),
        Delete(u8),
        Flush,
        Save(u8),
        Restore(u8),
        /// A crash: the files as they are, opened by another tree.
        Reopen,
        /// The same, then restored from a snapshot, as a node does.
        ReopenAt(u8),
    }

    thread_local! {
        /// How often an operation found a merge half done: writes, flushes, saves,
        /// restores and reopens.
        static DURING: std::cell::Cell<[usize; 5]> = const { std::cell::Cell::new([0; 5]) };
    }

    fn merge_ops() -> impl proptest::strategy::Strategy<Value = Vec<MergeOp>> {
        use proptest::prelude::*;
        proptest::collection::vec(
            prop_oneof![
                60 => (0..120u8, any::<u8>()).prop_map(|(k, v)| MergeOp::Put(k, v)),
                30 => (0..120u8).prop_map(MergeOp::Delete),
                12 => Just(MergeOp::Flush),
                4 => (0..3u8).prop_map(MergeOp::Save),
                5 => (0..3u8).prop_map(MergeOp::Restore),
                1 => Just(MergeOp::Reopen),
                2 => (0..3u8).prop_map(MergeOp::ReopenAt),
            ],
            0..400,
        )
    }

    fn a_tree_in_the_middle_of_merges_is_its_model(ops: Vec<MergeOp>) {
        let dir = tempfile::tempdir().unwrap();
        let mut at = 0;
        let mut db = dir.path().join("0");
        let config = || LsmConfig {
            memtable_size: 4000,
            ..slow_merges()
        };
        let mut tree = Some(LsmTree::open(&db, config()).unwrap());
        let mut model = Contents::new();
        let mut flushed = Contents::new();
        let mut saved: std::collections::BTreeMap<u8, Contents> = Default::default();
        for (at_op, op) in ops.into_iter().enumerate() {
            let t = tree.as_mut().unwrap();
            let mut seen = DURING.get();
            let there = match op {
                MergeOp::Restore(n) | MergeOp::ReopenAt(n) => saved.contains_key(&n),
                _ => true,
            };
            if t.merge.is_some() && there {
                let kind = match op {
                    MergeOp::Put(..) | MergeOp::Delete(_) => 0,
                    MergeOp::Flush => 1,
                    MergeOp::Save(_) => 2,
                    MergeOp::Restore(_) => 3,
                    MergeOp::Reopen | MergeOp::ReopenAt(_) => 4,
                };
                seen[kind] += 1;
                DURING.set(seen);
            }
            let name = |n: u8| format!("s{n}");
            let flushes = t.timings().flush.read().count;
            let before = model.clone();
            match op {
                MergeOp::Put(k, v) => {
                    let value = vec![v; v as usize % 90];
                    t.insert(&Key::from([k]), &Value::new(value.clone()))
                        .unwrap();
                    model.insert(vec![k], value);
                }
                MergeOp::Delete(k) => {
                    t.delete(&Key::from([k])).unwrap();
                    model.remove([k].as_slice());
                }
                MergeOp::Flush => t.flush().unwrap(),
                MergeOp::Save(n) => {
                    t.save_snapshot(&name(n), "").unwrap();
                    saved.insert(n, model.clone());
                }
                MergeOp::Restore(n) => {
                    if let Some(then) = saved.get(&n) {
                        t.restore_from_snapshot(&name(n)).unwrap();
                        model = then.clone();
                        flushed = then.clone();
                        assert!(t.merge.is_none());
                        assert_no_stray_run(t, "restored");
                    }
                }
                MergeOp::Reopen | MergeOp::ReopenAt(_) => {
                    at += 1;
                    let copy = dir.path().join(at.to_string());
                    copy_dir(&db, &copy);
                    db = copy;
                    let reopened = match op {
                        MergeOp::ReopenAt(n) if saved.contains_key(&n) => {
                            flushed = saved[&n].clone();
                            let mut reopened = LsmTree::open(&db, config()).unwrap();
                            reopened.restore_from_snapshot(&name(n)).unwrap();
                            reopened
                        }
                        _ => LsmTree::open(&db, config()).unwrap(),
                    };
                    assert_no_stray_run(&reopened, "reopened");
                    model = flushed.clone();
                    tree = Some(reopened);
                    assert_eq!(contents(tree.as_ref().unwrap()), model);
                    continue;
                }
            }
            if t.timings().flush.read().count > flushes {
                // A write flushes what was there before it.
                flushed = match op {
                    MergeOp::Put(..) | MergeOp::Delete(_) => before,
                    _ => model.clone(),
                };
            }
            if matches!(op, MergeOp::Put(..) | MergeOp::Delete(_)) && at_op % 8 != 0 {
                continue;
            }
            assert_eq!(contents(t), model, "{op:?}");
            for k in 0..120u8 {
                let got = t.get(&Key::from([k])).unwrap().map(|v| v.as_ref().to_vec());
                assert_eq!(got.as_ref(), model.get([k].as_slice()), "{op:?}: key {k}");
            }
        }
    }

    /// Writes, flushes, snapshots, restores and crashes in the middle of merges, the
    /// whole contents compared on the way.
    #[test]
    fn merges_in_pieces_change_no_answer() {
        use proptest::test_runner::{Config, TestRunner};
        let mut runner = TestRunner::new(Config {
            cases: 16,
            ..Config::default()
        });
        runner
            .run(&merge_ops(), |ops| {
                a_tree_in_the_middle_of_merges_is_its_model(ops);
                Ok(())
            })
            .unwrap();
        let during = DURING.get();
        assert!(during.iter().all(|&n| n >= 5), "during a merge: {during:?}");
    }

    /// A tree whose merges take many writes: each does the work of a byte, and 16
    /// for each byte it writes.
    fn slow_merges() -> LsmConfig {
        LsmConfig {
            page_size: 256,
            merge_work_per_write: 1,
            size_ratio: 2,
            fsync: false,
            ..quiet_config()
        }
    }

    /// Every file system call of the writes that do a merge fails in turn. After each
    /// failure (but for the creation of the output, which the flush does here) the
    /// write was refused, the tree answers as before, a store opened from
    /// the files is whole, and the merge is done in the end.
    #[test]
    fn a_failure_in_any_piece_of_a_merge_loses_nothing() {
        let steps = [
            Step::RunBloom,
            Step::RunIndex,
            Step::RunChecksums,
            Step::RunSync,
            Step::CompactionRead,
            Step::ManifestWrite,
            Step::ManifestRename,
            Step::ManifestDirSync,
        ];
        let value = |n: u8| Value::from([n; 60]);
        for step in steps {
            let mut failures = 0;
            for skip in 0.. {
                let label = format!("{step:?} after {skip}");
                let dir = tempfile::tempdir().unwrap();
                let db = dir.path().join("db");
                let config = || LsmConfig {
                    fsync: true,
                    ..slow_merges()
                };
                let mut tree = LsmTree::open(&db, config()).unwrap();
                for run in 0..2u8 {
                    for i in 0..40 {
                        tree.insert(&Key::from([i, run % 2]), &value(run)).unwrap();
                    }
                    tree.flush().unwrap();
                }
                let flushed = contents(&tree);
                let mut model = flushed.clone();
                assert!(tree.merge.is_some(), "{label}: it is not done by the flush");

                crate::fault::arm(step, skip);
                let mut failed = false;
                for n in 0..200u8 {
                    match tree.insert(&Key::from([n, 9]), &value(n)) {
                        Ok(()) => drop(model.insert(vec![n, 9], vec![n; 60])),
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                assert_eq!(crate::fault::disarm() > 0, failed, "{label}");
                assert_eq!(contents(&tree), model, "{label}");
                if !failed {
                    assert_eq!(tree.levels[0].num_runs(), 0, "{label}: merged");
                    break;
                }
                failures += 1;
                let copy = dir.path().join("copy");
                copy_dir(&db, &copy);
                let reopened = LsmTree::open(&copy, config()).unwrap();
                assert_eq!(contents(&reopened), flushed, "{label}: reopened");
                assert_no_stray_run(&reopened, &label);

                for n in 0..200u8 {
                    tree.insert(&Key::from([n, 9]), &value(n)).unwrap();
                    model.insert(vec![n, 9], vec![n; 60]);
                }
                assert!(tree.merge.is_none(), "{label}: merged when repeated");
                assert_eq!(contents(&tree), model, "{label}: repeated");
                tree.flush().unwrap();
                drop(tree);
                let tree = LsmTree::open(&db, config()).unwrap();
                assert_eq!(contents(&tree), model, "{label}: reopened at the end");
                assert_no_stray_run(&tree, &label);
            }
            assert!(failures >= 1, "{step:?} was never reached");
        }
    }

    /// A merge of more than 8 MB is synced on the way. When that fails, the write is
    /// refused, nothing is lost, and the merge is done in the end.
    #[test]
    fn a_failed_sync_in_the_middle_of_a_merge_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let config = || LsmConfig {
            page_size: 4096,
            merge_work_per_write: 100,
            fsync: true,
            ..slow_merges()
        };
        let mut tree = LsmTree::open(&db, config()).unwrap();
        for run in 0..2u8 {
            for i in 0..1000u16 {
                let key = [&i.to_be_bytes()[..], &[run]].concat();
                tree.insert(&Key::new(key), &Value::new(vec![run; 9_000]))
                    .unwrap();
            }
            tree.flush().unwrap();
        }
        let before = contents(&tree);
        assert!(tree.merge.is_some());
        let write = |tree: &mut LsmTree| tree.insert(&Key::from([9; 3]), &Value::from([1; 900]));

        for after in 0..2 {
            crate::fault::arm(Step::MergeSync, after);
            let mut writes = 0;
            while write(&mut tree).is_ok() {
                writes += 1;
                assert!(writes < 10_000, "the sync never failed");
            }
            assert_eq!(crate::fault::disarm(), 1);
            assert!(tree.merge.is_none(), "it is given up");
            let mut now = contents(&tree);
            assert!(now.remove([9; 3].as_slice()).is_some());
            assert!(now == before);
            let copy = dir.path().join(after.to_string());
            copy_dir(&db, &copy);
            let reopened = LsmTree::open(&copy, config()).unwrap();
            assert!(contents(&reopened) == before);
            assert_no_stray_run(&reopened, "reopened");
        }
        while tree.levels[0].num_runs() > 0 {
            write(&mut tree).unwrap();
        }
        let mut now = contents(&tree);
        now.remove([9; 3].as_slice());
        assert!(now == before);
        assert_no_stray_run(&tree, "merged");
    }

    /// A read view that is taken in the middle of a merge answers the same when the
    /// merge has ended and its inputs are deleted, and after the merges that follow.
    #[test]
    fn a_read_view_outlives_the_merge_it_was_taken_in() {
        let dir = tempfile::tempdir().unwrap();
        // No page comes from the cache.
        let config = LsmConfig {
            block_cache_size: 0,
            ..slow_merges()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();
        for run in 0..2u8 {
            for i in 0..100 {
                if run == 1 && i % 3 == 0 {
                    tree.delete(&Key::from([i])).unwrap();
                } else {
                    tree.insert(&Key::from([i]), &Value::from([run; 60]))
                        .unwrap();
                }
            }
            tree.flush().unwrap();
        }
        assert!(tree.merge.is_some());
        let model = contents(&tree);
        let inputs: Vec<u64> = tree.levels[0].run_ids.clone();
        let view = tree.read_view().unwrap();
        let same = |when: &str| {
            for i in 0..100u8 {
                let got = view.get(&Key::from([i])).unwrap();
                let want = model.get([i].as_slice());
                assert_eq!(
                    got.as_ref().map(|v| v.as_ref()),
                    want.map(|v| &v[..]),
                    "{when}"
                );
            }
            let all = view.range(&Key::from([]), &Key::from([0xff; 2])).unwrap();
            let all: Contents = all
                .map(|(k, v)| (k.as_ref().to_vec(), v.as_ref().to_vec()))
                .collect();
            assert!(all == model, "{when}");
        };
        same("during the merge");
        while tree.merge.is_some() {
            tree.insert(&Key::from([1]), &Value::from([7; 9])).unwrap();
        }
        assert!(inputs.iter().all(|id| !tree.runs.contains_key(id)));
        assert!(inputs
            .iter()
            .all(|id| !tree.active_dir.join(format!("run-{id:06}.data")).exists()));
        same("after it");
        for round in 0..40u8 {
            for i in 0..20 {
                tree.insert(&Key::from([i]), &Value::from([round; 60]))
                    .unwrap();
            }
            tree.flush().unwrap();
        }
        same("after more merges");
    }

    /// A batch that owes more than one call may do leaves the rest to the next calls.
    #[test]
    fn a_large_batch_does_the_merge_work_of_4096_writes() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 10_000_000,
            ..slow_merges()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();
        for run in 0..2u8 {
            for i in 0..1000u32 {
                let key = [&i.to_be_bytes()[..], &[run]].concat();
                tree.insert(&Key::new(key), &Value::from([run; 91]))
                    .unwrap();
            }
            tree.flush().unwrap();
        }
        let least = 2 * 1000 * 96 / (WRITES_OF_MOST_WORK + 200);
        let value = Value::from([1; 91]);
        let batch: Vec<_> = (0..10_000u32)
            .map(|i| (Key::from(i.to_be_bytes()), value.clone()))
            .collect();
        tree.apply_batch(&batch, &[]).unwrap();
        assert!(tree.merge_work > 1_000_000, "the rest is owed");
        let mut calls = 1;
        while tree.levels[0].num_runs() > 0 {
            tree.delete(&Key::from([1])).unwrap();
            calls += 1;
        }
        assert!(calls >= least, "{calls} calls, at least {least}");
    }

    /// The worst case for the number of runs: a store that is closed after every few
    /// writes, so that the merge with the large run is lost each time. With 64 runs the
    /// next write does it to the end, and not the save before the store is closed.
    #[test]
    fn runs_have_a_limit_when_every_large_merge_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let config = || LsmConfig {
            size_ratio: 4,
            merge_work_per_write: 100,
            ..slow_merges()
        };
        let mut tree = LsmTree::open(dir.path(), config()).unwrap();
        for i in 0..20_000u32 {
            tree.memtable
                .insert(Key::from(i.to_be_bytes()), Value::from([1; 93]));
        }
        tree.flush().unwrap();
        let (mut most, mut ended) = (0, 0);
        for stop in 0..300u32 {
            let runs = tree.runs.len();
            for i in 0..4 {
                tree.insert(
                    &Key::from((stop * 4 + i).to_be_bytes()),
                    &Value::from([2; 20]),
                )
                .unwrap();
            }
            if runs >= 64 {
                assert!(tree.runs.len() < 8, "{} runs", tree.runs.len());
                ended += 1;
            }
            if tree.runs.len() < 62 {
                tree.flush().unwrap();
            } else {
                tree.save_snapshot("stop", "stop").unwrap();
            }
            drop(tree);
            tree = LsmTree::open(dir.path(), config()).unwrap();
            most = most.max(tree.runs.len());
        }
        // As many as that only if the large merge is lost each time, and if no save does it.
        assert_eq!(most, 64);
        assert!(ended >= 1, "no merge done to the end");
    }

    /// A write does its piece of a merge and no more, so that a merge takes as many
    /// writes as its size asks for.
    #[test]
    fn no_write_does_more_than_its_piece_of_a_merge() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            merge_work_per_write: 500,
            ..slow_merges()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();
        for run in 0..2u32 {
            for i in 0..2000u32 {
                tree.memtable
                    .insert(Key::from((i * 2 + run).to_be_bytes()), Value::from([1; 93]));
            }
            tree.flush().unwrap();
        }
        // 4,000 entries of 104 bytes; the flush did 64 writes' work.
        let left = 4000 * 104 - 64 * 500;
        let each = 500 + 5 * 16;
        let mut writes = 0;
        while tree.levels[0].num_runs() > 0 {
            tree.insert(&Key::from([9; 4]), &Value::from([1])).unwrap();
            writes += 1;
        }
        let least = left / each;
        // The rest are the keys of the filter, at 64 bytes, and its files.
        let most = (left + 4000 * 64 + 20_000) / each + 3 * WRITES_OF_LEAST_WORK;
        assert!(
            (least..most).contains(&writes),
            "{least} <= {writes} < {most}"
        );
    }

    /// The merges keep up with the flushes, be the values of no size or large: the
    /// flush that fills level 0 again finds the merge before it done.
    #[test]
    fn merges_keep_up_with_flushes() {
        for (size, count, memtable_size) in [
            (0, 60_000u32, 6_000),
            (200, 15_000, 80_000),
            (12_000, 1_500, 400_000),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let config = LsmConfig {
                memtable_size,
                fsync: false,
                page_size: 4096,
                ..quiet_config()
            };
            let mut tree = LsmTree::open(dir.path(), config).unwrap();
            let (mut most, mut at_work) = (0, 0);
            let value = Value::new(vec![7; size]);
            for n in 0..count {
                let key = n.wrapping_mul(0x9e37_79b1).to_be_bytes();
                tree.insert(&Key::from(key), &value).unwrap();
                most = most.max(tree.runs.len());
                at_work += usize::from(tree.merge.is_some());
            }
            let flushes = tree.timings().flush.read().count;
            assert!(flushes > 20, "values of {size}: {flushes} flushes");
            assert!(
                at_work > 0,
                "values of {size}: no merge took several writes"
            );
            assert!(tree.levels[0].num_runs() <= 5);
            assert!(most <= 14, "values of {size}: {most} runs");
        }
    }

    /// A write that did a part of a merge is a stall only if it took long, one that
    /// flushed always is.
    #[test]
    fn a_short_part_of_a_merge_is_no_stall() {
        use crate::timing::STALL;
        let dir = tempfile::tempdir().unwrap();
        let tree = LsmTree::open(dir.path(), quiet_config()).unwrap();
        let count = || tree.timings().stall.read().count;
        let short = STALL - std::time::Duration::from_millis(1);
        tree.record_stall(short, None, &Compacted::default());
        assert_eq!(count(), 0);
        tree.record_stall(STALL, None, &Compacted::default());
        assert_eq!(count(), 1);
        tree.record_stall(short, Some(Flushed::default()), &Compacted::default());
        assert_eq!(count(), 2);
    }

    /// Each completed flush and each completed compaction is counted once, with
    /// its duration, on the tree and for the process; an empty flush is none.
    /// With a size ratio of 4 the fourth flush sets off the first compaction.
    #[test]
    fn test_flushes_and_compactions_are_timed() {
        use crate::timing::PROCESS;
        let dir = tempfile::tempdir().unwrap();
        let mut tree = LsmTree::open(dir.path(), quiet_config()).unwrap();
        assert_eq!(tree.config.size_ratio, 4);
        // Other tests of this process flush too: the process only ever counts more.
        let (flushes_before, compactions_before) =
            (PROCESS.flush.read().count, PROCESS.compaction.read().count);

        tree.flush().unwrap();
        assert_eq!(tree.timings().flush.read().count, 0, "nothing to flush");

        for b in 0u8..3 {
            tree.insert(&Key::from([b, 0]), &Value::from(vec![b; 30]))
                .unwrap();
            tree.flush().unwrap();
        }
        assert_eq!(tree.timings().flush.read().count, 3);
        assert_eq!(tree.timings().compaction.read().count, 0);

        tree.insert(&Key::from([3u8, 0]), &Value::from(vec![3u8; 30]))
            .unwrap();
        tree.flush().unwrap();
        let flush = tree.timings().flush.read();
        let compaction = tree.timings().compaction.read();
        assert_eq!(flush.count, 4);
        assert_eq!(compaction.count, 1);
        // One stall for each write that flushed; the fourth holds its flush and the
        // compaction after it, so it is at least as long as both together.
        let stall = tree.timings().stall.read();
        assert_eq!(stall.count, 4);
        assert!(
            stall.last_us >= flush.last_us + compaction.last_us,
            "{stall:?} {flush:?} {compaction:?}"
        );
        assert!(stall.total_us >= flush.total_us + compaction.total_us);
        for timing in [flush, compaction, stall] {
            assert!(timing.max_us >= timing.last_us, "{timing:?}");
            assert!(timing.total_us >= timing.max_us, "{timing:?}");
        }
        assert!(PROCESS.flush.read().count >= flushes_before + 4);
        assert!(PROCESS.compaction.read().count > compactions_before);

        // Measuring changed nothing: every key is still read.
        for b in 0u8..4 {
            assert_eq!(
                tree.get(&Key::from([b, 0])).unwrap(),
                Some(Value::from(vec![b; 30]))
            );
        }
    }

    /// A store reopened after a normal compaction names exactly the runs on
    /// disk: nothing leaks, and the manifest names no missing file.
    #[test]
    fn test_compaction_leaves_only_manifest_runs_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();
        for b in 0u8..8 {
            for i in 0u8..20 {
                tree.insert(&Key::from([b, i]), &Value::from(vec![b; 30]))
                    .unwrap();
            }
            tree.flush().unwrap();
        }
        let on_disk: std::collections::BTreeSet<u64> = fs::read_dir(dir.path().join("active"))
            .unwrap()
            .filter_map(|e| run_file_id(e.unwrap().file_name().to_str().unwrap()))
            .collect();
        let named: std::collections::BTreeSet<u64> = tree.runs.keys().copied().collect();
        assert_eq!(on_disk, named);
        assert_all_keys_present(&tree, 8, "after compaction");
    }

    /// A flush that dies between writing its run and saving the manifest leaves the
    /// store as the flush before it did; one that dies after the manifest leaves
    /// all of its own keys. Never a part of them.
    #[test]
    fn test_a_crash_in_a_flush_leaves_the_state_before_or_after_it() {
        for (crash, batches) in [
            (CrashPoint::FlushBeforeManifest, 1u8),
            (CrashPoint::FlushAfterManifest, 2),
        ] {
            let base = tempfile::tempdir().unwrap();
            let db = base.path().join("db");
            let image = base.path().join("image");
            {
                let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
                flush_batches(&mut tree, 0..1);
                for i in 0u8..20 {
                    tree.insert(&Key::from([1, i]), &Value::from(vec![1; 30]))
                        .unwrap();
                }
                tree.crash_at = Some(crash);
                assert!(tree.flush().is_err(), "{crash:?}: the crash must fire");
                copy_dir(&db, &image);
            }
            let tree = LsmTree::open(&image, quiet_config()).unwrap();
            assert_all_keys_present(&tree, batches, &format!("{crash:?}"));
            assert_eq!(full_state(&tree).unwrap().len(), 20 * batches as usize);
            assert_no_stray_run(&tree, &format!("{crash:?}"));
        }
    }

    /// `restore_from_snapshot` deletes the run files only the old state used
    /// (it looked for `{id:020}.data` and removed nothing).
    #[test]
    fn test_restore_deletes_the_old_state_run_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();
        tree.insert(&Key::from([1u8]), &Value::from([10u8]))
            .unwrap();
        tree.save_snapshot("ledger", "tip=1").unwrap();
        tree.insert(&Key::from([2u8]), &Value::from([20u8]))
            .unwrap();
        tree.flush().unwrap();
        let ids = |dir: &Path| -> std::collections::BTreeSet<u64> {
            fs::read_dir(dir.join("active"))
                .unwrap()
                .filter_map(|e| run_file_id(e.unwrap().file_name().to_str().unwrap()))
                .collect()
        };
        let before = ids(dir.path());
        assert!(!before.is_empty());
        tree.restore_from_snapshot("ledger").unwrap();
        let named: std::collections::BTreeSet<u64> = tree.runs.keys().copied().collect();
        assert_eq!(
            ids(dir.path()),
            named,
            "only the snapshot's runs remain in active/"
        );
        assert!(tree.get(&Key::from([2u8])).unwrap().is_none());
    }

    /// A renamed snapshot keeps its label and runs, and still restores after
    /// the tree has moved on.
    #[test]
    fn test_rename_snapshot_keeps_it_restorable() {
        let dir = tempfile::tempdir().unwrap();
        let config = || LsmConfig {
            memtable_size: 1024 * 1024,
            ..LsmConfig::default()
        };
        let (a, b) = (Key::from([1u8]), Key::from([2u8]));
        let mut tree = LsmTree::open(dir.path(), config()).unwrap();
        tree.insert(&a, &Value::from([10u8])).unwrap();
        tree.save_snapshot("ledger", "utxo tip=1").unwrap();
        tree.rename_snapshot("ledger", "ledger-prev").unwrap();
        assert!(
            tree.snapshot_label("ledger").is_err(),
            "the old name is gone"
        );
        tree.insert(&b, &Value::from([20u8])).unwrap();
        tree.delete(&a).unwrap();
        tree.save_snapshot("ledger", "utxo tip=2").unwrap();
        // Renaming onto an existing name replaces it.
        tree.save_snapshot("other", "utxo tip=9").unwrap();
        tree.rename_snapshot("other", "ledger").unwrap();
        assert!(tree.snapshot_label("other").is_err());
        assert_eq!(tree.snapshot_label("ledger").unwrap(), "utxo tip=9");
        assert_eq!(tree.snapshot_label("ledger-prev").unwrap(), "utxo tip=1");
        tree.flush().unwrap();
        tree.restore_from_snapshot("ledger-prev").unwrap();
        assert_eq!(tree.get(&a).unwrap().unwrap().as_ref(), &[10]);
        assert!(tree.get(&b).unwrap().is_none());
        tree.restore_from_snapshot("ledger").unwrap();
        assert!(tree.get(&a).unwrap().is_none());
        assert_eq!(tree.get(&b).unwrap().unwrap().as_ref(), &[20]);
        assert!(tree.rename_snapshot("missing", "x").is_err());
    }

    /// The write-ahead log of a store that an earlier version wrote: one insert of
    /// `[1, 2, 3]`, in that version's format.
    fn leave_an_old_log(db: &Path) {
        // The operation, the key and the value, each with its length in front.
        let entry = [1u8, 3, 0, 1, 2, 3, 1, 0, 77];
        let mut log = (entry.len() as u32).to_le_bytes().to_vec();
        log.extend(entry);
        log.extend(crc32fast::hash(&entry).to_le_bytes());
        fs::create_dir_all(db.join(OLD_LOG_DIR)).unwrap();
        fs::write(db.join(OLD_LOG_DIR).join("wal-000001.log"), log).unwrap();
    }

    /// The log of an earlier version is not read, and goes at the next start, by a
    /// plain open and by a restore. A read-only open leaves it.
    #[test]
    fn test_the_log_of_an_earlier_version_is_deleted_and_not_read() {
        let base = tempfile::tempdir().unwrap();
        let (db, old, snap) = snapshot_scenario(base.path());
        let key = Key::from([1, 2, 3]);
        leave_an_old_log(&db);
        let before = dir_image(&db);
        drop(LsmTree::open_snapshot_read_only(&db, "snap").unwrap());
        assert_eq!(before, dir_image(&db));

        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert_eq!(tree.get(&key).unwrap(), None);
        assert_eq!(full_state(&tree).unwrap(), old);
        assert!(!db.join(OLD_LOG_DIR).exists());
        drop(tree);

        leave_an_old_log(&db);
        let tree = LsmTree::open_snapshot(&db, "snap").unwrap();
        assert_eq!(full_state(&tree).unwrap(), snap);
        assert!(!db.join(OLD_LOG_DIR).exists());
    }

    /// Something at the log's place that cannot be deleted does not stop the start.
    #[test]
    fn test_an_old_log_that_cannot_be_deleted_is_no_obstacle() {
        let base = tempfile::tempdir().unwrap();
        let (db, old, _) = snapshot_scenario(base.path());
        // Not a directory: deleting it as one fails for every user.
        fs::write(db.join(OLD_LOG_DIR), b"x").unwrap();
        let tree = LsmTree::open(&db, quiet_config()).unwrap();
        assert_eq!(full_state(&tree).unwrap(), old);
        assert!(db.join(OLD_LOG_DIR).exists(), "control");
    }

    /// A key whose length does not fit its field in a run is refused by every
    /// write, and nothing of a batch that has one is applied.
    #[test]
    fn test_a_key_that_is_too_long_is_refused() {
        let (_dir, mut tree) = temp_tree();
        let max = u16::MAX as usize;
        let (longest, long) = (Key::from(vec![1; max]), Key::from(vec![1; max + 1]));
        let (good, value) = (Key::from([2]), Value::from([2]));
        let pair = |k: &Key| (k.clone(), value.clone());
        for refused in [
            tree.insert(&long, &value),
            tree.delete(&long),
            tree.apply_batch(&[pair(&good), pair(&long)], &[]),
            tree.apply_batch(&[pair(&good)], std::slice::from_ref(&long)),
        ] {
            assert!(
                matches!(refused, Err(Error::KeyTooLarge { size, max: m }) if size == max + 1 && m == max),
                "{refused:?}"
            );
        }
        assert_eq!(tree.get(&good).unwrap(), None);
        tree.insert(&longest, &value).unwrap();
        tree.flush().unwrap();
        assert_eq!(tree.get(&longest).unwrap(), Some(value));
    }

    /// Values around and above 64 KiB come back whole from a run and from a
    /// restored snapshot.
    #[test]
    fn test_values_of_64_kib_and_more_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let sizes = [0, 1, 65_534, 65_535, 65_536, 65_537, 200_000];
        let value = |size: usize| Value::from((0..size).map(|i| i as u8).collect::<Vec<_>>());
        {
            let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
            for (i, size) in sizes.into_iter().enumerate() {
                tree.insert(&Key::from([i as u8]), &value(size)).unwrap();
            }
            tree.save_snapshot("s", "l").unwrap();
        }
        let whole = |tree: &LsmTree| {
            for (i, size) in sizes.into_iter().enumerate() {
                let got = tree.get(&Key::from([i as u8])).unwrap();
                assert!(got == Some(value(size)), "{size} bytes");
            }
        };
        whole(&LsmTree::open(&db, quiet_config()).unwrap());
        whole(&LsmTree::open_snapshot(&db, "s").unwrap());
    }

    #[test]
    fn test_snapshot_save_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().to_path_buf();

        // Write data and save snapshot
        {
            let config = LsmConfig::default();
            let mut tree = LsmTree::open(&db_path, config).unwrap();
            tree.insert(&Key::from([1]), &Value::from([10])).unwrap();
            tree.insert(&Key::from([2]), &Value::from([20])).unwrap();
            tree.save_snapshot("snap1", "test").unwrap();
        }

        // Reopen from snapshot (in a new directory to avoid lock conflict)
        let dir2 = tempfile::tempdir().unwrap();
        let db_path2 = dir2.path().to_path_buf();
        fs::create_dir_all(&db_path2).unwrap();

        // Copy snapshots directory
        let src_snaps = snapshot::snapshot_dir(&db_path);
        let dst_snaps = snapshot::snapshot_dir(&db_path2);
        copy_dir_recursive(&src_snaps, &dst_snaps).unwrap();

        {
            let tree = LsmTree::open_snapshot(&db_path2, "snap1").unwrap();
            let v1 = tree.get(&Key::from([1])).unwrap();
            assert_eq!(v1.unwrap().as_ref(), &[10]);
            let v2 = tree.get(&Key::from([2])).unwrap();
            assert_eq!(v2.unwrap().as_ref(), &[20]);
        }
    }

    #[test]
    fn test_reopen_with_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().to_path_buf();

        // Write data, flush, close
        {
            let config = LsmConfig {
                memtable_size: 512, // Small to force flush
                ..LsmConfig::default()
            };
            let mut tree = LsmTree::open(&db_path, config).unwrap();
            for i in 0u16..50 {
                tree.insert(&Key::from(i.to_be_bytes()), &Value::from(vec![i as u8; 30]))
                    .unwrap();
            }
            tree.flush().unwrap();
        }

        // Reopen and verify data persists
        {
            let config = LsmConfig::default();
            let tree = LsmTree::open(&db_path, config).unwrap();
            for i in 0u16..50 {
                let result = tree.get(&Key::from(i.to_be_bytes())).unwrap();
                assert!(result.is_some(), "key {i} not found after reopen");
            }
        }
    }

    #[test]
    fn test_delete_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig::default();
        let mut tree = LsmTree::open(dir.path(), config).unwrap();
        tree.insert(&Key::from([1]), &Value::from([10])).unwrap();
        tree.save_snapshot("snap1", "test").unwrap();

        tree.delete_snapshot("snap1").unwrap();

        // Deleting again should succeed (idempotent)
        tree.delete_snapshot("snap1").unwrap();
    }

    #[test]
    fn test_large_values() {
        let (_dir, mut tree) = temp_tree();

        // Insert a large value (close to page size limit)
        let large_value = Value::from(vec![42u8; 3000]);
        tree.insert(&Key::from([1]), &large_value).unwrap();

        let result = tree.get(&Key::from([1])).unwrap().unwrap();
        assert_eq!(result.len(), 3000);
        assert_eq!(result.as_ref()[0], 42);
    }

    #[test]
    fn test_empty_range() {
        let (_dir, mut tree) = temp_tree();
        tree.insert(&Key::from([5]), &Value::from([50])).unwrap();

        // Range with no matching keys
        let results: Vec<_> = tree
            .range(&Key::from([10]), &Key::from([20]))
            .unwrap()
            .collect();
        assert!(results.is_empty());
    }

    #[test]
    fn test_compaction_triggered() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 256, // Very small — forces frequent flushes
            size_ratio: 2,      // Compact at 2 runs per level
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        // Insert enough data to trigger multiple flushes and compaction
        for i in 0u16..200 {
            let key = Key::from(i.to_be_bytes());
            let value = Value::from(vec![i as u8; 20]);
            tree.insert(&key, &value).unwrap();
        }

        // All data should still be readable after compaction
        for i in 0u16..200 {
            let key = Key::from(i.to_be_bytes());
            let result = tree.get(&key).unwrap();
            assert!(result.is_some(), "key {i} not found after compaction");
        }
    }

    /// Recursive directory copy helper for tests.
    fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
        if !src.exists() {
            return Ok(());
        }
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());
            if src_path.is_dir() {
                copy_dir_recursive(&src_path, &dst_path)?;
            } else {
                fs::copy(&src_path, &dst_path)?;
            }
        }
        Ok(())
    }

    #[test]
    fn test_apply_batch_basic() {
        let (_dir, mut tree) = temp_tree();

        // Insert three keys individually to serve as "existing UTxOs"
        tree.insert(&Key::from([1u8]), &Value::from([10u8]))
            .unwrap();
        tree.insert(&Key::from([2u8]), &Value::from([20u8]))
            .unwrap();
        tree.insert(&Key::from([3u8]), &Value::from([30u8]))
            .unwrap();

        // apply_batch: add two new keys, remove two existing ones
        let inserts = vec![
            (Key::from([4u8]), Value::from([40u8])),
            (Key::from([5u8]), Value::from([50u8])),
        ];
        let deletes = vec![Key::from([1u8]), Key::from([2u8])];

        tree.apply_batch(&inserts, &deletes).unwrap();

        // Keys 1 and 2 should be gone
        assert!(tree.get(&Key::from([1u8])).unwrap().is_none());
        assert!(tree.get(&Key::from([2u8])).unwrap().is_none());
        // Key 3 should still exist
        assert_eq!(
            tree.get(&Key::from([3u8])).unwrap().unwrap().as_ref(),
            &[30u8]
        );
        // Keys 4 and 5 should be present
        assert_eq!(
            tree.get(&Key::from([4u8])).unwrap().unwrap().as_ref(),
            &[40u8]
        );
        assert_eq!(
            tree.get(&Key::from([5u8])).unwrap().unwrap().as_ref(),
            &[50u8]
        );
    }

    #[test]
    fn test_apply_batch_empty() {
        let (_dir, mut tree) = temp_tree();
        // An empty batch must not fail or panic
        tree.apply_batch(&[], &[]).unwrap();
    }

    #[test]
    fn test_stress_mixed_operations() {
        // Stress test: interleave inserts, deletes, overwrites, reads
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 512,
            size_ratio: 2,
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        let mut expected: std::collections::HashMap<Vec<u8>, Vec<u8>> =
            std::collections::HashMap::new();

        // Phase 1: insert 500 keys
        for i in 0u16..500 {
            let key_bytes = i.to_be_bytes().to_vec();
            let val_bytes = vec![i as u8; 20];
            tree.insert(
                &Key::from(key_bytes.clone()),
                &Value::from(val_bytes.clone()),
            )
            .unwrap();
            expected.insert(key_bytes, val_bytes);
        }

        // Phase 2: overwrite every 3rd key
        for i in (0u16..500).step_by(3) {
            let key_bytes = i.to_be_bytes().to_vec();
            let val_bytes = vec![0xFF; 20];
            tree.insert(
                &Key::from(key_bytes.clone()),
                &Value::from(val_bytes.clone()),
            )
            .unwrap();
            expected.insert(key_bytes, val_bytes);
        }

        // Phase 3: delete every 5th key
        for i in (0u16..500).step_by(5) {
            let key_bytes = i.to_be_bytes().to_vec();
            tree.delete(&Key::from(key_bytes.clone())).unwrap();
            expected.remove(&key_bytes);
        }

        // Verify all expected keys
        for (key_bytes, val_bytes) in &expected {
            let result = tree.get(&Key::from(key_bytes.clone())).unwrap();
            assert!(result.is_some(), "key {:?} not found", key_bytes);
            assert_eq!(result.unwrap().as_ref(), val_bytes.as_slice());
        }

        // Verify deleted keys are gone
        for i in (0u16..500).step_by(5) {
            let key_bytes = i.to_be_bytes().to_vec();
            if !expected.contains_key(&key_bytes) {
                let result = tree.get(&Key::from(key_bytes)).unwrap();
                assert!(result.is_none());
            }
        }
    }

    #[test]
    fn test_range_across_memtable_and_disk() {
        // Ensure range scan correctly merges memtable and on-disk data
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 256,
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        // Insert enough to force some flushes
        for i in 0u16..100 {
            let key = Key::from(i.to_be_bytes());
            let value = Value::from(vec![i as u8; 20]);
            tree.insert(&key, &value).unwrap();
        }

        // Full range scan
        let start = Key::from(0u16.to_be_bytes());
        let end = Key::from(99u16.to_be_bytes());
        let results: Vec<_> = tree.range(&start, &end).unwrap().collect();

        // Should have all 100 entries, sorted
        assert_eq!(results.len(), 100);
        for (i, (key, _)) in results.iter().enumerate() {
            let expected_key = Key::from((i as u16).to_be_bytes());
            assert_eq!(key, &expected_key);
        }
    }

    #[test]
    fn test_concurrent_read_during_flush() {
        // Verify that reads work correctly while flushes happen
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 128, // Very small to cause many flushes
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        for i in 0u16..300 {
            let key = Key::from(i.to_be_bytes());
            let value = Value::from(vec![i as u8; 10]);
            tree.insert(&key, &value).unwrap();

            // Read back a random earlier key
            if i > 0 {
                let check_key = Key::from((i / 2).to_be_bytes());
                let result = tree.get(&check_key).unwrap();
                assert!(
                    result.is_some(),
                    "key {} not found after inserting key {}",
                    i / 2,
                    i
                );
            }
        }
    }

    // ── a file system call that fails ────────────────────────────────────

    type Contents = std::collections::BTreeMap<Vec<u8>, Vec<u8>>;

    /// Everything the tree holds, by a scan, checked against single lookups.
    fn contents(tree: &LsmTree) -> Contents {
        let all: Contents = tree
            .range(&Key::from([0u8]), &Key::from([0xffu8; 8]))
            .unwrap()
            .map(|(k, v)| (k.as_ref().to_vec(), v.as_ref().to_vec()))
            .collect();
        for (k, v) in &all {
            let got = tree.get(&Key::from(k.clone())).unwrap();
            assert_eq!(got.as_ref().map(|v| v.as_ref()), Some(v.as_slice()));
        }
        all
    }

    /// A tree one flush short of a compaction, and what it holds: three runs
    /// and a full memtable that adds, overwrites and deletes keys of them.
    fn tree_before_a_flush(db: &Path) -> (LsmTree, Contents) {
        let config = LsmConfig {
            memtable_size: 20 * 32,
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(db, config).unwrap();
        flush_batches(&mut tree, 0..3);
        assert_eq!(tree.runs.len(), 3, "control: three runs, none merged yet");
        let mut model = contents(&tree);
        assert_eq!(model.len(), 60);
        // No flush until the memtable is over its size.
        let full = std::mem::replace(&mut tree.config.memtable_size, usize::MAX);
        for i in 0u8..10 {
            let (gone, new) = (Key::from([1, i]), Key::from([3, i]));
            let (new_value, hot_value) = (Value::from(vec![3; 60]), Value::from([i]));
            tree.apply_batch(
                &[
                    (new.clone(), new_value.clone()),
                    (Key::from([0, 0]), hot_value),
                ],
                std::slice::from_ref(&gone),
            )
            .unwrap();
            model.remove(gone.as_ref());
            model.insert(new.as_ref().to_vec(), new_value.as_ref().to_vec());
            model.insert(vec![0, 0], vec![i]);
        }
        tree.config.memtable_size = full;
        assert_eq!(tree.runs.len(), 3, "control: the memtable was not flushed");
        assert!(tree.memtable.approx_bytes() >= tree.config.memtable_size);
        assert_eq!(contents(&tree), model);
        (tree, model)
    }

    /// The files a flush writes cannot be created. The running store still
    /// holds every key, a write after the failure is taken, and the next flush
    /// writes both. Before the fix the first of them emptied the memtable:
    /// deleted keys were back, overwritten ones had their old values, new ones
    /// were gone, and the next successful flush made that durable.
    #[test]
    fn test_a_flush_that_cannot_create_its_files_loses_nothing() {
        for obstacle in ["data", "bloom", "index", "checksums", "MANIFEST.tmp"] {
            let label = obstacle;
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("db");
            let (mut tree, mut model) = tree_before_a_flush(&db);
            // A directory where the file should go: creating it fails for
            // every user, root included.
            let path = match obstacle {
                "MANIFEST.tmp" => db.join(obstacle),
                ext => db.join(format!("active/run-{:06}.{ext}", tree.next_run_id)),
            };
            fs::create_dir(&path).unwrap();
            assert!(tree.flush().is_err(), "{label}: control: the flush fails");
            assert_eq!(contents(&tree), model, "{label}: the running store");
            assert!(tree.save_snapshot("s", "l").is_err(), "{label}");
            assert_eq!(contents(&tree), model, "{label}: after the snapshot");

            fs::remove_dir(&path).unwrap();
            tree.config.memtable_size = usize::MAX;
            tree.insert(&Key::from([9, 9]), &Value::from([9])).unwrap();
            model.insert(vec![9, 9], vec![9]);
            tree.flush().unwrap();
            assert_eq!(contents(&tree), model, "{label}: after the next flush");
            drop(tree);
            let tree = LsmTree::open(&db, quiet_config()).unwrap();
            assert_eq!(contents(&tree), model, "{label}: reopened");
        }
    }

    /// The run files in `active/` are those of the runs the tree holds.
    fn assert_no_stray_run(tree: &LsmTree, label: &str) {
        let mut on_disk: std::collections::BTreeMap<u64, usize> = Default::default();
        for e in fs::read_dir(&tree.active_dir).unwrap() {
            let name = e.unwrap().file_name();
            if let Some(id) = run_file_id(name.to_str().unwrap()) {
                *on_disk.entry(id).or_default() += 1;
            }
        }
        let held = tree.runs.keys().map(|&id| (id, 4)).collect();
        assert_eq!(on_disk, held, "{label}: run files");
        let mut named: Vec<u64> = tree.levels.iter().flat_map(|l| l.run_ids.clone()).collect();
        named.sort_unstable();
        assert_eq!(named, on_disk.into_keys().collect::<Vec<_>>(), "{label}");
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Op {
        Flush,
        Insert,
        Delete,
        Batch,
        Snapshot,
    }

    impl Op {
        fn run(self, tree: &mut LsmTree) -> Result<()> {
            match self {
                Op::Flush => tree.flush(),
                Op::Insert => tree.insert(&Key::from([8, 1]), &Value::from([8])),
                Op::Delete => tree.delete(&Key::from([2, 2])),
                Op::Batch => tree.apply_batch(
                    &[(Key::from([8, 1]), Value::from([8]))],
                    &[Key::from([2, 2])],
                ),
                Op::Snapshot => tree.save_snapshot("s", "new"),
            }
        }

        fn apply_to(self, model: &mut Contents) {
            if matches!(self, Op::Insert | Op::Batch) {
                model.insert(vec![8, 1], vec![8]);
            }
            if matches!(self, Op::Delete | Op::Batch) {
                model.remove([2, 2].as_slice()).unwrap();
            }
        }
    }

    /// Every file system call of the writing operation `op` fails in turn, each
    /// time it is made. After each failure: the call returned an error, the
    /// running store holds exactly what it held before the call, a store opened
    /// from the files as they are now holds that or what the flush before left, an
    /// older snapshot of the same name is whole, and the operation succeeds when
    /// repeated.
    fn a_failure_at_any_step_leaves_the_store_as_it_was(op: Op) {
        let steps = [
            Step::RunData,
            Step::RunBloom,
            Step::RunIndex,
            Step::RunChecksums,
            Step::RunSync,
            Step::CompactionRead,
            Step::ManifestWrite,
            Step::ManifestRename,
            Step::ManifestDirSync,
            Step::SnapshotLink,
            Step::SnapshotMeta,
            Step::SnapshotSync,
            Step::SnapshotRename,
        ];
        let mut failures: std::collections::BTreeMap<String, usize> = Default::default();
        for step in steps {
            for skip in 0.. {
                let label = format!("{op:?}, {step:?} after {skip}");
                let dir = tempfile::tempdir().unwrap();
                let db = dir.path().join("db");
                let (mut tree, mut model) = tree_before_a_flush(&db);
                // An older snapshot "s" of the three runs only.
                let old = {
                    let copy = dir.path().join("old");
                    copy_dir(&db, &copy);
                    let mut t = LsmTree::open(&copy, quiet_config()).unwrap();
                    t.save_snapshot("s", "old").unwrap();
                    copy_dir(&copy.join("snapshots"), &db.join("snapshots"));
                    contents(&t)
                };
                assert_ne!(old, model);

                crate::fault::arm(step, skip);
                let result = op.run(&mut tree);
                if crate::fault::disarm() == 0 {
                    result.unwrap();
                    break;
                }
                *failures.entry(format!("{step:?}")).or_default() += 1;
                assert!(result.is_err(), "{label}: the failure is reported");
                assert_eq!(contents(&tree), model, "{label}: the running store");

                let copy = dir.path().join("copy");
                copy_dir(&db, &copy);
                let reopened = LsmTree::open(&copy, quiet_config()).unwrap();
                let on_disk = contents(&reopened);
                assert!(on_disk == old || on_disk == model, "{label}: reopened");
                assert_no_stray_run(&reopened, &label);
                drop(reopened);
                assert_eq!(snapshot::list_snapshots(&copy.join("snapshots")), ["s"]);
                let restored = LsmTree::open_snapshot(&copy, "s").unwrap();
                assert_eq!(contents(&restored), old, "{label}: the old snapshot");

                op.run(&mut tree).unwrap();
                op.apply_to(&mut model);
                assert_eq!(contents(&tree), model, "{label}: repeated");
                // The step can lie past the flush: then this is one more.
                tree.flush().unwrap();
                tree.save_snapshot("s", "new").unwrap();
                assert_eq!(contents(&tree), model, "{label}: flushed");
                drop(tree);
                let tree = LsmTree::open(&db, quiet_config()).unwrap();
                assert_eq!(contents(&tree), model, "{label}: reopened at the end");
                assert_no_stray_run(&tree, &label);
                drop(tree);
                let tree = LsmTree::open_snapshot(&db, "s").unwrap();
                assert_eq!(contents(&tree), model, "{label}: the new snapshot");
            }
        }
        // The operation reached the steps it has, flush and compaction both.
        let mut expected = vec![
            ("RunData", 2),
            ("RunBloom", 2),
            ("RunIndex", 2),
            ("RunChecksums", 2),
            ("RunSync", 2),
            ("CompactionRead", 4),
            ("ManifestWrite", 2),
            ("ManifestRename", 2),
            ("ManifestDirSync", 2),
        ];
        if op == Op::Snapshot {
            let steps = [
                "SnapshotLink",
                "SnapshotMeta",
                "SnapshotSync",
                "SnapshotRename",
            ];
            expected.extend(steps.map(|s| (s, 1)));
        }
        for (step, at_least) in expected {
            let n = failures.get(step).copied();
            assert!(n >= Some(at_least), "{op:?} {step}: {n:?} failures");
        }
    }

    #[test]
    fn test_a_failure_at_any_step_of_a_flush_leaves_the_store_as_it_was() {
        a_failure_at_any_step_leaves_the_store_as_it_was(Op::Flush);
    }

    #[test]
    fn test_a_failure_at_any_step_of_an_insert_leaves_the_store_as_it_was() {
        a_failure_at_any_step_leaves_the_store_as_it_was(Op::Insert);
    }

    #[test]
    fn test_a_failure_at_any_step_of_a_delete_leaves_the_store_as_it_was() {
        a_failure_at_any_step_leaves_the_store_as_it_was(Op::Delete);
    }

    #[test]
    fn test_a_failure_at_any_step_of_a_batch_leaves_the_store_as_it_was() {
        a_failure_at_any_step_leaves_the_store_as_it_was(Op::Batch);
    }

    #[test]
    fn test_a_failure_at_any_step_of_a_snapshot_leaves_the_store_as_it_was() {
        a_failure_at_any_step_leaves_the_store_as_it_was(Op::Snapshot);
    }

    /// A failure before the new manifest is in place takes back all the flush
    /// had done: the next one uses the same run id, and no file is left.
    #[test]
    fn test_a_failed_flush_leaves_no_half_registered_run() {
        for step in [
            Step::RunData,
            Step::RunBloom,
            Step::RunIndex,
            Step::RunChecksums,
            Step::RunSync,
            Step::ManifestWrite,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut tree, _) = tree_before_a_flush(&dir.path().join("db"));
            let next = tree.next_run_id;
            crate::fault::arm(step, 0);
            assert!(tree.flush().is_err());
            assert_eq!(crate::fault::disarm(), 1, "{step:?}");
            assert_eq!(tree.next_run_id, next, "{step:?}");
            assert_no_stray_run(&tree, &format!("{step:?}"));
        }
    }

    /// A run that a level names and that is not open is an error for every read,
    /// never a missing key.
    #[test]
    fn test_a_run_that_is_not_open_is_an_error_for_every_read() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, _) = tree_before_a_flush(&dir.path().join("db"));
        let id = tree.levels.iter().flat_map(|l| &l.run_ids).copied().next();
        tree.runs
            .remove(&id.unwrap())
            .expect("control: it was open");
        let k = Key::from([0xfe]);
        for r in [
            tree.get(&k).map(drop),
            tree.range(&k, &k).map(drop),
            tree.read_view().map(drop),
        ] {
            assert!(matches!(r, Err(Error::Manifest(_))), "{r:?}");
        }
    }

    /// An in-place restore that fails has either changed nothing, or the tree
    /// answers nothing until a repeated restore has succeeded.
    #[test]
    fn test_a_failed_in_place_restore_is_repeated_or_refuses_every_use() {
        let mut refused = 0;
        for step in [
            Step::SnapshotLink,
            Step::RestoreOpen,
            Step::ManifestWrite,
            Step::ManifestRename,
            Step::ManifestDirSync,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("db");
            let (mut tree, model) = tree_before_a_flush(&db);
            tree.save_snapshot("s", "l").unwrap();
            // Later state: the snapshot's runs are merged away or outnumbered.
            tree.config.memtable_size = usize::MAX;
            flush_batches(&mut tree, 4..9);
            tree.insert(&Key::from([0, 1]), &Value::from([77])).unwrap();
            assert_ne!(contents(&tree), model);

            crate::fault::arm(step, 0);
            let result = tree.restore_from_snapshot("s");
            assert!(
                crate::fault::disarm() > 0,
                "{step:?}: control: it was reached"
            );
            assert!(result.is_err(), "{step:?}");
            let (k, v) = (Key::from([1]), Value::from([1]));
            for r in [
                tree.get(&k).map(drop),
                tree.range(&k, &k).map(drop),
                tree.read_view().map(drop),
                tree.insert(&k, &v),
                tree.delete(&k),
                tree.apply_batch(&[(k.clone(), v.clone())], &[]),
                tree.flush(),
                tree.save_snapshot("t", "l"),
            ] {
                assert!(
                    matches!(r, Err(Error::RestoreInProgress)),
                    "{step:?}: {r:?}"
                );
                refused += 1;
            }
            // What a restart finds, too, can be restored.
            let copy = dir.path().join("copy");
            copy_dir(&db, &copy);
            let mut reopened = LsmTree::open(&copy, quiet_config()).unwrap();
            reopened.restore_from_snapshot("s").unwrap();
            assert_eq!(contents(&reopened), model, "{step:?}: after a restart");

            tree.restore_from_snapshot("s").unwrap();
            assert_eq!(contents(&tree), model, "{step:?}: repeated");
            tree.insert(&Key::from([9, 9]), &Value::from([9])).unwrap();
            tree.flush().unwrap();
            drop(tree);
            let tree = LsmTree::open(&db, quiet_config()).unwrap();
            assert_eq!(contents(&tree).len(), model.len() + 1, "{step:?}");
        }
        assert_eq!(refused, 5 * 8);

        // A snapshot that lacks a file is refused before anything is changed.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let (mut tree, _) = tree_before_a_flush(&db);
        tree.save_snapshot("s", "l").unwrap();
        tree.insert(&Key::from([9, 9]), &Value::from([9])).unwrap();
        let before = contents(&tree);
        let id = tree.levels.iter().flat_map(|l| &l.run_ids).copied().next();
        let snap = db.join("snapshots").join("s");
        fs::remove_file(crate::run::run_bloom_path(&snap, id.unwrap())).unwrap();
        assert!(tree.restore_from_snapshot("s").is_err());
        assert_eq!(contents(&tree), before);
    }

    /// An in-place restore reads each run of the snapshot once, and the runs it
    /// keeps are read from `active/`: they outlive the snapshot.
    #[test]
    fn test_an_in_place_restore_reads_the_snapshot_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let (mut tree, model) = tree_before_a_flush(&db);
        tree.save_snapshot("s", "l").unwrap();
        let runs = tree.runs.len();
        tree.config.memtable_size = usize::MAX;
        flush_batches(&mut tree, 4..9);
        let opened = || crate::run::OPENED.with(|n| n.get());
        let before = opened();
        tree.restore_from_snapshot("s").unwrap();
        assert_eq!(opened() - before, runs);
        tree.delete_snapshot("s").unwrap();
        assert_eq!(contents(&tree), model);
    }

    /// Deleting a run reports a file that cannot be deleted, and goes on with
    /// the others. One that is not there is no error.
    #[test]
    fn test_a_run_file_that_cannot_be_deleted_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        Run::delete_files(dir.path(), 7).unwrap();
        let [data, bloom, ..] = snapshot::run_file_paths(dir.path(), 7);
        fs::create_dir(&data).unwrap();
        fs::write(&bloom, b"x").unwrap();
        assert!(Run::delete_files(dir.path(), 7).is_err());
        assert!(!bloom.exists());
    }

    /// The snapshot of a run whose file is gone is an error, never a snapshot
    /// that lacks the file and looks complete.
    #[test]
    fn test_a_snapshot_of_a_missing_run_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let mut tree = LsmTree::open(&db, quiet_config()).unwrap();
        flush_batches(&mut tree, 0..2);
        let id = *tree.runs.keys().next().unwrap();
        fs::remove_file(crate::run::run_index_path(&tree.active_dir, id)).unwrap();
        assert!(tree.save_snapshot("s", "l").is_err());
        assert!(tree.list_snapshots().is_empty());
        assert_eq!(fs::read_dir(db.join("snapshots")).unwrap().count(), 0);
    }
}

/// Property-based tests using proptest.
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    /// Strategy for generating LSM keys (1-64 bytes).
    fn arb_key() -> impl Strategy<Value = Key> {
        prop::collection::vec(any::<u8>(), 1..64).prop_map(Key::new)
    }

    /// Strategy for generating LSM values (1-256 bytes).
    fn arb_value() -> impl Strategy<Value = Value> {
        prop::collection::vec(any::<u8>(), 1..256).prop_map(Value::new)
    }

    /// Strategy for generating insert/delete operations.
    #[derive(Debug, Clone)]
    enum Op {
        Insert(Key, Value),
        Delete(Key),
    }

    fn arb_op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => (arb_key(), arb_value()).prop_map(|(k, v)| Op::Insert(k, v)),
            1 => arb_key().prop_map(Op::Delete),
        ]
    }

    /// The store of the properties that must flush and compact within one case.
    ///
    /// A case is at most 100 small entries (about 170 bytes of key and value on average), so
    /// the memtable is 512 bytes: it is flushed about every third insert, and every fourth
    /// flush is a compaction. The page is 4 KiB, which still holds the largest entry (63 + 255
    /// bytes and its framing): with the default 64 KiB every run file of a few hundred bytes
    /// was padded to 64 KiB.
    ///
    /// What a case costs is the files it creates, deletes and renames: three per run, a
    /// manifest per flush and per compaction. That is fast on Linux and slow on a busy macOS
    /// volume, so the memtable is not the 256 bytes it was, which flushed on nearly every
    /// insert.
    fn small_store_config() -> LsmConfig {
        LsmConfig {
            memtable_size: 512,
            page_size: 4096,
            fsync: false,
            ..LsmConfig::default()
        }
    }

    /// With [`small_store_config`], a workload the size of an average case still flushes
    /// and compacts several times: 48 entries of 144 bytes fill the memtable every fourth
    /// insert.
    #[test]
    fn the_small_store_flushes_and_compacts_several_times_per_case() {
        let dir = tempfile::tempdir().unwrap();
        let mut tree = LsmTree::open(dir.path(), small_store_config()).unwrap();
        let first_run = tree.next_run_id;

        for i in 0..48u8 {
            let mut key = vec![0u8; 16];
            key[0] = i;
            tree.insert(&Key::new(key), &Value::new(vec![i; 128]))
                .unwrap();
        }

        // Every run written, by a flush or by a compaction, takes the next id.
        let written = tree.next_run_id - first_run;
        let live: u64 = tree.levels.iter().map(|l| l.num_runs() as u64).sum();
        // Runs that are no longer in a level were merged away by a compaction, four at a time.
        let merged_away = written - live;
        assert!(
            written >= 12,
            "{written} runs written for 48 inserts: the memtable is hardly ever flushed"
        );
        assert!(
            merged_away >= 8,
            "{merged_away} runs merged away ({written} written, {live} live): \
             fewer than two compactions"
        );
        assert!(
            tree.levels.iter().skip(1).any(|l| !l.is_empty()),
            "no run below level 0"
        );
        for i in 0..48u8 {
            let mut key = vec![0u8; 16];
            key[0] = i;
            assert_eq!(
                tree.get(&Key::new(key))
                    .unwrap()
                    .map(|v| v.as_bytes().to_vec()),
                Some(vec![i; 128])
            );
        }
    }

    /// Every inserted key can be read back unless subsequently deleted.
    fn insert_then_get(entries: Vec<(Key, Value)>) -> std::result::Result<(), TestCaseError> {
        let dir = tempfile::tempdir().unwrap();
        let config = small_store_config();
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        for (key, value) in &entries {
            tree.insert(key, value).unwrap();
        }

        // The last write for each key should be readable
        let mut expected: std::collections::HashMap<Vec<u8>, Vec<u8>> =
            std::collections::HashMap::new();
        for (key, value) in &entries {
            expected.insert(key.as_bytes().to_vec(), value.as_bytes().to_vec());
        }

        for (key_bytes, val_bytes) in &expected {
            let result = tree.get(&Key::new(key_bytes.clone())).unwrap();
            prop_assert!(result.is_some());
            let got = result.unwrap();
            prop_assert_eq!(got.as_bytes(), val_bytes.as_slice());
        }
        Ok(())
    }

    /// Applying a random sequence of operations yields a consistent state.
    fn random_ops_consistent(ops: Vec<Op>) -> std::result::Result<(), TestCaseError> {
        let dir = tempfile::tempdir().unwrap();
        let config = small_store_config();
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        // Track expected state
        let mut expected: std::collections::HashMap<Vec<u8>, Vec<u8>> =
            std::collections::HashMap::new();

        for op in &ops {
            match op {
                Op::Insert(key, value) => {
                    tree.insert(key, value).unwrap();
                    expected.insert(key.as_bytes().to_vec(), value.as_bytes().to_vec());
                }
                Op::Delete(key) => {
                    tree.delete(key).unwrap();
                    expected.remove(key.as_bytes());
                }
            }
        }

        // Verify state matches expected
        for (key_bytes, val_bytes) in &expected {
            let result = tree.get(&Key::new(key_bytes.clone())).unwrap();
            prop_assert!(result.is_some(), "key {:?} missing", key_bytes);
            let got = result.unwrap();
            prop_assert_eq!(got.as_bytes(), val_bytes.as_slice());
        }
        Ok(())
    }

    /// The properties that write many files, with the cases of one property test spread over
    /// four, which the test runner runs side by side: on a busy volume the 256 cases of one test
    /// took more than the 240 s that a test is given.
    fn a_quarter_of_the_cases() -> ProptestConfig {
        let all = ProptestConfig::default();
        ProptestConfig {
            cases: all.cases.div_ceil(4),
            ..all
        }
    }

    macro_rules! in_quarters {
        ($($quarter:ident)*) => {$(
            mod $quarter {
                use super::*;

                proptest! {
                    #![proptest_config(a_quarter_of_the_cases())]

                    #[test]
                    fn prop_insert_then_get(
                        entries in prop::collection::vec((arb_key(), arb_value()), 1..50)
                    ) {
                        insert_then_get(entries)?;
                    }

                    #[test]
                    fn prop_random_ops_consistent(
                        ops in prop::collection::vec(arb_op(), 1..100)
                    ) {
                        random_ops_consistent(ops)?;
                    }
                }
            }
        )*};
    }

    in_quarters!(first_quarter second_quarter third_quarter fourth_quarter);

    proptest! {
        /// Property: deleting a key makes it unreadable.
        #[test]
        fn prop_delete_removes_key(
            key in arb_key(),
            value in arb_value()
        ) {
            let dir = tempfile::tempdir().unwrap();
            let config = LsmConfig {
                memtable_size: 4096,
                fsync: false,
                ..LsmConfig::default()
            };
            let mut tree = LsmTree::open(dir.path(), config).unwrap();

            tree.insert(&key, &value).unwrap();
            prop_assert!(tree.get(&key).unwrap().is_some());

            tree.delete(&key).unwrap();
            prop_assert!(tree.get(&key).unwrap().is_none());
        }

        /// Property: range scan returns sorted, deduplicated results.
        #[test]
        fn prop_range_sorted(
            entries in prop::collection::vec((arb_key(), arb_value()), 1..30)
        ) {
            let dir = tempfile::tempdir().unwrap();
            let config = small_store_config();
            let mut tree = LsmTree::open(dir.path(), config).unwrap();

            for (key, value) in &entries {
                tree.insert(key, value).unwrap();
            }

            let start = Key::from([0u8; 0]);
            let end = Key::from([0xFFu8; 64]);
            let results: Vec<_> = tree.range(&start, &end).unwrap().collect();

            // Verify sorted order
            for window in results.windows(2) {
                prop_assert!(window[0].0 <= window[1].0);
            }

            // Verify no duplicate keys
            for window in results.windows(2) {
                prop_assert!(window[0].0 != window[1].0);
            }
        }

        /// Property: what was flushed is read back unchanged after a crash.
        #[test]
        fn prop_a_flushed_store_reopens_with_the_same_contents(
            entries in prop::collection::vec((arb_key(), arb_value()), 1..20)
        ) {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().to_path_buf();

            {
                let config = LsmConfig {
                    memtable_size: 100 * 1024 * 1024, // Large — no flush
                    fsync: false,
                    ..LsmConfig::default()
                };
                let mut tree = LsmTree::open(&db_path, config).unwrap();
                for (key, value) in &entries {
                    tree.insert(key, value).unwrap();
                }
                tree.flush().unwrap();
                // Drop = simulated crash
            }

            // Recover
            let config = LsmConfig {
                memtable_size: 100 * 1024 * 1024,
                fsync: false,
                ..LsmConfig::default()
            };
            let tree = LsmTree::open(&db_path, config).unwrap();

            // Last-write-wins expected state
            let mut expected: std::collections::HashMap<Vec<u8>, Vec<u8>> =
                std::collections::HashMap::new();
            for (key, value) in &entries {
                expected.insert(key.as_bytes().to_vec(), value.as_bytes().to_vec());
            }

            for (key_bytes, val_bytes) in &expected {
                let result = tree.get(&Key::new(key_bytes.clone())).unwrap();
                prop_assert!(result.is_some(), "lost key {:?}", key_bytes);
                let got = result.unwrap();
                prop_assert_eq!(got.as_bytes(), val_bytes.as_slice());
            }
        }

        /// Property: page encode/decode roundtrip preserves entries exactly.
        #[test]
        fn prop_page_roundtrip(
            entries in prop::collection::vec(
                (arb_key(), prop::option::of(arb_value())),
                1..10
            )
        ) {
            use crate::sstable::page::Page;
            // Sort entries by key (pages require sorted entries)
            let mut sorted = entries;
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            sorted.dedup_by(|a, b| a.0 == b.0);

            let page = Page { entries: sorted.clone() };

            // Only test if entries fit in a page
            let total_size: usize = sorted.iter()
                .map(|(k, v)| Page::entry_size(k, v))
                .sum();
            if total_size <= 4096 - 8 {
                let encoded = page.encode(4096).unwrap();
                let decoded = Page::decode(&encoded).unwrap();
                prop_assert_eq!(decoded.entries.len(), sorted.len());
                for (i, (dk, dv)) in decoded.entries.iter().enumerate() {
                    prop_assert_eq!(dk, &sorted[i].0);
                    prop_assert_eq!(dv, &sorted[i].1);
                }
            }
        }

        /// Property: bloom filter has zero false negatives.
        #[test]
        fn prop_bloom_no_false_negatives(
            keys in prop::collection::vec(arb_key(), 1..100)
        ) {
            let mut bloom = crate::bloom::BloomFilter::new(keys.len(), 10);
            for key in &keys {
                bloom.insert(key);
            }
            for key in &keys {
                prop_assert!(bloom.may_contain(key));
            }
        }
    }
}

/// High-volume stress tests simulating Cardano UTxO workloads.
///
/// These tests use 36-byte keys (matching Cardano TransactionInput encoding:
/// 32-byte tx hash + 4-byte index BE) and ~200-byte values (matching bincode-
/// serialized TransactionOutput). They exercise compaction, merge, snapshots,
/// and range scans at a scale closer to production (tens of thousands of entries).
#[cfg(test)]
mod stress_tests {
    use super::*;
    use std::collections::HashMap as StdHashMap;

    /// Generate a Cardano-like UTxO key: 32 bytes of tx hash + 4 bytes of index.
    fn utxo_key(tx_hash_seed: u32, index: u32) -> Key {
        let mut buf = [0u8; 36];
        // Simulate a tx hash by repeating the seed
        let seed_bytes = tx_hash_seed.to_be_bytes();
        for i in 0..8 {
            buf[i * 4..(i + 1) * 4].copy_from_slice(&seed_bytes);
        }
        buf[32..36].copy_from_slice(&index.to_be_bytes());
        Key::from(buf)
    }

    /// Generate a Cardano-like UTxO value (~200 bytes).
    fn utxo_value(seed: u32) -> Value {
        let mut buf = vec![0u8; 200];
        let seed_bytes = seed.to_be_bytes();
        for chunk in buf.chunks_mut(4) {
            let len = chunk.len().min(4);
            chunk[..len].copy_from_slice(&seed_bytes[..len]);
        }
        Value::from(buf)
    }

    /// Simulate a Cardano block application: consume N inputs, produce M outputs.
    /// Returns the new UTxO entries created.
    fn apply_block(
        tree: &mut LsmTree,
        block_num: u32,
        inputs_to_consume: &[(Key, Value)],
        num_outputs: u32,
    ) -> Vec<(Key, Value)> {
        // Delete consumed inputs
        for (key, _) in inputs_to_consume {
            tree.delete(key).unwrap();
        }

        // Create new outputs
        let mut new_entries = Vec::new();
        for idx in 0..num_outputs {
            let key = utxo_key(block_num, idx);
            let value = utxo_value(block_num * 1000 + idx);
            tree.insert(&key, &value).unwrap();
            new_entries.push((key, value));
        }

        new_entries
    }

    /// 50K-entry UTxO stress test with interleaved inserts, deletes, and compactions.
    ///
    /// Simulates 5,000 blocks each consuming 2 UTxOs and producing 3 UTxOs,
    /// resulting in a net growth of ~5,000 live UTxO entries with ~10,000 tombstones
    /// that must be correctly handled during compaction.
    #[test]
    fn test_utxo_workload_50k_entries() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 256 * 1024, // 256 KB — forces frequent flushes
            block_cache_size: 4 * 1024 * 1024,
            bloom_filter_bits_per_key: 10,
            size_ratio: 4,
            page_size: 4096,
            merge_work_per_write: 4 * 1024,
            fsync: false,
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        // Track the live UTxO set as ground truth
        let mut live_utxos: StdHashMap<Vec<u8>, Vec<u8>> = StdHashMap::new();

        // Genesis: create 100 initial UTxOs
        for i in 0u32..100 {
            let key = utxo_key(0, i);
            let value = utxo_value(i);
            tree.insert(&key, &value).unwrap();
            live_utxos.insert(key.as_bytes().to_vec(), value.as_bytes().to_vec());
        }

        // Simulate 5,000 blocks
        for block in 1u32..=5000 {
            // Pick 2 random UTxOs to consume (use deterministic selection)
            let live_keys: Vec<Vec<u8>> = live_utxos.keys().cloned().collect();
            let mut to_consume = Vec::new();

            if live_keys.len() >= 2 {
                let idx1 = (block as usize * 7) % live_keys.len();
                let idx2 = (block as usize * 13 + 3) % live_keys.len();
                // Avoid consuming same UTxO twice
                let idx2 = if idx2 == idx1 {
                    (idx2 + 1) % live_keys.len()
                } else {
                    idx2
                };

                for &idx in &[idx1, idx2] {
                    let key_bytes = &live_keys[idx];
                    let val_bytes = live_utxos.get(key_bytes).unwrap().clone();
                    to_consume.push((Key::new(key_bytes.clone()), Value::new(val_bytes)));
                }
            }

            // Apply block: consume inputs, produce 3 outputs
            let new_entries = apply_block(&mut tree, block, &to_consume, 3);

            // Update ground truth
            for (key, _) in &to_consume {
                live_utxos.remove(key.as_bytes());
            }
            for (key, value) in &new_entries {
                live_utxos.insert(key.as_bytes().to_vec(), value.as_bytes().to_vec());
            }
        }

        // Verify: every live UTxO should be readable
        let mut missing = 0;
        let mut wrong = 0;
        for (key_bytes, expected_val) in &live_utxos {
            match tree.get(&Key::new(key_bytes.clone())).unwrap() {
                Some(val) => {
                    if val.as_bytes() != expected_val.as_slice() {
                        wrong += 1;
                    }
                }
                None => missing += 1,
            }
        }
        assert_eq!(
            missing,
            0,
            "{missing} live UTxOs missing from LSM tree (out of {})",
            live_utxos.len()
        );
        assert_eq!(
            wrong,
            0,
            "{wrong} live UTxOs have wrong values (out of {})",
            live_utxos.len()
        );

        // Verify: range scan returns correct count
        let start = Key::from([0u8; 0]);
        let end = Key::from([0xFFu8; 36]);
        let range_count = tree.range(&start, &end).unwrap().count();
        assert_eq!(
            range_count,
            live_utxos.len(),
            "range scan returned {range_count} entries but expected {}",
            live_utxos.len()
        );

        // Final count check
        eprintln!(
            "Stress test passed: {} live UTxOs verified, range scan count matches",
            live_utxos.len()
        );
    }

    /// Snapshot consistency test: save snapshot mid-workload, verify it's frozen.
    #[test]
    fn test_snapshot_consistency_under_load() {
        let dir = tempfile::tempdir().unwrap();
        let config = LsmConfig {
            memtable_size: 4096,
            fsync: false,
            ..LsmConfig::default()
        };
        let mut tree = LsmTree::open(dir.path(), config).unwrap();

        // Insert initial data
        for i in 0u32..500 {
            let key = utxo_key(i, 0);
            let value = utxo_value(i);
            tree.insert(&key, &value).unwrap();
        }

        // Save snapshot
        tree.save_snapshot("epoch-100", "epoch100").unwrap();

        // Continue modifying (these changes should NOT affect the snapshot)
        for i in 500u32..1000 {
            let key = utxo_key(i, 0);
            let value = utxo_value(i);
            tree.insert(&key, &value).unwrap();
        }
        // Delete some of the original entries
        for i in 0u32..100 {
            tree.delete(&utxo_key(i, 0)).unwrap();
        }

        // Open snapshot in a separate directory and verify it has exactly
        // the 500 entries from before the snapshot, not the modified state
        let dir2 = tempfile::tempdir().unwrap();
        let snap_src = dir.path().join("snapshots");
        let snap_dst = dir2.path().join("snapshots");
        copy_dir_recursive(&snap_src, &snap_dst).unwrap();

        let snap_tree = LsmTree::open_snapshot(dir2.path(), "epoch-100").unwrap();

        // Snapshot should have all 500 original entries
        for i in 0u32..500 {
            let key = utxo_key(i, 0);
            let result = snap_tree.get(&key).unwrap();
            assert!(
                result.is_some(),
                "snapshot missing key for tx_hash_seed={i}"
            );
        }

        // Snapshot should NOT have the 500 entries added after snapshot
        for i in 500u32..1000 {
            let key = utxo_key(i, 0);
            let result = snap_tree.get(&key).unwrap();
            assert!(
                result.is_none(),
                "snapshot should not contain post-snapshot key for tx_hash_seed={i}"
            );
        }
    }

    /// Recursive directory copy helper.
    fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
        if !src.exists() {
            return Ok(());
        }
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());
            if src_path.is_dir() {
                copy_dir_recursive(&src_path, &dst_path)?;
            } else {
                std::fs::copy(&src_path, &dst_path)?;
            }
        }
        Ok(())
    }
}

/// Mainnet-scale stress tests gated behind the `large-tests` feature flag.
///
/// These tests operate on 100K-1M entry datasets matching Cardano mainnet UTxO
/// dimensions (36-byte keys, 200-byte values) and verify correctness across
/// compaction, tombstone cleanup, range scans, and the restore after a crash at scale.
///
/// Run with: `cargo test -p dugite-lsm --features large-tests -- mainnet_scale`
#[cfg(all(test, feature = "large-tests"))]
mod mainnet_scale_tests {
    use super::*;

    // ---------------------------------------------------------------------------
    // Shared helpers
    // ---------------------------------------------------------------------------

    /// LsmConfig tuned for mainnet-scale tests.
    ///
    /// 16 MB memtable keeps individual flush batches small enough to trigger
    /// multiple compaction rounds within the test, exercising the full L0→Ln
    /// promotion pipeline. Size ratio of 4 matches cardano-node's lsm-tree
    /// default.
    fn mainnet_config() -> LsmConfig {
        LsmConfig {
            memtable_size: 16 * 1024 * 1024, // 16 MB — triggers frequent flushes
            block_cache_size: 64 * 1024 * 1024, // 64 MB cache
            bloom_filter_bits_per_key: 10,
            size_ratio: 4,
            page_size: 65536,
            fsync: true,
            ..LsmConfig::default()
        }
    }

    /// Derive a deterministic 36-byte Cardano UTxO key from a u64 seed.
    ///
    /// Layout: 32-byte tx hash (derived from seed via a simple LCG mix) followed
    /// by a 4-byte output index in big-endian, matching the natural binary
    /// encoding of `TransactionInput { tx_hash: Hash32, index: u32 }`.
    fn utxo_key(seed: u64) -> Key {
        let mut buf = [0u8; 36];
        // Mix seed into a 32-byte pseudo-hash using a well-known LCG multiplier
        // (Knuth multiplicative hash). Each 8-byte word is independent so the
        // resulting bytes have good bit-dispersion across the key space.
        let h0 = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let h1 = seed.wrapping_mul(0x6c62_272e_07bb_0142);
        let h2 = seed.wrapping_mul(0xb881_4c4b_3757_c2b7);
        let h3 = seed.wrapping_mul(0x517c_c1b7_2722_0a95);
        buf[0..8].copy_from_slice(&h0.to_be_bytes());
        buf[8..16].copy_from_slice(&h1.to_be_bytes());
        buf[16..24].copy_from_slice(&h2.to_be_bytes());
        buf[24..32].copy_from_slice(&h3.to_be_bytes());
        // Output index: the lower 32 bits of the seed (deterministic but varied)
        buf[32..36].copy_from_slice(&(seed as u32).to_be_bytes());
        Key::from(buf)
    }

    /// Build a 200-byte Cardano-like UTxO value from a u64 seed.
    ///
    /// The value simulates the bincode encoding of a `TransactionOutput`:
    /// - bytes 0–7:  lovelace amount (seed-derived)
    /// - bytes 8–39: payment credential hash (seed-mixed)
    /// - bytes 40–71: staking credential hash (seed-mixed)
    /// - bytes 72–199: datum / script ref placeholder (seed-filled)
    fn utxo_value(seed: u64) -> Value {
        let mut buf = vec![0u8; 200];
        let lovelace = seed.wrapping_mul(1_000_000).wrapping_add(1_500_000);
        buf[0..8].copy_from_slice(&lovelace.to_be_bytes());
        // Fill credential fields with a deterministic mix of the seed
        let cred = seed.wrapping_mul(0xdead_beef_cafe_babe);
        for (i, chunk) in buf[8..200].chunks_mut(8).enumerate() {
            let word = cred
                .wrapping_add(i as u64)
                .wrapping_mul(0x517c_c1b7_2722_0a95);
            let len = chunk.len().min(8);
            chunk[..len].copy_from_slice(&word.to_be_bytes()[..len]);
        }
        Value::from(buf)
    }

    /// Minimal xorshift64 PRNG for reproducible random sampling without pulling
    /// in a crate. Initial state must be non-zero.
    fn next_rand(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    // ---------------------------------------------------------------------------
    // Test 1: 1M insert + point-read sample
    // ---------------------------------------------------------------------------

    /// Insert 1M synthetic UTxO entries, flush, compact, then verify a random
    /// sample of 1000 keys are all readable with correct values.
    ///
    /// Correctness invariants exercised:
    /// - All keys survive multiple memtable flushes.
    /// - Bloom filters do not produce false negatives.
    /// - Compaction merges runs without data loss.
    /// - Point reads return byte-exact values after compaction.
    #[test]
    fn test_mainnet_scale_insert_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut tree = LsmTree::open(dir.path(), mainnet_config()).unwrap();

        const TOTAL: u64 = 100_000;

        // Insert all entries. The 16 MB memtable holds roughly 3,000–4,000
        // 236-byte entries (key+value+overhead) before flushing, so we expect
        // ~25 flushes and at least one compaction round over 100K inserts.
        eprintln!("[test_mainnet_scale_insert_read] inserting {TOTAL} entries...");
        for seed in 0..TOTAL {
            let k = utxo_key(seed);
            let v = utxo_value(seed);
            tree.insert(&k, &v).unwrap();
        }

        // Explicit flush to push any residual memtable data to disk.
        tree.flush().unwrap();
        eprintln!("[test_mainnet_scale_insert_read] flush complete, sampling 1000 keys...");

        // Sample 1000 pseudo-random keys and verify each one is readable
        // with the exact value we inserted. Seed chosen for reproducibility.
        let mut rng_state: u64 = 0xdeadbeef_cafebabe;
        let mut verified = 0usize;
        for _ in 0..1000 {
            let seed = next_rand(&mut rng_state) % TOTAL;
            let k = utxo_key(seed);
            let expected_v = utxo_value(seed);
            let result = tree.get(&k).unwrap();
            assert!(
                result.is_some(),
                "key missing after {TOTAL} inserts: seed={seed}"
            );
            assert_eq!(
                result.unwrap().as_bytes(),
                expected_v.as_bytes(),
                "wrong value for seed={seed}"
            );
            verified += 1;
        }

        eprintln!("[test_mainnet_scale_insert_read] verified {verified}/1000 sampled keys — PASS");
    }

    // ---------------------------------------------------------------------------
    // Test 2: delete amplification + tombstone cleanup
    // ---------------------------------------------------------------------------

    /// Insert 100K entries, delete 80K (simulating a heavy epoch-turnover
    /// churn at the same 80% ratio mainnet exhibits), then verify:
    ///   1. All 20K surviving entries are readable.
    ///   2. A full range scan returns exactly 20K entries (tombstones cleaned).
    ///   3. All deleted keys return None (no resurrection from stale runs).
    ///
    /// This tests that compaction correctly merges tombstones with the entries
    /// they shadow, eliminating ghost reads and inflated range-scan counts.
    /// 80% delete ratio is representative of high-churn epochs on mainnet
    /// where many UTxOs are consumed within the same epoch they are created.
    #[test]
    fn test_mainnet_scale_delete_amplification() {
        let dir = tempfile::tempdir().unwrap();
        let mut tree = LsmTree::open(dir.path(), mainnet_config()).unwrap();

        const TOTAL: u64 = 100_000;
        const DELETED: u64 = 80_000; // 80% churn
        const REMAINING: u64 = TOTAL - DELETED;

        // Phase 1: Insert all 100K entries.
        eprintln!("[test_mainnet_scale_delete_amplification] inserting {TOTAL} entries...");
        for seed in 0..TOTAL {
            let k = utxo_key(seed);
            let v = utxo_value(seed);
            tree.insert(&k, &v).unwrap();
        }
        tree.flush().unwrap();
        eprintln!("[test_mainnet_scale_delete_amplification] insert flush complete");

        // Phase 2: Delete the first DELETED entries (seeds 0..DELETED).
        // This simulates consuming UTxOs as transaction inputs during an epoch.
        eprintln!("[test_mainnet_scale_delete_amplification] deleting {DELETED} entries...");
        for seed in 0..DELETED {
            let k = utxo_key(seed);
            tree.delete(&k).unwrap();
        }
        tree.flush().unwrap();
        eprintln!("[test_mainnet_scale_delete_amplification] delete flush complete");

        // Phase 3: Verify surviving entries (seeds DELETED..TOTAL) are readable.
        eprintln!(
            "[test_mainnet_scale_delete_amplification] verifying surviving {REMAINING} entries..."
        );
        let mut missing = 0usize;
        let mut wrong = 0usize;
        for seed in DELETED..TOTAL {
            let k = utxo_key(seed);
            let expected_v = utxo_value(seed);
            match tree.get(&k).unwrap() {
                Some(v) => {
                    if v.as_bytes() != expected_v.as_bytes() {
                        wrong += 1;
                    }
                }
                None => missing += 1,
            }
        }
        assert_eq!(
            missing, 0,
            "{missing} surviving UTxOs missing from tree (out of {REMAINING})"
        );
        assert_eq!(
            wrong, 0,
            "{wrong} surviving UTxOs have wrong values (out of {REMAINING})"
        );

        // Phase 4: Verify deleted entries return None (no resurrection).
        // Sample 1K deleted keys rather than all DELETED to keep runtime bounded.
        eprintln!(
            "[test_mainnet_scale_delete_amplification] verifying 1K deleted keys return None..."
        );
        let mut rng_state: u64 = 0xfeedface_deadc0de;
        for _ in 0..1_000 {
            let seed = next_rand(&mut rng_state) % DELETED;
            let k = utxo_key(seed);
            assert!(
                tree.get(&k).unwrap().is_none(),
                "deleted key resurrected: seed={seed}"
            );
        }

        // Phase 5: Full range scan must return exactly REMAINING entries.
        // Use the byte-extremes of the 36-byte key space as the scan bounds.
        eprintln!("[test_mainnet_scale_delete_amplification] range scanning for exact count...");
        let start = Key::from(vec![0x00u8; 36]);
        let end = Key::from(vec![0xFFu8; 36]);
        let count = tree.range(&start, &end).unwrap().count();
        assert_eq!(
            count, REMAINING as usize,
            "range scan returned {count} entries but expected {REMAINING} after deletes"
        );

        eprintln!("[test_mainnet_scale_delete_amplification] {REMAINING} entries confirmed — PASS");
    }

    // ---------------------------------------------------------------------------
    // Test 3: a crash and the restore after it at 100K scale
    // ---------------------------------------------------------------------------

    /// 100K entries in a snapshot, later writes in a run and in the memtable, then a
    /// crash. The restore a start does gives exactly the 100K entries.
    #[test]
    fn test_mainnet_scale_restore_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        const TOTAL: u64 = 100_000;
        {
            let mut tree = LsmTree::open(dir.path(), mainnet_config()).unwrap();
            for seed in 0..TOTAL {
                tree.insert(&utxo_key(seed), &utxo_value(seed)).unwrap();
            }
            tree.save_snapshot("s", "l").unwrap();
            for seed in 0..1_000 {
                tree.delete(&utxo_key(seed)).unwrap();
                tree.insert(&utxo_key(TOTAL + seed), &utxo_value(seed))
                    .unwrap();
                if seed == 500 {
                    tree.flush().unwrap();
                }
            }
            // Dropped without a flush: the crash.
        }
        let mut tree = LsmTree::open(dir.path(), mainnet_config()).unwrap();
        assert!(
            tree.get(&utxo_key(TOTAL)).unwrap().is_some(),
            "control: the live state is ahead of the snapshot"
        );
        tree.restore_from_snapshot("s").unwrap();
        for seed in 0..TOTAL {
            let got = tree.get(&utxo_key(seed)).unwrap();
            assert_eq!(got, Some(utxo_value(seed)), "entry {seed}");
        }
        for seed in 0..1_000 {
            let got = tree.get(&utxo_key(TOTAL + seed)).unwrap();
            assert_eq!(got, None, "later entry {seed}");
        }
    }
}

/// Compaction against a large base: the shape a synced UTxO store has, with
/// small flushes (one per store snapshot) on top of a base from the sync.
#[cfg(test)]
mod levelling_tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    fn key(n: u64) -> Key {
        Key::new(n.to_be_bytes().to_vec())
    }

    fn value(n: u64, generation: u64) -> Value {
        Value::new([n.to_le_bytes(), generation.to_le_bytes()].concat())
    }

    fn config() -> LsmConfig {
        LsmConfig {
            memtable_size: 64 * 1024 * 1024,
            block_cache_size: 4 * 1024 * 1024,
            bloom_filter_bits_per_key: 10,
            size_ratio: 4,
            // `open_snapshot` reads with the default page size.
            fsync: false,
            ..LsmConfig::default()
        }
    }

    fn assert_matches(tree: &LsmTree, model: &BTreeMap<u64, u64>, deleted: &[u64], what: &str) {
        for (n, generation) in model {
            assert_eq!(
                tree.get(&key(*n)).unwrap(),
                Some(value(*n, *generation)),
                "{what}: key {n}"
            );
        }
        for n in deleted {
            assert_eq!(tree.get(&key(*n)).unwrap(), None, "{what}: deleted key {n}");
        }
        let scanned: Vec<(Key, Value)> = tree
            .range(&Key::new(vec![]), &Key::new(vec![0xff; 16]))
            .unwrap()
            .collect();
        let expected: Vec<(Key, Value)> = model
            .iter()
            .map(|(n, g)| (key(*n), value(*n, *g)))
            .collect();
        assert_eq!(scanned, expected, "{what}: full scan");
    }

    /// The last level's run (the base) is rewritten only once the data
    /// merging into it is at least 1/T of it. Until then it moves down a
    /// level and the merges stay above it, so the tree grows levels instead
    /// of rewriting the base every T flushes. Reads, deletes, the manifest
    /// and snapshots stay correct throughout.
    #[test]
    fn small_flushes_over_a_large_base_rewrite_it_rarely() {
        let dir = tempfile::tempdir().unwrap();
        // Which runs are merged is asked here, not how fast. Flushes as small as these
        // would come several to a merge, so each does its merges to the end.
        let config = || LsmConfig {
            merge_work_per_write: usize::MAX,
            ..config()
        };
        let mut tree = LsmTree::open(dir.path(), config()).unwrap();
        let mut model: BTreeMap<u64, u64> = BTreeMap::new();
        let base_size = 20_000u64;
        for n in 0..base_size {
            tree.insert(&key(n), &value(n, 0)).unwrap();
            model.insert(n, 0);
        }
        tree.flush().unwrap();
        let base_run = |tree: &LsmTree| -> u64 {
            *tree
                .levels
                .iter()
                .rev()
                .find(|l| !l.is_empty())
                .unwrap()
                .run_ids
                .last()
                .unwrap()
        };
        let first_base = base_run(&tree);

        let mut deleted = Vec::new();
        let mut next = base_size;
        let mut base_ids = vec![first_base];
        let mut max_levels = tree.levels.len();
        let mut snapshot_model = None;
        let flushes = 120u64;
        for f in 1..=flushes {
            // A block's worth of churn: spend base entries, overwrite some,
            // create new ones.
            for i in 0..40 {
                let spent = (f * 97 + i * 13) % base_size;
                if model.remove(&spent).is_some() {
                    tree.delete(&key(spent)).unwrap();
                    deleted.push(spent);
                }
                let rewritten = (f * 31 + i * 7 + 5) % base_size;
                if model.contains_key(&rewritten) {
                    tree.insert(&key(rewritten), &value(rewritten, f)).unwrap();
                    model.insert(rewritten, f);
                }
                tree.insert(&key(next), &value(next, f)).unwrap();
                model.insert(next, f);
                next += 1;
            }
            tree.flush().unwrap();
            max_levels = max_levels.max(tree.levels.len());
            let id = base_run(&tree);
            if base_ids.last() != Some(&id) {
                base_ids.push(id);
            }
            if f == flushes / 2 {
                tree.save_snapshot("mid", "mid").unwrap();
                snapshot_model = Some((model.clone(), deleted.clone()));
            }
        }
        deleted.retain(|n| !model.contains_key(n));

        assert!(max_levels > 2, "the tree grows past two levels");
        // 120 flushes of about 120 entries over a 20 000-entry base: a
        // handful of base rewrites (4 at the time of writing), against one
        // per T (=4) flushes, 30, before.
        assert!(
            base_ids.len() <= 7,
            "the base was rewritten {} times in {flushes} flushes",
            base_ids.len() - 1
        );
        assert_matches(&tree, &model, &deleted, "live");

        drop(tree);
        let reopened = LsmTree::open(dir.path(), config()).unwrap();
        assert_matches(&reopened, &model, &deleted, "reopened");
        drop(reopened);

        let (snap_model, mut snap_deleted) = snapshot_model.unwrap();
        snap_deleted.retain(|n| !snap_model.contains_key(n));
        let snap = LsmTree::open_snapshot(dir.path(), "mid").unwrap();
        assert_matches(&snap, &snap_model, &snap_deleted, "snapshot");
    }

    /// The oldest run was written by a merge with nothing below it, so it holds
    /// no tombstone. (A run of level 0 is a flush, which writes them all.)
    fn assert_the_oldest_run_has_no_tombstone(tree: &LsmTree) {
        let oldest = tree.levels.iter().skip(1).rev().find(|l| !l.is_empty());
        if let Some(level) = oldest {
            let entries = tree.runs[&level.run_ids[0]].scan_all().unwrap();
            let gone = entries.iter().filter(|(_, v)| v.is_none()).count();
            assert_eq!(gone, 0, "tombstones in the run of level {}", level.number);
        }
    }

    /// Outputs that are created and spent before the first merge leave nothing
    /// behind, and a snapshot from before they were spent still has them.
    #[test]
    fn dropping_tombstones_changes_no_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut tree = LsmTree::open(dir.path(), config()).unwrap();
        let before: BTreeMap<u64, u64> = (0..100).map(|n| (n, 0)).collect();
        for n in before.keys() {
            tree.insert(&key(*n), &value(*n, 0)).unwrap();
        }
        tree.save_snapshot("before", "").unwrap();

        let after: BTreeMap<u64, u64> = (90..100).map(|n| (n, 0)).collect();
        let spent: Vec<u64> = (0..90).collect();
        for part in spent.chunks(30) {
            for n in part {
                tree.delete(&key(*n)).unwrap();
            }
            tree.flush().unwrap();
        }
        assert_eq!(tree.timings().compaction.read().count, 1);
        let entries: usize = tree.runs.values().map(|r| r.entry_count).sum();
        assert_eq!(entries, after.len(), "only the live outputs are stored");
        assert_matches(&tree, &after, &spent, "after the merge");
        tree.save_snapshot("after", "").unwrap();

        for (name, model, gone) in [("before", &before, &[][..]), ("after", &after, &spent[..])] {
            tree.restore_from_snapshot(name).unwrap();
            assert_matches(&tree, model, gone, name);
            drop(tree);
            tree = LsmTree::open(dir.path(), config()).unwrap();
            assert_matches(&tree, model, gone, &format!("{name}, reopened"));
        }
    }

    #[derive(Clone, Debug)]
    enum Op {
        /// Write `len` keys from `from` on, which wrap around.
        Insert {
            from: u64,
            len: u64,
        },
        Delete {
            from: u64,
            len: u64,
        },
        Flush,
        Save(u8),
        Restore(u8),
        /// Stop cleanly and open again.
        Reopen,
        /// Stop and start from a snapshot.
        OpenSnapshot(u8),
    }

    const KEYS: u64 = 64;

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            // Few keys mostly, all of them now and then: that makes a last run
            // which is too large for the next merges.
            4 => (0..KEYS, 1..6u64).prop_map(|(from, len)| Op::Insert { from, len }),
            1 => Just(Op::Insert { from: 0, len: KEYS }),
            6 => (0..KEYS, 1..10u64).prop_map(|(from, len)| Op::Delete { from, len }),
            8 => Just(Op::Flush),
            1 => (0..2u8).prop_map(Op::Save),
            1 => (0..2u8).prop_map(Op::Restore),
            1 => Just(Op::Reopen),
            1 => (0..2u8).prop_map(Op::OpenSnapshot),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// A deleted key stays deleted, whatever is flushed, merged, saved,
        /// restored and reopened: the tree always holds what a map holds.
        #[test]
        fn a_deleted_key_never_comes_back(
            size_ratio in 2..5usize,
            ops in prop::collection::vec(op(), 1..120),
        ) {
            let config = || LsmConfig { size_ratio, ..config() };
            let dir = tempfile::tempdir().unwrap();
            let mut tree = LsmTree::open(dir.path(), config()).unwrap();
            let mut model = BTreeMap::new();
            let mut saved: BTreeMap<u8, BTreeMap<u64, u64>> = BTreeMap::new();
            for (generation, op) in (0u64..).zip(ops) {
                match op {
                    Op::Insert { from, len } => for n in from..from + len {
                        let n = n % KEYS;
                        tree.insert(&key(n), &value(n, generation)).unwrap();
                        model.insert(n, generation);
                    },
                    Op::Delete { from, len } => for n in from..from + len {
                        tree.delete(&key(n % KEYS)).unwrap();
                        model.remove(&(n % KEYS));
                    },
                    Op::Flush => tree.flush().unwrap(),
                    Op::Save(s) => {
                        tree.save_snapshot(&s.to_string(), "").unwrap();
                        saved.insert(s, model.clone());
                    }
                    Op::Restore(s) => if let Some(m) = saved.get(&s) {
                        tree.restore_from_snapshot(&s.to_string()).unwrap();
                        model = m.clone();
                    },
                    Op::Reopen => {
                        tree.flush().unwrap();
                        drop(tree);
                        tree = LsmTree::open(dir.path(), config()).unwrap();
                    }
                    Op::OpenSnapshot(s) => if let Some(m) = saved.get(&s) {
                        drop(tree);
                        // It opens with the default configuration.
                        drop(LsmTree::open_snapshot(dir.path(), &s.to_string()).unwrap());
                        tree = LsmTree::open(dir.path(), config()).unwrap();
                        model = m.clone();
                    },
                }
                let gone: Vec<u64> = (0..KEYS).filter(|n| !model.contains_key(n)).collect();
                assert_matches(&tree, &model, &gone, "after an operation");
                assert_the_oldest_run_has_no_tombstone(&tree);
            }
        }
    }
}
