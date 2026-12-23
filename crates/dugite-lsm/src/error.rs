//! Error types for the LSM-tree engine.

use std::io;

/// All errors that can occur in LSM-tree operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// I/O error from the underlying filesystem.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// CRC32 checksum mismatch — data corruption detected.
    #[error("checksum mismatch: expected {expected:#010x}, got {actual:#010x}")]
    ChecksumMismatch { expected: u32, actual: u32 },

    /// WAL entry is corrupted or truncated.
    #[error("WAL corruption at offset {offset}: {detail}")]
    WalCorruption { offset: u64, detail: String },

    /// Page data exceeds the configured page size.
    #[error("page overflow: entry requires {needed} bytes, page has {available} bytes free")]
    PageOverflow { needed: usize, available: usize },

    /// Attempted to open a database that is already locked by another process.
    #[error("database is locked by another process: {0}")]
    DatabaseLocked(String),

    /// The session lock could not be taken or read for a reason that is not
    /// another session holding it (EACCES, EIO, ENOLCK, a file system without
    /// flock). Whether anyone holds the database is unknown.
    #[error("cannot take the session lock: {0}")]
    LockFailed(String),

    /// Snapshot not found.
    #[error("snapshot not found: {0}")]
    SnapshotNotFound(String),

    /// Manifest is missing or corrupted.
    #[error("manifest error: {0}")]
    Manifest(String),

    /// The manifest names a run that cannot be opened (its file is missing,
    /// truncated or corrupt). The tree is not opened without it: its keys
    /// would read as absent.
    #[error("run {run_id} named by the manifest cannot be opened: {source}")]
    RunUnavailable {
        run_id: u64,
        #[source]
        source: Box<Error>,
    },

    /// The store has run files but no manifest. A manifest is written when a
    /// store is created, so one that is gone is damage, not a new store:
    /// opening it as empty would answer every read as absent and delete the
    /// runs as orphans. The store is not opened; a snapshot restore
    /// (`open_snapshot`) repairs it.
    #[error(
        "the manifest is missing from {dir} but {run_files} run file(s) exist in its active \
         directory: the store is damaged and is not opened as an empty one"
    )]
    ManifestMissing { dir: String, run_files: usize },

    /// A write was attempted on a tree opened read-only
    /// ([`crate::LsmTree::open_snapshot_read_only`]).
    #[error("the tree was opened read-only")]
    ReadOnly,

    /// An `open_snapshot` restore began and did not finish: the store is
    /// neither the state it had before nor the snapshot's. Run
    /// `open_snapshot` again to complete it.
    #[error(
        "a snapshot restore was interrupted; the store is in neither state until it is completed"
    )]
    RestoreInProgress,

    /// A failed append left part of an entry at the end of the write-ahead
    /// log and it could not be cut off again. A later entry would be lost
    /// behind it at the next open, so no write is taken until the log has
    /// been cleared.
    #[error("the write-ahead log ends in a broken entry; no write is possible")]
    WalBroken,

    /// Key is too large to fit in a single page.
    #[error("key too large: {size} bytes (max {max})")]
    KeyTooLarge { size: usize, max: usize },

    /// Value is too large to fit in a single page.
    #[error("value too large: {size} bytes (max {max})")]
    ValueTooLarge { size: usize, max: usize },
}

/// The process, or the system, has no file handle left. It says nothing about
/// the files on disk.
pub fn is_out_of_file_handles(e: &io::Error) -> bool {
    // ENFILE and EMFILE; on Windows ERROR_TOO_MANY_OPEN_FILES.
    const CODES: &[i32] = if cfg!(windows) { &[4] } else { &[23, 24] };
    e.raw_os_error().is_some_and(|c| CODES.contains(&c))
}

impl Error {
    /// See [`is_out_of_file_handles`]; also when it kept a run from being opened.
    pub fn is_out_of_file_handles(&self) -> bool {
        match self {
            Error::Io(e) => is_out_of_file_handles(e),
            Error::RunUnavailable { source, .. } => source.is_out_of_file_handles(),
            _ => false,
        }
    }

    /// The disk is full, or the user's quota on it is used up.
    pub fn is_disk_full(&self) -> bool {
        match self {
            Error::Io(e) => matches!(
                e.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            ),
            Error::RunUnavailable { source, .. } => source.is_disk_full(),
            _ => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
