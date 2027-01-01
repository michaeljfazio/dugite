#![allow(dead_code)] // Internal crate — methods may be used by future features
//! `dugite-lsm` — A pure Rust LSM-tree engine.
//!
//! - **Snapshots are the only durable state**, as in Haskell's lsm-tree: there is no
//!   write-ahead log, and a crash loses what was written since the last flush
//! - **Lazy levelling compaction** (T=4 size ratio, matching Haskell lsm-tree), done a
//!   piece at a time by the writes, as its `Incremental` merges are
//! - **Blocked bloom filters** (cache-line aligned, ~1% FPR at 10 bits/key)
//! - **Fence pointer indexes** for binary search over SSTable pages
//! - **LRU block cache** for SSTable page caching
//! - **Persistent snapshots** via hard links (zero-copy)
//! - **CRC32 checksums** on SSTable pages, on every file of a run, and on the
//!   metadata of a snapshot and of the store, compared at every open
//! - **Exclusive session lock** to prevent concurrent access corruption
//!
//! ## Quick start
//!
//! ```no_run
//! use dugite_lsm::{LsmTree, LsmConfig, Key, Value};
//!
//! let config = LsmConfig {
//!     memtable_size: 64 * 1024 * 1024,
//!     block_cache_size: 256 * 1024 * 1024,
//!     bloom_filter_bits_per_key: 10,
//!     ..LsmConfig::default()
//! };
//!
//! let mut tree = LsmTree::open("./my-db", config).unwrap();
//! tree.insert(&Key::from([1, 2, 3]), &Value::from([4, 5, 6])).unwrap();
//! let val = tree.get(&Key::from([1, 2, 3])).unwrap();
//! assert!(val.is_some());
//! ```

pub(crate) mod bloom;
pub(crate) mod cache;
pub(crate) mod checksums;
pub(crate) mod compaction;
pub(crate) mod config;
pub(crate) mod error;
pub(crate) mod fault;
pub(crate) mod fence;
pub mod fsync;
pub(crate) mod key;
pub(crate) mod level;
pub(crate) mod memtable;
pub(crate) mod merge;
pub(crate) mod read_view;
pub(crate) mod run;
pub(crate) mod session_lock;
pub(crate) mod snapshot;
pub use snapshot::REPLACED_SUFFIX as SNAPSHOT_REPLACED_SUFFIX;
pub use snapshot::STAGING_SUFFIX as SNAPSHOT_STAGING_SUFFIX;
pub(crate) mod sstable;
pub mod timing;
pub(crate) mod tree;
pub(crate) mod value;

// Re-export public API types
pub use config::LsmConfig;
pub use error::{is_out_of_file_handles, Error};
pub use key::Key;
pub use read_view::{RangeIter, ReadView};
pub use session_lock::SessionLock;
pub use tree::LsmTree;
pub use value::Value;

/// Fail with [`Error::DatabaseLocked`] when a live session holds the tree at
/// `db_path`; otherwise leave it exactly as it was (no lock file is created,
/// nothing is opened). For a caller that must not move or delete a tree
/// another process is using.
pub fn check_unlocked(db_path: &std::path::Path) -> Result<(), Error> {
    session_lock::SessionLock::check_free(db_path)
}

/// The label of the named snapshot of the tree at `db_path`, read from the
/// snapshot's metadata without opening the tree.
pub fn read_snapshot_label(db_path: &std::path::Path, name: &str) -> Result<String, Error> {
    snapshot::load_snapshot_metadata(&snapshot::snapshot_dir(db_path), name).map(|m| m.label)
}

/// The label of the named snapshot of the tree at `db_path`, or `None` when
/// there is no such snapshot or its metadata is not readable as such.
///
/// An error is a failed read (no permission, no file handle left, a disk
/// error). It says nothing about whether the snapshot exists, so a caller that
/// moves or deletes something for want of a snapshot must not take it for
/// `None`.
pub fn find_snapshot_label(
    db_path: &std::path::Path,
    name: &str,
) -> std::io::Result<Option<String>> {
    snapshot::find_snapshot_label(&snapshot::snapshot_dir(db_path), name)
}

/// The metadata file of the named snapshot of the tree at `db_path`.
pub fn snapshot_metadata_path(db_path: &std::path::Path, name: &str) -> std::path::PathBuf {
    snapshot::metadata_path(&snapshot::snapshot_dir(db_path), name)
}

/// The names of the complete snapshots of the tree at `db_path`, sorted,
/// read without opening the tree. A directory that cannot be read counts as
/// one without snapshots: decide nothing destructive on this list.
pub fn list_snapshots(db_path: &std::path::Path) -> Vec<String> {
    snapshot::list_snapshots(&snapshot::snapshot_dir(db_path))
}

/// Delete the named snapshot of the tree at `db_path` without opening it.
///
/// The tree keeps no record of its snapshots, so this is safe while another
/// handle has the tree open, provided nothing saves or restores a snapshot
/// of the same name at the same time.
pub fn delete_snapshot(db_path: &std::path::Path, name: &str) -> Result<(), Error> {
    snapshot::delete_snapshot(&snapshot::snapshot_dir(db_path), name)
}

/// Rename snapshot `from` of the tree at `db_path` to `to`, replacing any
/// snapshot named `to`, without opening the tree. See [`delete_snapshot`].
pub fn rename_snapshot(db_path: &std::path::Path, from: &str, to: &str) -> Result<(), Error> {
    snapshot::rename_snapshot(&snapshot::snapshot_dir(db_path), from, to)
}
