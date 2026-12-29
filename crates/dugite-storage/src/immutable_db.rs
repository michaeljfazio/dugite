//! Read-only block storage over Cardano immutable chunk files.
//!
//! Provides O(1) block lookups by hash and sequential slot-based queries
//! over the chunk files produced by Mithril snapshot import or the node
//! itself. Chunk files use the same on-disk format as cardano-node's
//! ImmutableDB (`.chunk` + `.secondary` index files).
//!
//! On startup, builds an in-memory hash index from secondary index files.
//! Slot-based queries use binary search over per-chunk metadata followed
//! by a binary search of the target chunk's secondary index.
//!
//! ## The chunk being written
//!
//! Every appended block is visible to every lookup at once, in chain order: a
//! chunk is in the per-chunk metadata from its first block on, and its entries
//! are read from memory while it is written, from its `.secondary` file once it
//! is finished ([`ChunkIndex`]). cardano-node has the same single source: the
//! index cache always holds the current chunk, and "by appending to the current
//! chunk through the cache, we are sure the current chunk info is never stale"
//! (ouroboros-consensus 5.5.0.0 `ImmutableDB/Impl/Index/Cache.hs` L177-184).
//! What cannot be read is an error, never a block left out: cardano-node throws
//! too (`Cache.hs` `readEntries`, `Iterator.hs` `extractBlockComponent`).
//!
//! ## I/O backends
//!
//! By default, chunk file reads use `memmap2`.  On Linux, enable the
//! `io-uring` feature for kernel-bypassed async I/O via `io_uring`,
//! which improves throughput on NVMe storage for large sequential scans.

use crate::block_index::{BlockIndex, BlockLocation, InMemoryBlockIndex};
use crate::chunk_reader::{self, ChunkReaderTrait};
use crate::config::ImmutableConfig;
use crate::immutable_validation::{
    change, cut_last_chunk_without_endorser_block, last_chunk_is_intact, last_of_is_intact,
    read_file, remove_if_there, shelley_body_check, unsupported_end, validate_from, BodyCheck,
    GenesisStart, IsFinal, Unsupported,
};
use crate::stop::{StopCause, StopState};
#[cfg(test)]
use crate::write_failure::fault;
use crate::write_failure::WriteFailure;
use dugite_primitives::hash::Hash32;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

/// Read a CRC32 checksum from bytes 12..16 of a secondary index entry.
///
/// Returns 0 if the field is all zeros (legacy entries without CRC).
#[inline]
fn read_crc32_from_entry(data: &[u8]) -> u32 {
    if data.len() < 16 {
        return 0;
    }
    u32::from_be_bytes([data[12], data[13], data[14], data[15]])
}

/// Secondary index entry size in bytes.
pub(crate) const SECONDARY_ENTRY_SIZE: usize = 56;

#[derive(Error, Debug)]
pub enum ImmutableDBError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Malformed secondary index entry in chunk {chunk}: {reason}")]
    MalformedSecondaryEntry { chunk: u64, reason: String },
    // Issues #926 and #928.
    #[error(
        "inconsistent chunk {chunk:05} in ImmutableDB: {reason}. Refusing to \
         open with a hole below the tip — restore the \
         damaged chunk (e.g. `dugite-node mithril-import`) or remove the \
         damaged chunk files manually"
    )]
    InconsistentChunk { chunk: u64, reason: String },
    /// The next block cannot be appended, and no file is to blame: every start comes
    /// to the same block.
    #[error("the next block, for chunk {chunk:05}, has no place in the ImmutableDB: {reason}")]
    NoPlace { chunk: u64, reason: String },
    /// The stored blocks are intact but are not this node's chain. Nothing is cut.
    #[error("the ImmutableDB cannot be used, see chunk {chunk:05}: {reason}")]
    NotThisChain { chunk: u64, reason: String },
    /// The stored chain goes on in an era that this program does not support. Nothing is cut.
    #[error(
        "{0}. The block is intact, this is no damage, and nothing was changed. Use a version of \
         dugite that supports this era: it can go on with this database"
    )]
    Unsupported(Unsupported),
    /// A file could not be read while the stored blocks were checked at startup.
    /// That says nothing about the blocks, so nothing is cut.
    #[error(
        "cannot check chunk {chunk:05} of the ImmutableDB: {file}: {source}. This is no proof \
         of damage, so no stored block was removed. Out of file descriptors: raise the limit \
         on open files (`ulimit -n`). Permission denied: give the node's user access. \
         Input/output error: check the disk"
    )]
    CannotCheck {
        chunk: u64,
        file: String,
        source: std::io::Error,
    },
    /// A chunk of the open database cannot be read. The lookup has no answer:
    /// leaving the chunk out would return a chain with a hole in it.
    #[error("{0}")]
    UnreadableChunk(StorageFailure),
    /// The cursor's block is stored, but not at the cursor's slot, so it has no
    /// place to continue from.
    #[error("block {hash} is in the ImmutableDB but not at slot {slot}")]
    NotAtSlot { slot: u64, hash: String },
    /// Haskell's `AppendBlockNotNewerThanTipError`.
    #[error(
        "block {hash} at slot {slot} is not newer than the ImmutableDB tip, {tip} at slot \
         {tip_slot}: blocks are appended in chain order, and nothing was stored"
    )]
    NotNewerThanTip {
        slot: u64,
        hash: String,
        tip_slot: u64,
        tip: String,
    },
}

/// Stored blocks that a lookup could not read: a file-system error, a missing
/// file, a damaged index or a block that fails its CRC32.
///
/// These are the cases of Haskell's `ImmutableDB.UnexpectedFailure`, for which
/// cardano-node shuts down (ouroboros-consensus 5.5.0.0
/// `Node/RethrowPolicy.hs`): "If we have a storage layer failure, the node
/// /must/ be restarted (triggering recovery)". Asking for a block that is not
/// stored is not one of them.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "cannot read chunk {chunk:05} of the ImmutableDB (slot {first_slot} to {last_slot}): {reason}"
)]
pub struct StorageFailure {
    pub chunk: u64,
    /// The slots of the blocks that could not be read.
    pub first_slot: u64,
    pub last_slot: u64,
    pub reason: String,
    /// The file system's error number, if it reported one.
    pub os_error: Option<i32>,
}

impl StorageFailure {
    /// Whether the process or the system has no file descriptor left.
    pub fn out_of_file_descriptors(&self) -> bool {
        matches!(self.os_error, Some(libc::EMFILE | libc::ENFILE))
    }
}

/// Clean-shutdown marker file name (issue #928).
///
/// Present iff the last write session ended with a graceful [`ImmutableDB::flush`].
/// Removed before the first change to the stored blocks, be it an append or a
/// repair ([`remove_clean_marker`]), and as soon as there is a [`StopCause`] that
/// requires recovery. Without it the next start checks every stored block
/// ([`crate::immutable_validation`]) and rebuilds the persistent mmap hash index,
/// whose entries can otherwise reflect torn OS page writeback from a killed process.
///
/// It is cardano-node's `cleanShutdownMarkerFile` (`Node/Recovery.hs`), which
/// `runWithCheckedDB` removes once the start has finished, so that a start that is
/// interrupted, in the ledger replay for example, leaves it. dugite's stays until
/// something is written, so it also outlives a kill after the start: until then
/// the files are the ones of the last clean stop.
pub(crate) const CLEAN_MARKER: &str = "clean";

/// What the [`CLEAN_MARKER`] holds. Up to v2.8.0 it was empty and said only that the
/// hash index was written in order. Those versions could leave blocks out of the chain
/// they stored, and nothing looked for that, so an empty marker does not vouch for the
/// blocks: the first start after the upgrade checks them all. So does one that finds any
/// other content. Count up if an error is found that lets this version vouch wrongly.
const CLEAN_MARKER_CONTENT: &[u8] = b"2";

/// Whether the last stop was clean and by a version whose marker vouches for the
/// stored blocks.
fn has_clean_marker(dir: &Path) -> std::io::Result<bool> {
    let marker = read_file(&dir.join(CLEAN_MARKER))?;
    if marker.as_deref().is_some_and(|m| m != CLEAN_MARKER_CONTENT) {
        info!(
            "ImmutableDB: the last clean stop was by another version of dugite, whose clean \
             marker does not vouch for the stored blocks. They are all checked once now"
        );
    }
    Ok(marker.as_deref() == Some(CLEAN_MARKER_CONTENT))
}

/// Mark the ImmutableDB in `dir` as clean after an import that verified every one
/// of its files, so that the first start does not check them all again.
///
/// The files are made durable first: after a power cut the marker must not stand
/// over files that never reached the disk.
pub fn mark_verified_import(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file() {
            fs::File::open(&path)?.sync_all()?;
        }
    }
    sync_dir(dir)?;
    let marker = dir.join(CLEAN_MARKER);
    fs::write(&marker, CLEAN_MARKER_CONTENT)?;
    fs::File::open(&marker)?.sync_all()?;
    sync_dir(dir)
}

/// Remove the [`CLEAN_MARKER`], before the files change. Durable on return: after
/// a power cut the marker must not stand over files that were being written.
pub fn remove_clean_marker(dir: &Path) -> std::io::Result<()> {
    match fs::remove_file(dir.join(CLEAN_MARKER)) {
        Ok(()) => sync_dir(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The first chunk whose number is not the one its slots give.
fn first_old_number(chunks: &[ChunkMeta], chunk_size: u64) -> Option<&ChunkMeta> {
    chunks.iter().find(|c| {
        c.first_slot / chunk_size != c.chunk_num || c.last_slot / chunk_size != c.chunk_num
    })
}

/// Records the slots-per-chunk this database was laid out with.
///
/// Not a cardano-node file — consensus needs none, because it recomputes the
/// chunk size from the same genesis on every open and a wrong genesis fails
/// earlier. dugite substitutes a default `k` when Byron genesis will not load,
/// so the value it would use is not guaranteed to be the one already on disk.
pub(crate) const CHUNK_SIZE_MARKER: &str = "chunk_size";

/// Read a big-endian u64 from an 8-byte slice without panicking.
///
/// Returns `None` if the slice is not exactly 8 bytes.
#[inline]
fn read_be_u64(data: &[u8]) -> Option<u64> {
    let bytes: [u8; 8] = data.try_into().ok()?;
    Some(u64::from_be_bytes(bytes))
}

/// Per-chunk metadata for slot-based lookups.
///
/// There is one for every chunk that holds a block, the chunk being written
/// included: `append_block` updates it with each block.
#[derive(Debug, Clone)]
struct ChunkMeta {
    chunk_num: u64,
    first_slot: u64,
    last_slot: u64,
    /// Whether the slots do not decrease along the chunk's index. The lookups
    /// binary-search it.
    ordered: bool,
}

impl ChunkMeta {
    fn unreadable(&self, reason: String, os_error: Option<i32>) -> ImmutableDBError {
        ImmutableDBError::UnreadableChunk(StorageFailure {
            chunk: self.chunk_num,
            first_slot: self.first_slot,
            last_slot: self.last_slot,
            reason,
            os_error,
        })
    }
}

/// A block found by a slot or point lookup: its slot, hash and bytes.
pub type FoundBlock = (u64, Hash32, Vec<u8>);

/// The secondary index of one chunk, in chain order.
struct ChunkIndex<'a> {
    chunk_num: u64,
    /// See [`ImmutableDB::chunk_size`].
    chunk_size: Option<u64>,
    entries: ChunkEntries<'a>,
    /// Offset at which the chunk's last block ends.
    data_end: u64,
}

enum ChunkEntries<'a> {
    /// The chunk being written. Its files are not consulted: a failed append
    /// can leave bytes in them that belong to no block.
    Open(&'a [SecondaryEntry]),
    /// The content of a finished chunk's `.secondary` file.
    Finished(Vec<u8>),
}

impl ChunkIndex<'_> {
    fn len(&self) -> usize {
        match &self.entries {
            ChunkEntries::Open(entries) => entries.len(),
            ChunkEntries::Finished(data) => data.len() / SECONDARY_ENTRY_SIZE,
        }
    }

    /// Eight bytes at `at` of entry `i` of a finished chunk.
    fn word(data: &[u8], i: usize, at: usize) -> u64 {
        let start = i * SECONDARY_ENTRY_SIZE + at;
        let mut word = [0u8; 8];
        word.copy_from_slice(&data[start..start + 8]);
        u64::from_be_bytes(word)
    }

    fn slot(&self, i: usize) -> u64 {
        match &self.entries {
            ChunkEntries::Open(entries) => entries[i].slot,
            ChunkEntries::Finished(data) => ImmutableDB::entry_slot(
                self.chunk_size,
                self.chunk_num,
                Self::word(data, i, 48),
                i == 0,
            ),
        }
    }

    fn hash(&self, i: usize) -> Hash32 {
        match &self.entries {
            ChunkEntries::Open(entries) => Hash32::from_bytes(entries[i].header_hash),
            ChunkEntries::Finished(data) => {
                let start = i * SECONDARY_ENTRY_SIZE + 16;
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&data[start..start + 32]);
                Hash32::from_bytes(hash)
            }
        }
    }

    fn block_offset(&self, i: usize) -> u64 {
        match &self.entries {
            ChunkEntries::Open(entries) => entries[i].block_offset,
            ChunkEntries::Finished(data) => Self::word(data, i, 0),
        }
    }

    /// Where the bytes of block `i` are: up to the next block, or to the end of
    /// the chunk's data.
    fn location(&self, i: usize) -> BlockLocation {
        BlockLocation {
            chunk_num: self.chunk_num,
            block_offset: self.block_offset(i),
            block_end: if i + 1 < self.len() {
                self.block_offset(i + 1)
            } else {
                self.data_end
            },
        }
    }

    /// Position of the first entry whose slot is not `before`. Slots do not
    /// decrease along the entries.
    fn partition_point(&self, before: impl Fn(u64) -> bool) -> usize {
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let mid = low + (high - low) / 2;
            if before(self.slot(mid)) {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    }
}

/// Active chunk being written to.
struct ActiveChunk {
    /// Chunk number, `slot / chunk_size` for every block inside it. Only a database
    /// from before #1081 can have others (see [`ImmutableDB::chunk_shift`]).
    ///
    /// This is the ImmutableDB's central invariant and the reason cardano-node
    /// can locate a block without consulting any index: given a slot it
    /// computes the chunk number arithmetically and opens that file. The
    /// chunk's first slot is therefore `chunk_num * chunk_size` — derived, not
    /// carried, so the two can never drift (issue #1081).
    chunk_num: u64,
    /// Not buffered: after a failed write, a buffer would hold bytes of a block
    /// that was refused and write them later.
    chunk_file: Arc<std::fs::File>,
    /// Incrementally-appended on-disk secondary index (issue #926).
    ///
    /// Every `append_block` writes the 56-byte entry here immediately
    /// (unbuffered — one small syscall per block, alongside the block
    /// write). Haskell's ImmutableDB appends its index files per block the
    /// same way; keeping the index memory-only until flush() is what lost
    /// ten hours of index in the 2026-07-28 incident. A crash now loses at
    /// most the OS-buffered tail, which open-time reconciliation truncates.
    secondary_file: Arc<std::fs::File>,
    secondary_entries: Vec<SecondaryEntry>,
    /// Where the last indexed block ends, and the next one starts.
    current_offset: u64,
    /// A write failed, so the files may go on after the last indexed block.
    torn: bool,
    /// In-memory block data for the active chunk (not yet readable via memmap).
    /// Keyed by block hash for O(1) lookup.
    pending_blocks: HashMap<Hash32, Vec<u8>>,
}

impl ActiveChunk {
    /// Append one block to the chunk file and its entry to the index. On an
    /// error neither counts: the files are cut back to the last indexed block,
    /// now if possible and else before they are used again.
    fn write_block(
        &mut self,
        cbor: &[u8],
        entry: &[u8],
        #[cfg(test)] fail: bool,
    ) -> std::io::Result<()> {
        use std::io::Write;
        self.cut_to_last_block()?;
        self.torn = true;
        let written = (&*self.chunk_file).write_all(cbor).and_then(|()| {
            #[cfg(test)]
            if fail {
                (&*self.secondary_file).write_all(&entry[..20])?;
                return Err(std::io::Error::other("injected secondary write failure"));
            }
            #[cfg(test)]
            if let Err(e) = fault::point(fault::Step::ImmutableAppend) {
                (&*self.secondary_file).write_all(&entry[..20])?;
                return Err(e);
            }
            (&*self.secondary_file).write_all(entry)
        });
        match written {
            Ok(()) => self.torn = false,
            Err(_) => {
                if let Err(e) = self.cut_to_last_block() {
                    warn!(
                        chunk = self.chunk_num,
                        error = %e,
                        "ImmutableDB: the rest of a failed write is still in the chunk; \
                         it is removed before the next write"
                    );
                }
            }
        }
        written
    }

    /// Remove what a failed write left after the last indexed block. A finished
    /// chunk's last block ends where its file ends, so such bytes would make
    /// that block fail its CRC32 for good.
    fn cut_to_last_block(&mut self) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom};
        if !self.torn {
            return Ok(());
        }
        #[cfg(test)]
        fault::point(fault::Step::Cut)?;
        let index_end = (self.secondary_entries.len() * SECONDARY_ENTRY_SIZE) as u64;
        for (file, end) in [
            (&self.chunk_file, self.current_offset),
            (&self.secondary_file, index_end),
        ] {
            file.set_len(end)?;
            (&**file).seek(SeekFrom::Start(end))?;
        }
        self.torn = false;
        Ok(())
    }
}

/// Whether a directory fsync failed because the filesystem does not support
/// fsync on a directory (`EINVAL`, `ENOTSUP`, `EOPNOTSUPP`), as opposed to a
/// real I/O error. Only the former is tolerated.
fn dir_fsync_unsupported(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(code) if code == libc::EINVAL || code == libc::ENOTSUP || code == libc::EOPNOTSUPP
    )
}

/// fsync a directory so the entries of the files created in it are durable.
///
/// The ONE directory sync every ImmutableDB path uses (the durability handle,
/// the primary index, the open-time tail sync), and the rewrite of the VolatileDB
/// log. A filesystem that cannot fsync
/// a directory is tolerated with a single WARN; every other error, a failure to
/// open the directory included, is returned.
pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let synced = std::fs::File::open(dir).and_then(|d| d.sync_all());
    #[cfg(test)]
    let synced = test_events::dir_fsync_error().map_or(synced, Err);
    match synced {
        Err(e) if dir_fsync_unsupported(&e) => {
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                warn!(
                    dir = %dir.display(),
                    error = %e,
                    "This filesystem cannot fsync a directory; files created or renamed in it \
                     are not made durable by directory sync"
                );
            }
            Ok(())
        }
        other => other,
    }
}

/// Ordered log of durability events, for tests that must show one happens
/// before another (a copy of a directory cannot model fsync).
#[cfg(test)]
pub(crate) mod test_events {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static LOG: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
        static DIR_FSYNC_ERRNO: Cell<Option<i32>> = const { Cell::new(None) };
    }

    /// Every directory fsync on this thread fails with `errno` from now on.
    pub(crate) fn fail_dir_fsync(errno: Option<i32>) {
        DIR_FSYNC_ERRNO.set(errno);
    }

    pub(super) fn dir_fsync_error() -> Option<std::io::Error> {
        DIR_FSYNC_ERRNO.get().map(std::io::Error::from_raw_os_error)
    }

    pub(crate) fn record(event: &'static str) {
        LOG.with(|l| l.borrow_mut().push(event));
    }

    pub(crate) fn take() -> Vec<&'static str> {
        LOG.with(|l| std::mem::take(&mut *l.borrow_mut()))
    }
}

/// What a [`DurabilityHandle`] syncs: the active chunk's data file, its
/// secondary index and (once, after the files were created) the
/// directory holding them.
struct SyncTarget {
    chunk: Arc<std::fs::File>,
    secondary: Arc<std::fs::File>,
    dir: PathBuf,
    dir_synced: bool,
}

/// A handle that makes every block appended to the ImmutableDB so far durable
/// (`sync_data` the active chunk's file and its secondary index, fsync the directory once after the files were created).
///
/// The VolatileDB holds one, so it can make the blocks flushed from it durable
/// in the ImmutableDB before its WAL drops them, whichever code path triggers
/// the rewrite. Unlike [`ImmutableDB::flush`] it writes no primary index and no
/// clean-shutdown marker, so it is safe to call mid-run.
#[derive(Clone)]
pub struct DurabilityHandle {
    target: Arc<Mutex<Option<SyncTarget>>>,
    stop: StopState,
    /// Test hook: make `make_durable` fail while a chunk is published.
    #[cfg(test)]
    pub(crate) fail_sync: Arc<std::sync::atomic::AtomicBool>,
}

impl DurabilityHandle {
    pub(crate) fn new(stop: StopState) -> Self {
        Self {
            target: Arc::default(),
            stop,
            #[cfg(test)]
            fail_sync: Arc::default(),
        }
    }

    fn publish(&self, active: &ActiveChunk, dir: &Path) {
        *self.target.lock().unwrap_or_else(|e| e.into_inner()) = Some(SyncTarget {
            chunk: active.chunk_file.clone(),
            secondary: active.secondary_file.clone(),
            dir: dir.to_path_buf(),
            dir_synced: false,
        });
    }

    fn clear(&self) {
        *self.target.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Make every appended block durable. A no-op while no chunk is active.
    ///
    /// After a sync that failed there is no clean marker, whatever the reason: what
    /// it did not write may be lost, and a second sync does not say so.
    pub fn make_durable(&self) -> std::io::Result<()> {
        self.sync().inspect_err(|_| self.stop.require_recovery())
    }

    fn sync(&self) -> std::io::Result<()> {
        let mut guard = self.target.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(target) = guard.as_mut() {
            #[cfg(test)]
            if self.fail_sync.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("injected sync failure"));
            }
            #[cfg(test)]
            fault::point(fault::Step::ImmutableSync)?;
            target.chunk.sync_data()?;
            target.secondary.sync_data()?;
            // A file's data is not durable until its directory entry is.
            if !target.dir_synced {
                sync_dir(&target.dir)?;
                target.dir_synced = true;
            }
        }
        Ok(())
    }
}

/// A buffered secondary index entry (written on finalize or flush).
#[derive(Clone)]
pub(crate) struct SecondaryEntry {
    pub(crate) block_offset: u64,
    pub(crate) header_hash: [u8; 32],
    /// The block's absolute slot, ALWAYS — including for an EBB.
    ///
    /// The on-disk `blockOrEBB` field is a union and holds the EPOCH NUMBER
    /// for an EBB; [`Self::encode`] performs that substitution. Keeping the
    /// real slot in memory means slot-ordered reads and chunk slot ranges do
    /// not have to know which entries are boundary blocks.
    pub(crate) slot: u64,
    /// CRC32 checksum of the block CBOR data (0 for legacy entries).
    pub(crate) checksum: u32,
    /// Byte offset from the start of the block CBOR to the header element.
    /// Used by db-sync for efficient header extraction. 0 if unknown.
    pub(crate) header_offset: u16,
    /// Byte size of the header CBOR element.
    /// Used by db-sync for efficient header extraction. 0 if unknown.
    pub(crate) header_size: u16,
    /// True if this is a Byron Epoch Boundary Block.
    /// Not serialized to disk — used for primary index generation.
    pub(crate) is_ebb: bool,
}

impl SecondaryEntry {
    /// Serialize for the `.secondary` file.
    ///
    /// `chunk_num` is needed because the on-disk `blockOrEBB` field carries the
    /// EPOCH NUMBER for a boundary block, and for Byron the epoch number and
    /// the chunk number are the same thing (the chunk size IS the Byron epoch
    /// length). Writing the EBB's slot instead is what put
    /// `…, 21600, 21600, …` in a dugite mainnet index, which cardano-node
    /// rejects as non-increasing (issue #1081).
    pub(crate) fn encode(&self, chunk_num: u64) -> [u8; SECONDARY_ENTRY_SIZE] {
        let block_or_ebb = if self.is_ebb { chunk_num } else { self.slot };
        let mut entry = [0u8; SECONDARY_ENTRY_SIZE];
        entry[0..8].copy_from_slice(&self.block_offset.to_be_bytes());
        // bytes 8..10: header_offset (u16 big-endian)
        entry[8..10].copy_from_slice(&self.header_offset.to_be_bytes());
        // bytes 10..12: header_size (u16 big-endian)
        entry[10..12].copy_from_slice(&self.header_size.to_be_bytes());
        // bytes 12..16: CRC32 checksum
        entry[12..16].copy_from_slice(&self.checksum.to_be_bytes());
        entry[16..48].copy_from_slice(&self.header_hash);
        entry[48..56].copy_from_slice(&block_or_ebb.to_be_bytes());
        entry
    }
}

/// Extract the byte offset and size of the block header within block CBOR.
///
/// Cardano post-Shelley blocks are encoded as:
///   `array(2) [era_id, array(N) [header, tx_bodies, witnesses, ...]]`
///
/// Byron blocks (era 0) use the same outer structure but with a different
/// inner layout; we still extract the first element of the inner structure.
///
/// Returns `(header_offset, header_size)` or `(0, 0)` if the header cannot be measured.
pub(crate) fn extract_header_bounds(cbor: &[u8]) -> (u16, u16) {
    // The header is measured by `block_header_span`, not by a structural walk: a break-first
    // `RecD` (`9f ff <fields>`) ends a structural walk early, which would record a truncated
    // header size in the index.
    dugite_serialization::block_header_span(cbor)
        .and_then(|(start, end)| {
            let offset = u16::try_from(start).ok()?;
            let size = u16::try_from(end.checked_sub(start)?).ok()?;
            Some((offset, size))
        })
        .unwrap_or((0, 0))
}

/// Storage backed by Cardano immutable chunk files.
///
/// Each chunk file (`.chunk`) stores raw block CBOR sequentially.
/// Secondary index files (`.secondary`) provide 56-byte entries with
/// block boundaries, header hashes, and slot numbers.
///
/// Supports both read-only mode (via `open`) and read-write mode
/// (via `open_for_writing`) with append-only writes.
pub struct ImmutableDB {
    dir: PathBuf,
    /// See [`Self::findings`].
    findings: Vec<String>,
    chunks: Vec<ChunkMeta>,
    block_index: BlockIndex,
    total_blocks: u64,
    tip_slot: u64,
    tip_hash: Hash32,
    tip_block_no: u64,
    /// See [`Self::tip_block_no_is_known`].
    tip_block_no_known: bool,
    /// Active chunk for writing.
    ///
    /// `None` in read-only mode, and also `None` in write mode until the first
    /// `append_block` — the chunk number is a function of the block's slot, so
    /// there is nothing to open before one arrives. Use [`Self::is_writable`]
    /// rather than this field to ask whether the DB accepts writes.
    active_chunk: Option<ActiveChunk>,
    /// See [`DurabilityHandle`]; points at the active chunk.
    durability: DurabilityHandle,
    /// Test hook: fail `finalize_active_chunk` after its durability steps.
    #[cfg(test)]
    fail_finalize_for_test: bool,
    /// Test hook: the next secondary index write stops part-way.
    #[cfg(test)]
    fail_secondary_write_for_test: bool,
    /// Why nothing is written any more, for whoever must stop the node.
    stop: StopState,
    /// Slots per chunk, fixed for the lifetime of the database.
    ///
    /// `None` in read-only mode. cardano-node derives this once from the Byron
    /// genesis (`10 * k`) and holds it constant across every era, so a Shelley
    /// epoch of 432000 slots spans 20 chunks of 21600 — see
    /// [`Self::open_for_writing`].
    chunk_size: Option<u64>,
    /// Highest chunk NUMBER present in the directory at open, whether or not it
    /// holds any blocks.
    ///
    /// Read from the filenames rather than from `chunks`, which skips chunks
    /// with an empty secondary index — those are exactly the gap-fillers a
    /// previous session wrote, and treating them as absent would re-create them
    /// and, worse, pick a stale tail to continue from.
    last_chunk_on_disk: Option<u64>,
    /// Added to `slot / chunk_size` to get the chunk of a block. Not 0 only while a
    /// database from before #1081 is continued with its own numbers, see
    /// [`Self::shift_of_old_numbers`].
    chunk_shift: i64,
    /// CRC32 checksums for blocks (hash -> checksum). Zero means no checksum (legacy).
    checksums: HashMap<Hash32, u32>,
    /// The [`CLEAN_MARKER`] may be there: it goes before the next append.
    may_have_clean_marker: bool,
}

/// What [`ImmutableDB::inspect_tail_chunk`] finds in the last chunk.
enum TailChunk {
    /// The index and the data agree.
    Intact,
    /// Neither data nor an index entry: left by an earlier open.
    Empty,
    /// The data file is empty, but the index names `blocks` blocks.
    BlocksLost {
        blocks: usize,
        first_hash: Hash32,
        from_slot: Option<u64>,
    },
    /// There is data, and no index entry that fits it.
    Unservable { reason: &'static str },
    /// The first `entries` blocks are good and end at `data_end`.
    GoodUpTo {
        entries: usize,
        dropped: usize,
        data_end: u64,
        torn_index_bytes: usize,
    },
}

/// The last chunk of a chain when it does not follow the chunk before it.
struct DetachedTail {
    prev: u64,
    prev_tip_hash: [u8; 32],
    chunk: u64,
    prev_hash: [u8; 32],
}

/// The part of the last chunk that is good, see [`TailChunk::GoodUpTo`].
#[derive(Clone, Copy)]
struct TailCut {
    chunk: u64,
    entries: usize,
    data_end: u64,
}

/// The chunks as the repair at a node's start would leave them, for an open that
/// changes nothing.
struct ChunkView {
    /// The numbers of the chunks that stay, ascending.
    chunks: Vec<u64>,
    cut: Option<TailCut>,
    findings: Vec<String>,
}

/// The numbers of the files `NNNNN.<extension>` in `dir`, ascending.
fn chunk_numbers(dir: &Path, extension: &str) -> std::io::Result<Vec<u64>> {
    let mut nums = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(num) = name
            .to_string_lossy()
            .strip_suffix(extension)
            .and_then(|n| n.strip_suffix('.'))
            .and_then(|n| n.parse::<u64>().ok())
        {
            nums.push(num);
        }
    }
    nums.sort();
    Ok(nums)
}

impl ImmutableDB {
    /// Open an ImmutableDB from a directory of chunk files using the default config.
    ///
    /// Scans all `.chunk` and `.secondary` files and builds an in-memory
    /// hash index for O(1) block lookups. For preview (~4M blocks) this
    /// uses ~300 MB of memory; mainnet will need an on-disk index.
    ///
    /// Opening reconciles every chunk's index against its data first
    /// (issues #926/#928, see [`Self::reconcile_chunks_on_disk`]): crash
    /// damage at the chain tail is repaired on disk (truncated/quarantined,
    /// like Haskell's ImmutableDB open-time validation), and damage below
    /// the tail refuses to open rather than serving a chain with a hole.
    pub fn open(dir: &Path) -> Result<Self, ImmutableDBError> {
        Self::open_with_config(dir, &ImmutableConfig::default())
    }

    /// Open an ImmutableDB from a directory of chunk files with the given config.
    pub fn open_with_config(
        dir: &Path,
        config: &ImmutableConfig,
    ) -> Result<Self, ImmutableDBError> {
        Self::scan(dir, config, None, None)
    }

    /// Open the chunk files to look at them. No file is written, renamed or removed,
    /// and none is created, whatever state the database is in.
    ///
    /// The blocks are the ones that stay when a node repairs the last chunk at its
    /// start; [`Self::findings`] says what it would change. As with
    /// [`Self::open`], a fault below the last chunk that the indexes show is an error.
    /// The full check of all blocks is not made. A finding says so when the next start
    /// of a node makes it; `body_check` is the one that check uses.
    ///
    /// The block index is built in memory. The default one is a file, `hash_index.dat`,
    /// which is opened for writing, and built anew when it does not fit the blocks: so
    /// after any damage.
    pub fn open_read_only(dir: &Path, body_check: BodyCheck) -> Result<Self, ImmutableDBError> {
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::InMemory,
            ..ImmutableConfig::default()
        };
        Self::scan(dir, &config, None, Some(body_check))
    }

    /// What [`Self::open_read_only`] found that is not as it should be. A node repairs
    /// it at its start.
    pub fn findings(&self) -> &[String] {
        &self.findings
    }

    /// Open the chunk files for reading. With a `chunk_size`, the slot of a
    /// Byron EBB is recovered from its epoch number (see [`Self::entry_slot`]),
    /// so that the chunk ranges and the tip hold when an EBB is the only block
    /// of the last chunk. `look_with`: see [`Self::open_read_only`]; without it, the
    /// last chunk is repaired.
    fn scan(
        dir: &Path,
        config: &ImmutableConfig,
        chunk_size: Option<u64>,
        look_with: Option<BodyCheck>,
    ) -> Result<Self, ImmutableDBError> {
        let read_only = look_with.is_some();
        debug!(dir = %dir.display(), index_type = ?config.index_type, read_only, "Opening ImmutableDB");

        // #926/#928: make on-disk state self-consistent (or refuse) before
        // the scan below trusts any of it.
        let ChunkView {
            chunks: chunk_nums,
            cut,
            mut findings,
        } = if let Some(body_check) = look_with {
            let mut view = Self::view_chunks(dir)?;
            let next_start = Self::next_start_checks_all(dir, &view, body_check)?;
            view.findings.extend(next_start);
            view
        } else {
            Self::reconcile_chunks_on_disk(dir)?;
            ChunkView {
                chunks: chunk_numbers(dir, "chunk")?,
                cut: None,
                findings: Vec::new(),
            }
        };

        if chunk_nums.is_empty() {
            debug!("ImmutableDB: no chunk files found");
            // Rebuilt from no entries: a `hash_index.dat` left from chunks that are
            // gone would name blocks that are not stored.
            let block_index = match config.index_type {
                crate::config::BlockIndexType::InMemory => BlockIndex::new(config, dir)?,
                crate::config::BlockIndexType::Mmap => {
                    BlockIndex::Mmap(crate::block_index::MmapBlockIndex::build_from_entries(
                        dir,
                        &[],
                        config.mmap_load_factor,
                    )?)
                }
            };
            if read_only && dir.join("tip.meta").try_exists()? {
                findings.push("tip.meta names a tip, but no block is stored".into());
            }
            let stop = StopState::new();
            return Ok(ImmutableDB {
                dir: dir.to_path_buf(),
                findings,
                chunks: Vec::new(),
                block_index,
                total_blocks: 0,
                tip_slot: 0,
                tip_hash: Hash32::ZERO,
                tip_block_no: 0,
                tip_block_no_known: false,
                active_chunk: None,
                durability: DurabilityHandle::new(stop.clone()),
                #[cfg(test)]
                fail_finalize_for_test: false,
                chunk_size: None,
                last_chunk_on_disk: None,
                chunk_shift: 0,
                checksums: HashMap::new(),
                may_have_clean_marker: true,
                #[cfg(test)]
                fail_secondary_write_for_test: false,
                stop,
            });
        }

        // First pass: count total entries for pre-allocation
        let mut total_entry_count = 0usize;
        let mut chunks = Vec::with_capacity(chunk_nums.len());
        let mut total_blocks = 0u64;
        let mut tip_slot = 0u64;
        let mut tip_hash = Hash32::ZERO;

        // Collect all (hash, location) pairs for building the index
        let mut all_entries: Vec<(Hash32, BlockLocation)> = Vec::new();
        let mut checksums: HashMap<Hash32, u32> = HashMap::new();

        for &chunk_num in &chunk_nums {
            let secondary_path = dir.join(format!("{chunk_num:05}.secondary"));
            let chunk_path = dir.join(format!("{chunk_num:05}.chunk"));

            if !secondary_path.try_exists()? || !chunk_path.try_exists()? {
                continue;
            }

            let mut chunk_len = chunk_path.metadata()?.len();
            let mut secondary_data = fs::read(&secondary_path)?;
            if let Some(cut) = cut.filter(|cut| cut.chunk == chunk_num) {
                chunk_len = cut.data_end;
                secondary_data.truncate(cut.entries * SECONDARY_ENTRY_SIZE);
            }
            let entry_count = secondary_data.len() / SECONDARY_ENTRY_SIZE;
            if entry_count == 0 {
                if !secondary_data.is_empty() {
                    warn!(
                        chunk = chunk_num,
                        bytes = secondary_data.len(),
                        "Secondary index too small for a single entry ({SECONDARY_ENTRY_SIZE} bytes required), skipping"
                    );
                }
                continue;
            }

            // Warn about trailing bytes that don't form a complete entry
            let remainder = secondary_data.len() % SECONDARY_ENTRY_SIZE;
            if remainder != 0 {
                warn!(
                    chunk = chunk_num,
                    total_bytes = secondary_data.len(),
                    trailing_bytes = remainder,
                    "Secondary index has trailing bytes (possibly truncated)"
                );
            }

            // Parse secondary index entries: (block_offset, header_hash, slot, checksum)
            let mut entries: Vec<(u64, [u8; 32], u64, u32)> = Vec::with_capacity(entry_count);
            let mut pos = 0;
            while pos + SECONDARY_ENTRY_SIZE <= secondary_data.len() {
                let data = &secondary_data[pos..];
                let block_offset = match read_be_u64(&data[0..8]) {
                    Some(v) => v,
                    None => {
                        warn!(
                            chunk = chunk_num,
                            pos, "Malformed block_offset in secondary index, skipping entry"
                        );
                        pos += SECONDARY_ENTRY_SIZE;
                        continue;
                    }
                };
                let mut header_hash = [0u8; 32];
                header_hash.copy_from_slice(&data[16..48]);
                let checksum = read_crc32_from_entry(data);
                let block_or_ebb = match read_be_u64(&data[48..56]) {
                    Some(v) => v,
                    None => {
                        warn!(
                            chunk = chunk_num,
                            pos, "Malformed slot/ebb in secondary index, skipping entry"
                        );
                        pos += SECONDARY_ENTRY_SIZE;
                        continue;
                    }
                };
                entries.push((block_offset, header_hash, block_or_ebb, checksum));
                pos += SECONDARY_ENTRY_SIZE;
            }

            let mut first_slot = u64::MAX;
            let mut last_slot = 0u64;
            let mut ordered = true;

            for i in 0..entries.len() {
                let (block_offset, header_hash, block_or_ebb, checksum) = entries[i];
                let slot = Self::entry_slot(chunk_size, chunk_num, block_or_ebb, i == 0);
                let block_end = if i + 1 < entries.len() {
                    entries[i + 1].0
                } else {
                    chunk_len
                };

                let hash = Hash32::from_bytes(header_hash);
                all_entries.push((
                    hash,
                    BlockLocation {
                        chunk_num,
                        block_offset,
                        block_end,
                    },
                ));

                // Store non-zero checksums for read-time verification
                if checksum != 0 {
                    checksums.insert(hash, checksum);
                }

                if slot < first_slot {
                    first_slot = slot;
                }
                if slot < last_slot {
                    ordered = false;
                }
                last_slot = last_slot.max(slot);
                if slot >= tip_slot {
                    tip_slot = slot;
                    tip_hash = hash;
                }
            }

            if !ordered {
                warn!(
                    chunk = chunk_num,
                    first_slot,
                    last_slot,
                    "ImmutableDB: this chunk's blocks are not in slot order. The node will \
                     stop when it has to read from it; re-create the database, e.g. with \
                     `dugite-node mithril-import`"
                );
            }
            chunks.push(ChunkMeta {
                chunk_num,
                first_slot,
                last_slot,
                ordered,
            });
            total_blocks += entry_count as u64;
            total_entry_count += entry_count;
            crate::progress::mark();
        }

        // Build the block index from collected entries
        let block_index = match config.index_type {
            crate::config::BlockIndexType::InMemory => {
                let mut idx = InMemoryBlockIndex::with_capacity(total_entry_count);
                for (hash, loc) in &all_entries {
                    idx.insert(*hash, *loc);
                }
                crate::progress::mark();
                BlockIndex::InMemory(idx)
            }
            crate::config::BlockIndexType::Mmap => {
                // Reuse the existing mmap file only when the entry count
                // matches AND the last write session shut down cleanly.
                // After an unclean stop, mmap pages may have hit disk via OS
                // writeback in any order (issue #928): a stale index can
                // claim blocks no secondary entry backs, miss blocks, or
                // point at reconciled-away offsets — and the count gate
                // alone cannot see that. Rebuilding from the just-scanned
                // secondary entries restores ground truth.
                //
                // The count alone would also accept the index of another chain
                // of the same length. With the last block of every chunk where
                // the chunks have it, it is the same chain (a block names its
                // parent), laid out the same.
                let clean_shutdown = dir.join(CLEAN_MARKER).exists();
                let mmap_path = dir.join("hash_index.dat");
                let reuse = if mmap_path.exists() && !clean_shutdown {
                    warn!(
                        "ImmutableDB: unclean shutdown detected (no clean \
                         marker) — rebuilding mmap block index from secondary \
                         entries"
                    );
                    None
                } else if mmap_path.exists() {
                    match crate::block_index::MmapBlockIndex::new(dir, config.mmap_load_factor) {
                        Ok(idx)
                            if idx.count_matches(total_blocks)
                                && all_entries
                                    .chunk_by(|a, b| a.1.chunk_num == b.1.chunk_num)
                                    .filter_map(|chunk| chunk.last())
                                    .all(|(hash, loc)| {
                                        idx.lookup(hash).is_ok_and(|at| at == Some(*loc))
                                    }) =>
                        {
                            debug!("Reusing existing mmap block index");
                            Some(idx)
                        }
                        Ok(_) => {
                            debug!("Mmap block index is not of these chunks, rebuilding");
                            None
                        }
                        Err(_) => None,
                    }
                } else {
                    None
                };

                match reuse {
                    Some(idx) => BlockIndex::Mmap(idx),
                    None => {
                        let idx = crate::block_index::MmapBlockIndex::build_from_entries(
                            dir,
                            &all_entries,
                            config.mmap_load_factor,
                        )?;
                        BlockIndex::Mmap(idx)
                    }
                }
            }
        };

        debug!(
            chunks = chunks.len(),
            total_blocks,
            tip_slot,
            index_entries = block_index.len(),
            "ImmutableDB opened"
        );

        // tip.meta carries the tip block_no (not stored in secondary
        // entries) — but it is trusted ONLY when its (slot, hash) agree with
        // the last indexed entry (#928). In the 2026-07-28 incident a stale
        // tip.meta claimed a tip 38k slots past the indexed chain, so the
        // flusher believed blocks were flushed that no index backed. On
        // disagreement the indexed chain
        // wins: recover the block_no from the tip block itself and rewrite
        // tip.meta.
        //
        // The number in the tip block itself comes first, before any tip.meta.
        // A database written by cardano-node or Mithril has no tip.meta, and
        // the block count that stood in for the number is too high: it starts at
        // 1 and counts the Byron EBBs, which have no number of their own.
        let recovered = (total_blocks > 0)
            .then(|| block_index.lookup(&tip_hash))
            .transpose()?
            .flatten()
            .and_then(|loc| {
                Self::read_range_std(dir, loc.chunk_num, loc.block_offset, loc.block_end)
            })
            .and_then(|cbor| {
                dugite_serialization::extract_block_identity(&cbor)
                    .ok()
                    .map(|(_, bn, _)| bn.0)
            });
        let tip_block_no = match Self::read_tip_meta(dir) {
            Some((meta_slot, meta_hash, meta_bn))
                if meta_slot == tip_slot && meta_hash == tip_hash =>
            {
                let block_no = recovered.unwrap_or(meta_bn);
                if block_no != meta_bn {
                    if read_only {
                        findings.push(format!(
                            "tip.meta gives the tip block the number {meta_bn}, its own is {block_no}"
                        ));
                    } else {
                        warn!(
                            tip_slot,
                            tip_hash = %tip_hash.to_hex(),
                            meta_block_no = meta_bn,
                            tip_block_no = block_no,
                            "ImmutableDB: tip.meta has a wrong block number for the tip — \
                             using the tip block's own and rewriting tip.meta"
                        );
                        if let Err(e) = Self::write_tip_meta(dir, tip_slot, &tip_hash, block_no) {
                            warn!(error = %e, "ImmutableDB: failed to rewrite tip.meta");
                        }
                    }
                }
                block_no
            }
            Some((meta_slot, meta_hash, meta_bn)) if total_blocks > 0 => {
                let clamped_bn = recovered.unwrap_or(total_blocks);
                if read_only {
                    findings.push(format!(
                        "tip.meta names slot {meta_slot} as the tip, the last indexed block is at \
                         slot {tip_slot}"
                    ));
                } else {
                    // #928.
                    warn!(
                        meta_slot,
                        meta_hash = %meta_hash.to_hex(),
                        meta_block_no = meta_bn,
                        indexed_slot = tip_slot,
                        indexed_hash = %tip_hash.to_hex(),
                        clamped_block_no = clamped_bn,
                        block_no_recovered_by_decode = recovered.is_some(),
                        "ImmutableDB: tip.meta disagrees with the indexed chain — \
                         preferring the indexed chain and rewriting tip.meta"
                    );
                    if let Err(e) = Self::write_tip_meta(dir, tip_slot, &tip_hash, clamped_bn) {
                        warn!(error = %e, "ImmutableDB: failed to rewrite clamped tip.meta");
                    }
                }
                clamped_bn
            }
            Some(_) if read_only => {
                findings.push("tip.meta names a tip, but no block is stored".into());
                0
            }
            Some(_) => {
                // #928: stale tip.meta over an empty DB (everything reconciled
                // away): drop it so nothing downstream trusts it.
                warn!(
                    "ImmutableDB: removing stale tip.meta over an empty \
                     database"
                );
                let _ = fs::remove_file(dir.join("tip.meta"));
                0
            }
            None => recovered.unwrap_or_else(|| {
                if total_blocks > 0 {
                    warn!(
                        total_blocks,
                        tip_slot,
                        "ImmutableDB: the tip block cannot be decoded and there is no \
                         tip.meta; the number of stored blocks stands in for its number"
                    );
                }
                total_blocks
            }),
        };

        let stop = StopState::new();
        Ok(ImmutableDB {
            dir: dir.to_path_buf(),
            findings,
            chunks,
            block_index,
            total_blocks,
            tip_slot,
            tip_hash,
            tip_block_no,
            tip_block_no_known: recovered.is_some(),
            active_chunk: None,
            durability: DurabilityHandle::new(stop.clone()),
            #[cfg(test)]
            fail_finalize_for_test: false,
            #[cfg(test)]
            fail_secondary_write_for_test: false,
            stop,
            chunk_size: None,
            // `chunk_nums` is the filename scan, so this counts gap-filling
            // chunks whose secondary index is empty and which are therefore
            // absent from `chunks`.
            last_chunk_on_disk: chunk_nums.last().copied(),
            chunk_shift: 0,
            checksums,
            may_have_clean_marker: true,
        })
    }

    /// Reconcile every on-disk chunk's secondary index against its data
    /// before the open scan trusts either (issues #926/#928).
    ///
    /// Policy (mirrors Haskell `ImmutableDB.Impl.Validation`, where chunk
    /// files are the source of truth and validation always repairs or
    /// truncates to a definite, validated tip — never a silent skip):
    ///
    /// - **Tail (highest-numbered) chunk** — full CRC verification of every
    ///   entry against the chunk bytes, with the last entry's true block end
    ///   recovered by CRC scan (the index stores offsets only). Invalid
    ///   entries and un-indexed data beyond the valid prefix are physically
    ///   truncated; the lost blocks are re-fetched by normal sync. A
    ///   non-empty tail chunk whose index verifies NOTHING is quarantined:
    ///   the data file is renamed to `.chunk.orphaned` (preserved for
    ///   forensics, out of the writer's namespace) and its indexes removed.
    ///   This is precisely the 2026-07-28 incident state — previously the
    ///   chunk was silently skipped and `open_for_writing` then reused its
    ///   number, `File::create` truncating live finalized-chain data.
    /// - **Body (non-tail) chunks** — cheap structural checks only (whole
    ///   56-byte entries, offsets strictly increasing and in-bounds). Any
    ///   violation is a hard [`ImmutableDBError::InconsistentChunk`]: a
    ///   damaged chunk below the tip means the served chain would have a
    ///   hole below the claimed tip, and per the crash-don't-diverge policy
    ///   dugite refuses to run in that state. (Read-time CRC verification
    ///   in `get_block` still guards block content.)
    /// - A `.secondary` without its `.chunk` is warned about and ignored;
    ///   empty (0-byte) chunk artifacts from a previous open are removed.
    fn reconcile_chunks_on_disk(dir: &Path) -> Result<(), ImmutableDBError> {
        let mut chunk_nums = chunk_numbers(dir, "chunk")?;
        let secondary_nums = chunk_numbers(dir, "secondary")?;

        for &num in &secondary_nums {
            if chunk_nums.binary_search(&num).is_err() {
                warn!(
                    chunk = num,
                    "ImmutableDB: secondary index without a chunk data file — ignoring"
                );
            }
        }

        // Tail-grade reconciliation cascades downward: when the tail chunk
        // is removed entirely (empty open artifact, quarantined orphan), the
        // next chunk down becomes the data tail and gets the same full CRC
        // treatment — a crash during a previous open's own reconciliation
        // must not leave the true tail with only body-grade checks. Pristine
        // finalized chunks make this cheap (one chunk read per cascade step,
        // and the cascade only continues while chunks are being removed).
        while let Some(&tail) = chunk_nums.last() {
            if Self::reconcile_tail_chunk(dir, tail)? {
                chunk_nums.pop();
                continue;
            }
            break;
        }
        if chunk_nums.is_empty() {
            return Ok(());
        }
        for &num in &chunk_nums[..chunk_nums.len() - 1] {
            Self::check_body_chunk(dir, num)?;
        }

        // Cross-chunk chain linkage (#926/#928): per-chunk validation cannot
        // see a hole BETWEEN chunks — the incident DB's chunk 05919 carried
        // 12 internally-CRC-valid entries while 38k slots below them were
        // missing, and tip.meta agreed with the orphan island, so every
        // per-chunk check passed. Haskell's validateChunk throws
        // ChunkFileDoesntFit when a chunk's first block does not chain onto
        // the previous chunk's tip; this is the dugite equivalent.
        Self::check_chunk_boundaries(dir, Self::prev_hash_of)
    }

    fn prev_hash_of(cbor: &[u8]) -> Option<[u8; 32]> {
        dugite_serialization::decode_block_minimal(cbor)
            .ok()
            .map(|b| *b.prev_hash().as_bytes())
    }

    /// The checks of [`Self::reconcile_chunks_on_disk`] without its repairs.
    fn view_chunks(dir: &Path) -> Result<ChunkView, ImmutableDBError> {
        let mut chunks = chunk_numbers(dir, "chunk")?;
        let mut findings = Vec::new();
        let mut cut = None;
        for num in chunk_numbers(dir, "secondary")? {
            if chunks.binary_search(&num).is_err() {
                findings.push(format!("chunk {num:05} has an index but no data file"));
            }
        }
        while let Some(&tail) = chunks.last() {
            let finding = match Self::inspect_tail_chunk(dir, tail)? {
                TailChunk::Intact => break,
                TailChunk::GoodUpTo {
                    entries,
                    dropped,
                    data_end,
                    torn_index_bytes,
                } => {
                    cut = Some(TailCut {
                        chunk: tail,
                        entries,
                        data_end,
                    });
                    findings.push(format!(
                        "chunk {tail:05}, the last one, is good up to its block {entries} (byte \
                         {data_end}); {dropped} more index entries and {torn_index_bytes} bytes of \
                         a torn one do not fit the data"
                    ));
                    break;
                }
                TailChunk::Empty => {
                    format!("chunk {tail:05} is empty")
                }
                TailChunk::BlocksLost {
                    blocks, from_slot, ..
                } => format!(
                    "the data file of chunk {tail:05} is empty, but its index names {blocks} blocks \
                     from slot {}",
                    from_slot.unwrap_or(0)
                ),
                TailChunk::Unservable { reason } => {
                    format!("chunk {tail:05} cannot be used: {reason}")
                }
            };
            findings.push(finding);
            chunks.pop();
        }
        for &num in chunks.split_last().map_or(&[][..], |(_, body)| body) {
            Self::check_body_chunk(dir, num)?;
        }
        if let Some(tail) = Self::find_detached_tail(dir, &chunks, Self::prev_hash_of)? {
            findings.push(format!(
                "chunk {:05}, the last one, does not follow the chain, which ends in chunk {:05}",
                tail.chunk, tail.prev
            ));
            chunks.retain(|&num| num <= tail.prev);
            cut = None;
        }
        Ok(ChunkView {
            chunks,
            cut,
            findings,
        })
    }

    /// Why the next start of a node reads and checks every stored block, if it does:
    /// see [`Self::open_for_writing_checked`]. That may cut the chain anywhere.
    fn next_start_checks_all(
        dir: &Path,
        view: &ChunkView,
        body_check: BodyCheck,
    ) -> Result<Option<String>, ImmutableDBError> {
        if view.chunks.is_empty() {
            return Ok(None);
        }
        let consequence = "The next start of a node checks every stored block, and the tip may \
                           change";
        if read_file(&dir.join(CLEAN_MARKER))?.as_deref() != Some(CLEAN_MARKER_CONTENT) {
            return Ok(Some(format!(
                "the database was not closed cleanly, or by another version. {consequence}"
            )));
        }
        // The last chunk is known to be damaged, and that is a finding.
        if view.cut.is_some() {
            return Ok(None);
        }
        let Some(chunk_size) = fs::read_to_string(dir.join(CHUNK_SIZE_MARKER))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|&size| size > 0)
        else {
            return Ok(Some(
                "the slots per chunk are not recorded, as before the first start of a node, so \
                 the index of the last chunk was not compared with its blocks"
                    .into(),
            ));
        };
        let intact = last_of_is_intact(dir, &view.chunks, chunk_size, body_check)?;
        Ok((!intact).then(|| {
            format!(
                "the index of the last chunk is not the one its blocks give, or they do not \
                 follow each other. {consequence}"
            )
        }))
    }

    /// Verify that each indexed chunk's first block chains (prev_hash) onto
    /// the previous chunk's last indexed block.
    ///
    /// - Mismatch at the TAIL boundary: the tail chunk is an orphan island
    ///   above a hole — quarantine it (bounded loss; the tip falls back to
    ///   the previous chunk and sync re-fetches forward). This automates the
    ///   2026-07-28 incident recovery.
    /// - Mismatch deeper in the chain: an error, which
    ///   [`Self::open_for_writing_checked`] settles by the full check: it cuts the
    ///   chain there. Without a clean marker that check has run before this one.
    ///   Only a read-only open ends with the error.
    /// - A first block the decoder cannot read (e.g. an era gap) skips the
    ///   check with a warning — never destroy data on a decoder limitation.
    ///
    /// `decode_prev_hash` is injected so tests can exercise the policy
    /// without crafting real decodable blocks; production passes
    /// `decode_block_minimal`.
    fn check_chunk_boundaries<F>(dir: &Path, decode_prev_hash: F) -> Result<(), ImmutableDBError>
    where
        F: Fn(&[u8]) -> Option<[u8; 32]>,
    {
        // Listed again: the per-chunk passes above may have quarantined the tail.
        let chunks = chunk_numbers(dir, "chunk")?;
        let Some(tail) = Self::find_detached_tail(dir, &chunks, decode_prev_hash)? else {
            return Ok(());
        };
        let chunk_len = dir
            .join(format!("{:05}.chunk", tail.chunk))
            .metadata()
            .map(|m| m.len())
            .unwrap_or(0);
        // #926.
        warn!(
            prev_chunk = tail.prev,
            prev_tip_hash = %Hash32::from_bytes(tail.prev_tip_hash).to_hex(),
            first_block_prev_hash = %Hash32::from_bytes(tail.prev_hash).to_hex(),
            "ImmutableDB: tail chunk does not chain onto the previous \
             chunk — quarantining the orphan island above the hole"
        );
        Self::remove_empty_chunks(dir, tail.prev + 1..tail.chunk)?;
        Self::quarantine_tail_chunk(
            dir,
            tail.chunk,
            chunk_len,
            "first block does not chain onto the previous chunk's tip",
        )
    }

    /// The look of [`Self::check_chunk_boundaries`], which changes nothing. A last
    /// chunk that is good only in part needs no care here: the end of its first block
    /// was checked against the entry after it.
    fn find_detached_tail<F>(
        dir: &Path,
        chunks: &[u64],
        decode_prev_hash: F,
    ) -> Result<Option<DetachedTail>, ImmutableDBError>
    where
        F: Fn(&[u8]) -> Option<[u8; 32]>,
    {
        let mut nums: Vec<u64> = Vec::with_capacity(chunks.len());
        for &num in chunks {
            if dir.join(format!("{num:05}.secondary")).try_exists()? {
                nums.push(num);
            }
        }

        // Link each non-empty chunk to the previous NON-EMPTY chunk, not to its
        // numeric predecessor.
        //
        // #1081 made empty gap chunks durable: a chunk whose slots contain no
        // blocks is still created so the numbering stays slot-derived. Windowing
        // over adjacent chunk NUMBERS then sees `(gap, next)`, whose
        // `prev_entries.last()` is `None`, and skips — so the linkage between
        // the chunks either side of the gap was never checked at all. Every
        // empty chunk silently punched a hole in exactly the check that exists
        // to find holes.
        //
        // An empty chunk carries no blocks, so it can neither break nor
        // establish linkage: the correct predecessor is the last chunk that
        // actually held one.
        let mut prev_nonempty: Option<(u64, [u8; 32])> = None;
        for &next in &nums {
            let next_entries =
                Self::read_secondary_entries(&dir.join(format!("{next:05}.secondary")))?;
            let Some(&(first_off, first_crc, _)) = next_entries.first() else {
                continue; // empty gap chunk — carry the previous tip forward
            };
            let Some(&(_, _, next_tip_hash)) = next_entries.last() else {
                continue;
            };

            let Some((prev, prev_tip_hash)) = prev_nonempty else {
                // First non-empty chunk: nothing below it to chain onto.
                prev_nonempty = Some((next, next_tip_hash));
                continue;
            };

            // A `break 'check` abandons only the linkage check for this chunk;
            // `prev_nonempty` must still advance, or one undecodable block
            // would re-point every later comparison at a stale predecessor.
            'check: {
                // First block of `next`: its end is the second entry's offset,
                // or (single-entry chunk) recovered by CRC scan.
                let first_end = if let Some(&(second_off, _, _)) = next_entries.get(1) {
                    second_off
                } else {
                    let chunk_data = fs::read(dir.join(format!("{next:05}.chunk")))?;
                    match Self::find_last_entry_end(&chunk_data, first_off as usize, first_crc) {
                        Some(e) => e as u64,
                        None => break 'check, // tail chunk already reconciled; be lenient
                    }
                };
                let Some(first_block) = Self::read_range_std(dir, next, first_off, first_end)
                else {
                    break 'check;
                };

                let Some(prev_hash) = decode_prev_hash(&first_block) else {
                    warn!(
                        chunk = next,
                        "ImmutableDB: cannot decode the chunk's first block to \
                         verify chain linkage — skipping the boundary check"
                    );
                    break 'check;
                };

                if prev_hash == prev_tip_hash {
                    break 'check;
                }

                if nums.last() == Some(&next) {
                    return Ok(Some(DetachedTail {
                        prev,
                        prev_tip_hash,
                        chunk: next,
                        prev_hash,
                    }));
                }
                return Err(ImmutableDBError::InconsistentChunk {
                    chunk: next,
                    reason: format!(
                        "first block's prev_hash {} does not chain onto chunk \
                         {prev:05}'s tip {} — the chain has a hole below the tail",
                        Hash32::from_bytes(prev_hash).to_hex(),
                        Hash32::from_bytes(prev_tip_hash).to_hex()
                    ),
                });
            }

            prev_nonempty = Some((next, next_tip_hash));
        }
        Ok(None)
    }

    /// Parse a secondary index file into `(block_offset, crc, header_hash)`
    /// triples (whole entries only).
    fn read_secondary_entries(path: &Path) -> Result<Vec<(u64, u32, [u8; 32])>, ImmutableDBError> {
        let data = fs::read(path)?;
        let mut out = Vec::with_capacity(data.len() / SECONDARY_ENTRY_SIZE);
        let mut pos = 0;
        while pos + SECONDARY_ENTRY_SIZE <= data.len() {
            let e = &data[pos..pos + SECONDARY_ENTRY_SIZE];
            let offset = read_be_u64(&e[0..8]).unwrap_or(u64::MAX);
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&e[16..48]);
            out.push((offset, read_crc32_from_entry(e), hash));
            pos += SECONDARY_ENTRY_SIZE;
        }
        Ok(out)
    }

    /// Structural check for a non-tail chunk (no data read; see
    /// [`Self::reconcile_chunks_on_disk`] for policy).
    fn check_body_chunk(dir: &Path, num: u64) -> Result<(), ImmutableDBError> {
        let chunk_path = dir.join(format!("{num:05}.chunk"));
        let secondary_path = dir.join(format!("{num:05}.secondary"));
        let chunk_len = chunk_path.metadata()?.len();

        if chunk_len == 0 {
            // Empty artifact from a prior `open_for_writing` — harmless.
            return Ok(());
        }
        if !secondary_path.try_exists()? {
            return Err(ImmutableDBError::InconsistentChunk {
                chunk: num,
                reason: format!(
                    "chunk data present ({chunk_len} bytes) but its secondary \
                     index is missing below the chain tail"
                ),
            });
        }
        let secondary_data = fs::read(&secondary_path)?;
        if secondary_data.is_empty() || secondary_data.len() % SECONDARY_ENTRY_SIZE != 0 {
            return Err(ImmutableDBError::InconsistentChunk {
                chunk: num,
                reason: format!(
                    "secondary index is empty or torn ({} bytes) below the chain tail",
                    secondary_data.len()
                ),
            });
        }
        let mut prev_offset: Option<u64> = None;
        let mut pos = 0;
        while pos + SECONDARY_ENTRY_SIZE <= secondary_data.len() {
            let offset = read_be_u64(&secondary_data[pos..pos + 8]).unwrap_or(u64::MAX);
            if offset >= chunk_len || prev_offset.is_some_and(|p| offset <= p) {
                return Err(ImmutableDBError::InconsistentChunk {
                    chunk: num,
                    reason: format!(
                        "secondary entry at byte {pos} has block offset {offset} \
                         (chunk is {chunk_len} bytes, previous offset {prev_offset:?})"
                    ),
                });
            }
            prev_offset = Some(offset);
            pos += SECONDARY_ENTRY_SIZE;
        }
        Ok(())
    }

    /// Full CRC reconciliation + on-disk repair for the tail chunk (see
    /// [`Self::reconcile_chunks_on_disk`] for policy).
    ///
    /// Returns `true` when the chunk no longer exists afterwards (removed
    /// empty artifact or quarantined) — the caller then treats the next
    /// chunk down as the tail and reconciles it too.
    fn reconcile_tail_chunk(dir: &Path, num: u64) -> Result<bool, ImmutableDBError> {
        let chunk_path = dir.join(format!("{num:05}.chunk"));
        let secondary_path = dir.join(format!("{num:05}.secondary"));
        let primary_path = dir.join(format!("{num:05}.primary"));
        let chunk_len = chunk_path.metadata()?.len();

        let (entries, dropped, data_end) = match Self::inspect_tail_chunk(dir, num)? {
            TailChunk::Intact => return Ok(false),
            TailChunk::Empty => {
                // Fresh artifact of a previous open — remove quietly so the
                // chunk number is legitimately reusable.
                Self::remove_tail_chunk(dir, num)?;
                return Ok(true);
            }
            TailChunk::BlocksLost {
                blocks,
                first_hash,
                from_slot,
            } => {
                error!(
                    chunk = num,
                    blocks_lost = blocks,
                    first_hash = %first_hash,
                    from_slot,
                    "ImmutableDB: STORED BLOCKS LOST. The data file of the last chunk is \
                     empty, but its index names blocks. The chunk is removed, and the node \
                     fetches the blocks from its peers again. Check the disk"
                );
                Self::remove_tail_chunk(dir, num)?;
                return Ok(true);
            }
            TailChunk::Unservable { reason } => {
                Self::quarantine_tail_chunk(dir, num, chunk_len, reason)?;
                return Ok(true);
            }
            TailChunk::GoodUpTo {
                entries,
                dropped,
                data_end,
                torn_index_bytes,
            } => {
                if torn_index_bytes > 0 {
                    warn!(
                        chunk = num,
                        torn_bytes = torn_index_bytes,
                        "ImmutableDB: truncating torn trailing bytes from tail chunk's \
                         secondary index"
                    );
                }
                (entries, dropped, data_end)
            }
        };

        warn!(
            chunk = num,
            valid_entries = entries,
            dropped_entries = dropped,
            data_end,
            chunk_len,
            truncated_tail_bytes = chunk_len.saturating_sub(data_end),
            "ImmutableDB: reconciling tail chunk — truncating to the verified \
             prefix; dropped blocks will be re-fetched from peers"
        );

        remove_clean_marker(dir)?;
        // Truncate index first (a shorter index over longer data is the
        // recoverable direction), then the data file.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&secondary_path)?;
        file.set_len((entries * SECONDARY_ENTRY_SIZE) as u64)?;
        file.sync_all()?;
        let file = std::fs::OpenOptions::new().write(true).open(&chunk_path)?;
        file.set_len(data_end)?;
        file.sync_all()?;
        // The primary index no longer matches; remove it (rebuilt on the
        // next finalize/flush for the active chunk; historical interop
        // consumers reconstruct from the secondary).
        remove_if_there(&primary_path)?;
        Ok(false)
    }

    /// What is wrong with the last chunk, if anything. Changes nothing.
    fn inspect_tail_chunk(dir: &Path, num: u64) -> Result<TailChunk, ImmutableDBError> {
        let chunk_path = dir.join(format!("{num:05}.chunk"));
        let secondary_path = dir.join(format!("{num:05}.secondary"));
        let chunk_len = chunk_path.metadata()?.len();

        // An error is not a missing index: the chunk would be quarantined for it.
        let secondary_data = match fs::read(&secondary_path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };

        // No usable index at all.
        if secondary_data.len() < SECONDARY_ENTRY_SIZE {
            return Ok(if chunk_len == 0 {
                TailChunk::Empty
            } else {
                TailChunk::Unservable {
                    reason: "no secondary index",
                }
            });
        }

        // Torn trailing bytes (crash mid-entry-write): drop them.
        let whole = secondary_data.len() - secondary_data.len() % SECONDARY_ENTRY_SIZE;
        let torn_index_bytes = secondary_data.len() - whole;
        let secondary_data = &secondary_data[..whole];

        let mut entries: Vec<(u64, u32)> = Vec::with_capacity(whole / SECONDARY_ENTRY_SIZE);
        let mut pos = 0;
        while pos + SECONDARY_ENTRY_SIZE <= secondary_data.len() {
            let data = &secondary_data[pos..pos + SECONDARY_ENTRY_SIZE];
            let offset = read_be_u64(&data[0..8]).unwrap_or(u64::MAX);
            entries.push((offset, read_crc32_from_entry(data)));
            pos += SECONDARY_ENTRY_SIZE;
        }

        let chunk_data = fs::read(&chunk_path)?;

        // Walk the valid prefix: each entry's data must be in-bounds,
        // contiguous with its neighbour, and CRC-match (unless legacy CRC 0).
        let mut valid = 0usize;
        let mut data_end = 0u64;
        for i in 0..entries.len() {
            let (start, crc) = entries[i];
            if start != data_end {
                break; // non-contiguous / out-of-order — everything after is suspect
            }
            let end = if i + 1 < entries.len() {
                entries[i + 1].0
            } else {
                match Self::find_last_entry_end(&chunk_data, start as usize, crc) {
                    Some(e) => e as u64,
                    None => break,
                }
            };
            if start >= end || end > chunk_data.len() as u64 {
                break;
            }
            if crc != 0 && crc32fast::hash(&chunk_data[start as usize..end as usize]) != crc {
                break;
            }
            valid = i + 1;
            data_end = end;
        }

        if valid == 0 {
            if chunk_len == 0 {
                let first = &secondary_data[..SECONDARY_ENTRY_SIZE];
                return Ok(TailChunk::BlocksLost {
                    blocks: entries.len(),
                    first_hash: Hash32::from_bytes(first[16..48].try_into().expect("32 bytes")),
                    from_slot: read_be_u64(&first[48..56]),
                });
            }
            return Ok(TailChunk::Unservable {
                reason: "no secondary entry verifies against the chunk data",
            });
        }

        if valid == entries.len() && data_end == chunk_len && torn_index_bytes == 0 {
            return Ok(TailChunk::Intact);
        }
        Ok(TailChunk::GoodUpTo {
            entries: valid,
            dropped: entries.len() - valid,
            data_end,
            torn_index_bytes,
        })
    }

    /// #926: quarantine a tail chunk whose data cannot be served: rename the data
    /// file out of the writer's namespace and drop its indexes.
    fn quarantine_tail_chunk(
        dir: &Path,
        num: u64,
        chunk_len: u64,
        reason: &str,
    ) -> Result<(), ImmutableDBError> {
        let chunk_path = dir.join(format!("{num:05}.chunk"));
        let orphan_path = dir.join(format!("{num:05}.chunk.orphaned"));
        warn!(
            chunk = num,
            chunk_len,
            reason,
            orphan = %orphan_path.display(),
            "ImmutableDB: quarantining unservable tail chunk — data preserved, \
             blocks will be re-fetched from peers"
        );
        remove_clean_marker(dir)?;
        // The data goes last: while it is there, the next start finishes this.
        remove_if_there(&dir.join(format!("{num:05}.secondary")))?;
        remove_if_there(&dir.join(format!("{num:05}.primary")))?;
        change()?;
        fs::rename(&chunk_path, &orphan_path)?;
        Ok(())
    }

    /// Remove the chunks `range` between the last block and a tail that is about to be set
    /// aside: until the next start, a block that belongs below them could not be stored.
    /// The last one goes first and the tail after them. If this is interrupted, there is no clean marker
    /// any more, the tail still shows the gap, and the full check cuts there.
    ///
    /// Nothing is removed unless all of them have been read and hold neither data nor
    /// an index entry. That refusal is only a safeguard: the checks before this one
    /// already stop at such a chunk, so no test reaches it.
    fn remove_empty_chunks(
        dir: &Path,
        range: std::ops::Range<u64>,
    ) -> Result<(), ImmutableDBError> {
        let mut empty = Vec::new();
        for chunk in range {
            let Some(data) = read_file(&dir.join(format!("{chunk:05}.chunk")))? else {
                continue;
            };
            let index = read_file(&dir.join(format!("{chunk:05}.secondary")))?;
            if !data.is_empty() || index.is_some_and(|i| i.len() >= SECONDARY_ENTRY_SIZE) {
                return Err(ImmutableDBError::InconsistentChunk {
                    chunk,
                    reason: "it holds data or index entries, but no block before the last \
                             chunk, which does not follow the chain"
                        .into(),
                });
            }
            empty.push(chunk);
        }
        for &chunk in empty.iter().rev() {
            Self::remove_tail_chunk(dir, chunk)?;
        }
        Ok(())
    }

    /// Remove a chunk at the end of the chain, whose data file is empty. That file goes
    /// last: while it is there, the next start finishes this.
    fn remove_tail_chunk(dir: &Path, num: u64) -> Result<(), ImmutableDBError> {
        remove_clean_marker(dir)?;
        for extension in ["secondary", "primary", "chunk"] {
            remove_if_there(&dir.join(format!("{num:05}.{extension}")))?;
        }
        Ok(())
    }

    /// Recover the last indexed block's true end offset by CRC scan.
    ///
    /// The secondary index stores block start offsets only; the last entry's
    /// end is conventionally "end of chunk", which is wrong exactly when a
    /// crash left un-indexed data after it. Scan forward from `start`,
    /// accepting the first position whose running CRC32 matches the stored
    /// checksum AND which is either end-of-data or the start of another
    /// stored block (every stored block is the multi-era envelope
    /// `array(2) [...]`, first byte 0x82 — Byron EBBs included). Legacy
    /// entries (CRC 0) cannot be delimited; fall back to end-of-chunk as
    /// before (finalized legacy chunks have no tails).
    fn find_last_entry_end(chunk_data: &[u8], start: usize, expected_crc: u32) -> Option<usize> {
        if expected_crc == 0 {
            return Some(chunk_data.len());
        }
        if start >= chunk_data.len() {
            return None;
        }
        let mut hasher = crc32fast::Hasher::new();
        let mut pos = start;
        while pos < chunk_data.len() {
            hasher.update(&chunk_data[pos..pos + 1]);
            pos += 1;
            let at_boundary = pos == chunk_data.len() || chunk_data[pos] == 0x82;
            if at_boundary && hasher.clone().finalize() == expected_crc {
                return Some(pos);
            }
        }
        None
    }

    /// Get block CBOR by header hash.
    ///
    /// Verifies CRC32 checksum if one was stored in the secondary index.
    /// On mismatch, logs an error and returns `None` so the caller can
    /// re-fetch from a peer rather than silently propagating corrupt data.
    /// Legacy entries (no stored CRC) are returned without verification.
    ///
    /// A block that is indexed but unreadable is a [`StorageFailure`].
    pub fn get_block(&self, hash: &Hash32) -> Option<Vec<u8>> {
        self.noting_failure(self.read_block(hash))
            .unwrap_or_default()
    }

    /// The block `hash`; `None`: it is not indexed.
    fn read_block(&self, hash: &Hash32) -> Result<Option<Vec<u8>>, ImmutableDBError> {
        // The active chunk's blocks are not readable through a memory map yet.
        if let Some(cbor) = self.pending_block(hash) {
            return Ok(Some(cbor.clone()));
        }
        match self.location(hash)? {
            Some(loc) => self.read_block_at(hash, &loc).map(Some),
            None => Ok(None),
        }
    }

    /// Where the block index has `hash`.
    fn location(&self, hash: &Hash32) -> Result<Option<BlockLocation>, ImmutableDBError> {
        self.block_index.lookup(hash).map_err(|e| {
            // Not damage to one chunk: no block can be found by its hash.
            ImmutableDBError::UnreadableChunk(StorageFailure {
                chunk: self.chunks.last().map_or(0, |c| c.chunk_num),
                first_slot: self.chunks.first().map_or(0, |c| c.first_slot),
                last_slot: self.tip_slot,
                reason: format!("the index of all blocks, hash_index.dat: {e}"),
                os_error: e.raw_os_error(),
            })
        })
    }

    fn not_newer_than_tip(&self, slot: u64, hash: &Hash32) -> ImmutableDBError {
        ImmutableDBError::NotNewerThanTip {
            slot,
            hash: hash.to_hex(),
            tip_slot: self.tip_slot,
            tip: self.tip_hash.to_hex(),
        }
    }

    fn pending_block(&self, hash: &Hash32) -> Option<&Vec<u8>> {
        self.active_chunk.as_ref()?.pending_blocks.get(hash)
    }

    /// Leave `bytes` at the end of the open chunk, as a failed write does that
    /// cannot be taken back.
    #[cfg(test)]
    pub(crate) fn tear_open_chunk_for_test(&mut self, bytes: &[u8]) {
        use std::io::Write;
        let active = self.active_chunk.as_mut().expect("an open chunk");
        (&*active.chunk_file).write_all(bytes).unwrap();
        active.torn = true;
    }

    /// Why this database is no longer written: the first [`StorageFailure`] that a
    /// lookup met, or what stopped the ChainDB it belongs to.
    pub fn storage_failure(&self) -> watch::Receiver<Option<StopCause>> {
        self.stop.subscribe()
    }

    pub(crate) fn stop_state(&self) -> StopState {
        self.stop.clone()
    }

    /// Note that chunk `chunk` cannot be read, as a lookup that meets it does: for
    /// the startup replay, which reads the chunk files itself.
    pub fn note_unreadable_chunk(
        &self,
        chunk: u64,
        reason: String,
        os_error: Option<i32>,
    ) -> StorageFailure {
        let failure = self.storage_failure_in(chunk, reason, os_error);
        self.note_failure(&failure);
        failure
    }

    fn note_failure(&self, failure: &StorageFailure) {
        self.stop.set(StopCause::Unreadable(failure.clone()));
    }

    /// Every lookup returns through here, so that no reader can meet a damaged
    /// chunk without it being known. Haskell does the same where the reads of an
    /// open database meet: `withOpenState` closes it on an `UnexpectedFailure`
    /// (`ImmutableDB/Impl/State.hs`).
    fn noting_failure<T>(&self, found: Result<T, ImmutableDBError>) -> Result<T, ImmutableDBError> {
        if let Err(ImmutableDBError::UnreadableChunk(failure)) = &found {
            self.note_failure(failure);
        }
        found
    }

    /// Check if a block exists by header hash. A block index that cannot be read
    /// is a [`StorageFailure`].
    pub fn has_block(&self, hash: &Hash32) -> bool {
        self.noting_failure(self.location(hash))
            .is_ok_and(|found| found.is_some())
    }

    /// Check that a block exists AND its bytes actually verify (issue #928).
    ///
    /// `has_block` answers from the index alone, which is exactly what a
    /// stale index gets wrong: the flush path used it to skip re-flushing
    /// blocks whose immutable copy was unreachable, silently dropping them
    /// when the volatile copy was then discarded. This variant reads the
    /// block and CRC-verifies it, as [`Self::get_block`]. An indexed copy that
    /// cannot be read is an error, not "absent": the block is behind the tip, so
    /// it cannot be appended again, and the caller must keep the copy it has.
    /// Costs one block read; use on decision paths where a false "present" loses
    /// data, not on hot serving paths.
    pub fn has_verified_block(&self, hash: &Hash32) -> Result<bool, ImmutableDBError> {
        self.noting_failure(self.read_block(hash))
            .map(|block| block.is_some())
    }

    /// Absolute slot of an immutable block, by header hash (#908).
    ///
    /// Every block in the ImmutableDB is by construction on the canonical chain
    /// (the layer is append-only and only ever receives k-deep blocks), so this
    /// is the authoritative "what slot is this canonical hash at?" lookup that
    /// the ChainSync server needs to validate a client's `MsgFindIntersect`
    /// point.
    ///
    /// Resolution: the block index gives the chunk and byte offset; the chunk's
    /// [`ChunkIndex`] maps that offset to the slot, for the chunk being written
    /// as for a finished one.
    ///
    /// `None` is an unknown hash, a VolatileDB-only block included, which the
    /// caller must resolve against the volatile selected chain. An index that
    /// cannot be read is an error: cardano-node's lookup of a point throws then
    /// (`ImmutableDB/Impl/Iterator.hs` `getSlotInfo`, whose `readOffsets` and
    /// `readEntries` are not among its `MissingBlock` answers).
    ///
    /// A Byron EBB is a point like any other: its slot is the first of its epoch,
    /// though the secondary index holds the epoch number (see [`Self::entry_slot`]).
    pub fn slot_of(&self, hash: &Hash32) -> Result<Option<u64>, ImmutableDBError> {
        self.noting_failure(
            self.location(hash)
                .and_then(|found| found.map(|loc| self.indexed_slot(hash, &loc)).transpose()),
        )
    }

    /// The slot of the block that the block index has at `loc`.
    ///
    /// A block that the block index has and its chunk's index lacks is a damaged
    /// database, never a moment in a write: both change in
    /// [`Self::append_block`] only, which has the database to itself
    /// (`&mut self`), and an append that fails changes neither. An open builds
    /// the block index from the chunks or checks it against them.
    fn indexed_slot(&self, hash: &Hash32, loc: &BlockLocation) -> Result<u64, ImmutableDBError> {
        let missing = || {
            let reason = format!("its index has no block {hash} at byte {}", loc.block_offset);
            self.unreadable(loc.chunk_num, reason, None)
        };
        let chunk = self
            .chunks
            .binary_search_by_key(&loc.chunk_num, |c| c.chunk_num)
            .map_err(|_| missing())?;
        let index = self.chunk_index(&self.chunks[chunk])?;
        (0..index.len())
            .find(|&i| index.block_offset(i) == loc.block_offset && index.hash(i) == *hash)
            .map(|i| index.slot(i))
            .ok_or_else(missing)
    }

    /// Total number of blocks across all chunk files.
    pub fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    /// Tip slot of the immutable chain.
    pub fn tip_slot(&self) -> u64 {
        self.tip_slot
    }

    /// Tip hash of the immutable chain.
    pub fn tip_hash(&self) -> Hash32 {
        self.tip_hash
    }

    /// Tip block number of the immutable chain.
    pub fn tip_block_no(&self) -> u64 {
        self.tip_block_no
    }

    /// Whether [`Self::tip_block_no`] was read from the tip block or given with
    /// it. Otherwise the database is empty, or the tip block could not be decoded
    /// and the number is that of `tip.meta` or the number of stored blocks. It can
    /// then be too high, and an earlier run may have written it to `tip.meta`.
    pub fn tip_block_no_is_known(&self) -> bool {
        self.tip_block_no_known
    }

    /// The slots of one chunk; `None` when opened for reading without them.
    pub fn chunk_slots(&self) -> Option<u64> {
        self.chunk_size
    }

    /// Returns `true` if any present chunk's observed slot range contains
    /// `slot` (i.e., `first_slot <= slot <= last_slot` for some chunk).
    ///
    /// This is the inverse of "does `slot` fall in a chunk-level gap". A
    /// chunk-level gap arises when the mithril aggregator's main archive
    /// (covering chunks 0..immutable_file_number) plus the ancillary's
    /// partial chunk at the tip have a missing chunk between them — the
    /// chunk for the ledger snapshot's tip slot is not delivered by either
    /// archive even though that chunk's nominal slot range is between two
    /// present chunks.
    ///
    /// Callers use this to distinguish "empty slot inside a present chunk"
    /// (a real fork — the canonical chain says no block existed at that slot)
    /// from "slot is in a missing chunk's range" (we can't conclude anything;
    /// trust the haskell-ledger snapshot and let ChainSync backfill).
    pub fn chunk_covers_slot(&self, slot: u64) -> bool {
        self.chunks
            .iter()
            .any(|c| c.first_slot <= slot && slot <= c.last_slot)
    }

    #[cfg(test)]
    pub(crate) fn set_tip_hash_for_test(&mut self, hash: Hash32) {
        self.tip_hash = hash;
    }

    /// Directory containing the chunk files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Read tip metadata from a `tip.meta` file in the directory.
    fn read_tip_meta(dir: &Path) -> Option<(u64, Hash32, u64)> {
        let meta_path = dir.join("tip.meta");
        let data = fs::read(&meta_path).ok()?;
        if data.len() < 48 {
            return None;
        }
        let slot = u64::from_be_bytes(data[0..8].try_into().ok()?);
        let mut hash_bytes = [0u8; 32];
        hash_bytes.copy_from_slice(&data[8..40]);
        let block_no = u64::from_be_bytes(data[40..48].try_into().ok()?);
        Some((slot, Hash32::from_bytes(hash_bytes), block_no))
    }

    /// Write tip metadata to a `tip.meta` file.
    pub(crate) fn write_tip_meta(
        dir: &Path,
        slot: u64,
        hash: &Hash32,
        block_no: u64,
    ) -> Result<(), ImmutableDBError> {
        let meta_path = dir.join("tip.meta");
        let mut data = [0u8; 48];
        data[0..8].copy_from_slice(&slot.to_be_bytes());
        data[8..40].copy_from_slice(hash.as_bytes());
        data[40..48].copy_from_slice(&block_no.to_be_bytes());
        #[cfg(test)]
        if let Err(e) = fault::point(fault::Step::TipMeta) {
            fs::write(&meta_path, &data[..20])?;
            return Err(e.into());
        }
        fs::write(&meta_path, data)?;
        Ok(())
    }

    /// The index of a chunk in `chunks`.
    ///
    /// The chunk being written is read from memory, so stepping through it
    /// neither reads nor copies its index.
    fn chunk_index(&self, meta: &ChunkMeta) -> Result<ChunkIndex<'_>, ImmutableDBError> {
        let chunk_num = meta.chunk_num;
        if !meta.ordered {
            return Err(meta.unreadable("its blocks are not in slot order".into(), None));
        }
        let (entries, data_end) = match self.active_chunk.as_ref() {
            Some(active) if active.chunk_num == chunk_num => (
                ChunkEntries::Open(&active.secondary_entries),
                active.current_offset,
            ),
            _ => {
                let unreadable = |ext: &str, e: std::io::Error| {
                    meta.unreadable(format!(".{ext} file: {e}"), e.raw_os_error())
                };
                let path = |ext: &str| self.dir.join(format!("{chunk_num:05}.{ext}"));
                let data = fs::read(path("secondary")).map_err(|e| unreadable("secondary", e))?;
                let end = fs::metadata(path("chunk")).map_err(|e| unreadable("chunk", e))?;
                (ChunkEntries::Finished(data), end.len())
            }
        };
        let index = ChunkIndex {
            chunk_num,
            chunk_size: self.chunk_size,
            entries,
            data_end,
        };
        // An index that ends below the chunk's last block has lost entries.
        let last = index.len().checked_sub(1).map(|i| index.slot(i));
        if last != Some(meta.last_slot) {
            return Err(meta.unreadable(
                format!(
                    "its index ends at slot {last:?}, its last block is at slot {}",
                    meta.last_slot
                ),
                None,
            ));
        }
        Ok(index)
    }

    /// Block `i` of a chunk.
    fn indexed_block(
        &self,
        index: &ChunkIndex<'_>,
        i: usize,
    ) -> Result<FoundBlock, ImmutableDBError> {
        let (slot, hash) = (index.slot(i), index.hash(i));
        let cbor = match self.pending_block(&hash) {
            Some(cbor) => cbor.clone(),
            None => self
                .read_block_at(&hash, &index.location(i))
                .map_err(|e| at_slot(e, slot))?,
        };
        Ok((slot, hash, cbor))
    }

    /// The first block whose slot is not `before`, which must hold for a prefix
    /// of the chain. `None`: it holds for the tip.
    fn first_block_not(
        &self,
        before: impl Fn(u64) -> bool,
    ) -> Result<Option<FoundBlock>, ImmutableDBError> {
        let chunk = self.chunks.partition_point(|c| before(c.last_slot));
        let Some(meta) = self.chunks.get(chunk) else {
            return Ok(None);
        };
        let found = self.chunk_index(meta).and_then(|index| {
            let i = index.partition_point(before);
            self.indexed_block(&index, i).map(Some)
        });
        self.noting_failure(found)
    }

    /// Get the first block strictly after `after_slot`. `None`: the tip is not
    /// after it.
    pub fn get_next_block_after_slot(
        &self,
        after_slot: u64,
    ) -> Result<Option<FoundBlock>, ImmutableDBError> {
        self.first_block_not(|slot| slot <= after_slot)
    }

    /// Get the chain-order successor of the block identified by `(slot, hash)`.
    /// `None`: that block is the tip.
    ///
    /// A Byron Epoch Boundary Block (EBB) shares its absolute slot with the
    /// first main block of the epoch, so a slot-only cursor
    /// ([`Self::get_next_block_after_slot`]) cannot step from the EBB to the
    /// same-slot main block — it would skip it.  This point-aware lookup
    /// locates the entry for `(slot, hash)` in the secondary index and
    /// returns the NEXT entry in chain order (same chunk, or the first entry
    /// of the following chunk), mirroring cardano-node's by-point iterators
    /// (`Ouroboros.Consensus.Storage.ImmutableDB.Impl.getSlotInfo`
    /// disambiguates same-slot EBB/main pairs by header hash).
    ///
    /// A stored block that is not at `slot` is an error: it is not the tip, and
    /// there is no place to continue from. For a hash that is not stored (fork
    /// block, volatile-only cursor) the answer is the strict `slot >` lookup.
    pub fn get_next_block_after_point(
        &self,
        slot: u64,
        hash: &Hash32,
    ) -> Result<Option<FoundBlock>, ImmutableDBError> {
        self.noting_failure(self.successor(slot, hash))
    }

    fn successor(&self, slot: u64, hash: &Hash32) -> Result<Option<FoundBlock>, ImmutableDBError> {
        // The one chunk that can hold a block at `slot`: a same-slot pair is
        // never split, both belong to the chunk that covers the slot.
        let chunk = self.chunks.partition_point(|c| c.last_slot < slot);
        if let Some(meta) = self.chunks.get(chunk) {
            let index = self.chunk_index(meta)?;
            let cursor = (index.partition_point(|s| s < slot)..index.len())
                .take_while(|&i| index.slot(i) == slot)
                .find(|&i| index.hash(i) == *hash);
            if let Some(i) = cursor {
                if i + 1 < index.len() {
                    return self.indexed_block(&index, i + 1).map(Some);
                }
                let Some(next) = self.chunks.get(chunk + 1) else {
                    return Ok(None);
                };
                return self.indexed_block(&self.chunk_index(next)?, 0).map(Some);
            }
        }
        if self.has_block(hash) {
            return Err(ImmutableDBError::NotAtSlot {
                slot,
                hash: hash.to_hex(),
            });
        }
        self.get_next_block_after_slot(slot)
    }

    /// Get the first block at or after a given slot (inclusive `>=` comparison).
    ///
    /// Unlike [`Self::get_next_block_after_slot`] which uses strict `>`, this
    /// method includes blocks at exactly `slot`.  Used to serve the genesis EBB
    /// at slot 0 when the ChainSync cursor is at Origin.
    pub fn get_block_at_or_after_slot(
        &self,
        slot: u64,
    ) -> Result<Option<FoundBlock>, ImmutableDBError> {
        self.first_block_not(|s| s < slot)
    }

    /// Get blocks in slot range `[from_slot, to_slot]` inclusive.
    ///
    /// Uses the batched [`ChunkReader::read_ranges`] API to read all
    /// matching blocks from each finished chunk file in a single I/O operation
    /// when possible (e.g. io_uring submits all reads at once).
    pub fn get_blocks_in_slot_range(
        &self,
        from_slot: u64,
        to_slot: u64,
    ) -> Result<Vec<Vec<u8>>, ImmutableDBError> {
        self.noting_failure(self.read_slot_range(from_slot, to_slot))
    }

    fn read_slot_range(
        &self,
        from_slot: u64,
        to_slot: u64,
    ) -> Result<Vec<Vec<u8>>, ImmutableDBError> {
        let mut result = Vec::new();
        let reader = chunk_reader::default_reader();

        for meta in self.chunks_in_slot_range(from_slot, to_slot) {
            let index = self.chunk_index(meta)?;
            let wanted = Self::entries_in_slot_range(&index, from_slot, to_slot);
            if matches!(index.entries, ChunkEntries::Open(_)) {
                for i in wanted {
                    result.push(self.indexed_block(&index, i)?.2);
                }
                continue;
            }
            let points: Vec<_> = wanted
                .clone()
                .map(|i| (index.slot(i), index.hash(i)))
                .collect();
            let ranges = wanted
                .map(|i| self.byte_range(&index.location(i)))
                .collect::<Result<Vec<_>, _>>()?;
            let chunk_path = self.dir.join(format!("{:05}.chunk", meta.chunk_num));
            let blocks = reader.read_ranges(&chunk_path, &ranges);
            for (((slot, hash), range), bytes) in points.into_iter().zip(ranges).zip(blocks) {
                let cbor = self.verified(&hash, meta.chunk_num, range, bytes);
                result.push(cbor.map_err(|e| at_slot(e, slot))?);
            }
        }

        Ok(result)
    }

    /// The chunks that can hold a block in `[from_slot, to_slot]`.
    fn chunks_in_slot_range(
        &self,
        from_slot: u64,
        to_slot: u64,
    ) -> impl Iterator<Item = &ChunkMeta> {
        let start = self.chunks.partition_point(|c| c.last_slot < from_slot);
        self.chunks[start..]
            .iter()
            .take_while(move |c| c.first_slot <= to_slot)
    }

    /// Positions of a chunk's entries with a slot in `[from_slot, to_slot]`.
    fn entries_in_slot_range(
        index: &ChunkIndex<'_>,
        from_slot: u64,
        to_slot: u64,
    ) -> std::ops::Range<usize> {
        let start = index.partition_point(|s| s < from_slot);
        start..index.partition_point(|s| s <= to_slot).max(start)
    }

    /// Count the blocks in slot range `[from_slot, to_slot]` inclusive, from the secondary
    /// indexes alone: no block body is read.
    pub fn count_blocks_in_slot_range(
        &self,
        from_slot: u64,
        to_slot: u64,
    ) -> Result<usize, ImmutableDBError> {
        let mut count = 0;
        for meta in self.chunks_in_slot_range(from_slot, to_slot) {
            let index = self.noting_failure(self.chunk_index(meta))?;
            count += Self::entries_in_slot_range(&index, from_slot, to_slot).len();
        }
        Ok(count)
    }

    /// Open an ImmutableDB for writing, appending to existing chunk files.
    ///
    /// Scans existing chunks read-only (like `open`), then enters write mode.
    /// No chunk file is created here: which chunk a block belongs to is a
    /// function of its slot, so the first `append_block` opens it.
    ///
    /// # The chunk size, and why it is not the epoch length
    ///
    /// cardano-node derives the chunk size ONCE, from the Byron genesis, and
    /// holds it constant for the entire chain regardless of era — mainnet and
    /// preprod use 21600 slots (`10 * k`, k = 2160) and preview 4320 (k = 432).
    /// A Shelley epoch of 432000 slots therefore spans **20 chunks**, not one.
    ///
    /// Naming a chunk after the epoch (which dugite did until #1081) makes the
    /// two agree only for Byron, where the epoch length happens to equal the
    /// chunk size. Everywhere else the numbering drifts, and consensus — which
    /// locates a block by computing `slot / chunk_size` and opening that file —
    /// asks for a chunk that was never written.
    ///
    /// # Parameters
    /// - `chunk_size`: slots per chunk, `10 * k` from the Byron genesis
    pub fn open_for_writing(dir: &Path, chunk_size: u64) -> Result<Self, ImmutableDBError> {
        Self::open_for_writing_with_config(dir, &ImmutableConfig::default(), chunk_size)
    }

    /// Open an ImmutableDB for writing with the given config.
    ///
    /// See [`Self::open_for_writing`] for the meaning of `chunk_size`.
    pub fn open_for_writing_with_config(
        dir: &Path,
        config: &ImmutableConfig,
        chunk_size: u64,
    ) -> Result<Self, ImmutableDBError> {
        Self::open_for_writing_checked(
            dir,
            config,
            chunk_size,
            &GenesisStart::default(),
            shelley_body_check,
            None,
        )
    }

    /// [`Self::open_for_writing_with_config`] with the body check that the
    /// validation of the stored blocks uses.
    ///
    /// Without the clean marker every stored block is checked first, as
    /// cardano-node does (`Node.hs` L516-522), and the chain is cut at the first
    /// damaged one. With it, only the blocks of the last chunk are, and their index
    /// entries are compared with them; of the others the
    /// indexes are looked over and that each chunk follows the one before. What that
    /// finds is then settled by the full check. A chain that ends in blocks this program does
    /// not support ends the start, see [`ImmutableDBError::Unsupported`].
    ///
    /// `genesis`: what the first block of the chain may name as its parent,
    /// see [`validate`].
    ///
    /// With `is_final`, each checked block has to have the endorser block that it certifies, and
    /// the chain is cut before the first that has not (`immCheckExternalCompleteness`,
    /// ouroboros-consensus 12.0.1 `ChainDB/Impl.hs`). Then the endorser block and the blocks
    /// are fetched again. After a clean stop that is the last chunk alone.
    pub fn open_for_writing_checked(
        dir: &Path,
        config: &ImmutableConfig,
        chunk_size: u64,
        genesis: &GenesisStart,
        body_check: BodyCheck,
        is_final: Option<IsFinal>,
    ) -> Result<Self, ImmutableDBError> {
        if chunk_size == 0 {
            return Err(ImmutableDBError::Io(std::io::Error::other(
                "ImmutableDB chunk_size must be non-zero",
            )));
        }
        // The chunk size decides the on-disk layout, so it must be the same on
        // every open of the same database. It is derived from the Byron
        // genesis `k`, and dugite falls back to a DEFAULT k when that file
        // cannot be read — which would silently re-lay the database at 21600
        // slots per chunk on a network that uses 4320. Record it once and
        // refuse a mismatch, so a misconfiguration is a startup error rather
        // than a database no implementation can read.
        let recorded_path = dir.join(CHUNK_SIZE_MARKER);
        let is_recorded = match fs::read_to_string(&recorded_path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            Some(recorded) if recorded != chunk_size => {
                return Err(ImmutableDBError::InconsistentChunk {
                    chunk: 0,
                    reason: format!(
                        "this database was written with {recorded} slots per chunk but \
                         the node is configured for {chunk_size} (Byron genesis k = {}). \
                         Check the Byron genesis file for this network; opening would \
                         produce a layout no implementation can read",
                        chunk_size / 10
                    ),
                });
            }
            recorded => recorded.is_some(),
        };

        // `scan` repairs the end of the chain, so blocks that are not supported have to be
        // told before it. Whether there is damage before them is then settled by the full
        // check, which without such damage ends the start.
        let clean = has_clean_marker(dir)? && unsupported_end(dir)?.is_none();
        if !clean {
            validate_from(dir, chunk_size, genesis, body_check, is_final)?.apply()?;
        }
        // Not before the check: a start that it ends changes no file.
        if !is_recorded {
            fs::write(&recorded_path, chunk_size.to_string())?;
        }
        let mut db = match Self::scan(dir, config, Some(chunk_size), None) {
            Err(ImmutableDBError::InconsistentChunk { chunk, reason }) if clean => {
                warn!(
                    chunk,
                    reason, "ImmutableDB: this chunk is not as it should be"
                );
                validate_from(dir, chunk_size, genesis, body_check, None)?.apply()?;
                Self::scan(dir, config, Some(chunk_size), None)?
            }
            opened => opened?,
        };
        // After `scan`, which cuts off what one append leaves that did not finish.
        if clean && !last_chunk_is_intact(dir, chunk_size, body_check)? {
            warn!(
                "ImmutableDB: the index of the last chunk is not the one its blocks give, or \
                 they do not follow each other"
            );
            validate_from(dir, chunk_size, genesis, body_check, None)?.apply()?;
            db = Self::scan(dir, config, Some(chunk_size), None)?;
        }

        if let Some(is_final) = is_final.filter(|_| clean) {
            if cut_last_chunk_without_endorser_block(dir, chunk_size, body_check, is_final)? {
                db = Self::scan(dir, config, Some(chunk_size), None)?;
            }
        }

        db.chunk_size = Some(chunk_size);
        db.stop.remove_marker_in(dir);

        // A database begun before #1081 carries chunks whose number does not match
        // their contents' slots. Reads still work (they go through the hash index),
        // and appending goes on (`shift_of_old_numbers`), but cannot repair what is
        // there. Any chunk counts, not only the last: v2.8.0 went on with the numbers
        // of the slots where it could.
        if let Some(old) = first_old_number(&db.chunks, chunk_size) {
            warn!(
                chunk = old.chunk_num,
                first_slot = old.first_slot,
                last_slot = old.last_slot,
                "ImmutableDB: this database was begun by dugite v2.7.1 or older, which did \
                 not number the chunk files by slot. dugite goes on with it, but cardano-node \
                 cannot read it. Re-creating it is recommended: `dugite-node mithril-import`, \
                 or a sync into a new database directory"
            );
        }

        debug!(
            chunk_size,
            existing_chunks = db.chunks.len(),
            "ImmutableDB opened for writing"
        );

        Ok(db)
    }

    /// How far the chunk numbers of a database from v2.7.1 or older (#1081) are from
    /// `slot / chunk_size`; 0 for every other one. Those versions named a chunk after
    /// the epoch, or after the chunk before it at every start, so by its slot the next
    /// block can belong
    /// - in a chunk below the last one: it would have to go before stored blocks;
    /// - far above it: on preview an epoch is 20 chunks, so a database that followed
    ///   the chain is tens of thousands of numbers behind, and each would get its
    ///   three files.
    ///
    /// The numbers therefore go on from the last one, in the pace of the slots. dugite
    /// does not need them to fit; cardano-node cannot read such a database either way.
    fn shift_of_old_numbers(&self, chunk_size: u64) -> i64 {
        self.chunks.last().map_or(0, |tail| {
            tail.chunk_num as i64 - (tail.last_slot / chunk_size) as i64
        })
    }

    /// Make `target` the active chunk, finalizing whatever preceded it and
    /// materialising any chunk range the chain skipped over.
    ///
    /// Chunks are append-only and strictly increasing, so a target at or below
    /// the active chunk is a caller error and is refused rather than silently
    /// truncating a written file.
    fn roll_to_chunk(&mut self, target: u64, chunk_size: u64) -> Result<(), ImmutableDBError> {
        // The chunk immediately after the last one that exists on disk — where
        // a gap, if any, begins.
        let gap_from = match self.active_chunk.as_ref() {
            Some(active) => {
                if target == active.chunk_num {
                    return Ok(());
                }
                if target < active.chunk_num {
                    return Err(ImmutableDBError::NoPlace {
                        chunk: target,
                        reason: format!(
                            "block belongs in chunk {target} but chunk {} is already \
                             open for writing — blocks must be appended in slot order",
                            active.chunk_num
                        ),
                    });
                }
                let n = active.chunk_num;
                self.finalize_active_chunk(chunk_size)?;
                n + 1
            }
            // First append of this session.
            None => match self.last_chunk_on_disk {
                // The block belongs in the chunk the last session left behind:
                // continue it rather than starting a new one. A restart lands
                // here on almost every block, since a chunk spans `10 * k`
                // slots and a node rarely stops exactly on that boundary.
                Some(tail) if target == tail => {
                    return self.reopen_chunk_for_append(tail, chunk_size);
                }
                Some(tail) if target < tail => {
                    return Err(ImmutableDBError::NoPlace {
                        chunk: target,
                        reason: format!(
                            "block belongs in chunk {target} but the database already \
                             holds chunk {tail}; appending would rewrite history"
                        ),
                    });
                }
                // The last session filled it, or could not finish it, and wrote no
                // primary index or one that is too old. Nothing would write it later:
                // the check of a start does not look at that file, where
                // cardano-node's writes it again if it differs (`validateChunk`,
                // `ImmutableDB/Impl/Validation.hs`).
                Some(tail) => {
                    self.reopen_chunk_for_append(tail, chunk_size)?;
                    self.finalize_active_chunk(chunk_size)?;
                    tail + 1
                }
                // Nothing on disk. Upstream measures its gap from
                // `firstChunkNo` in exactly this situation, so a fresh
                // database whose first block is not in chunk 0 still gets
                // chunk 0 — an ImmutableDB is a chain from its own start, not
                // a sparse map.
                None => 0,
            },
        };

        // A slot range with no blocks in it still gets its files. Consensus's
        // iterator walks chunk numbers one at a time and reads each chunk's
        // primary index to find the next filled slot; an absent file is not
        // read as "empty", it raises `FsResourceDoesNotExist` and aborts the
        // open. Upstream keeps the sequence dense for the same reason —
        // `appendBlockImpl` starts `countChunks chunk initialChunk` new chunks
        // when a block skips ahead, not just the one it needs (issue #1081). Like
        // upstream, without a limit: a wrong slot does not get here, because a block
        // is copied only once it is validated and k blocks deep.
        //
        // Deliberately NOT recorded in `chunks`: that vector is a list of
        // chunks that HOLD blocks, kept sorted by slot, and every reader
        // binary-searches it with `partition_point(|c| c.last_slot < slot)`.
        // An empty chunk has no slot range to sort by, and inserting a
        // sentinel range makes the predicate non-monotonic, at which point
        // `partition_point` may return any boundary and deep-history reads
        // silently skip chunks. `open()` omits them for the same reason —
        // it skips any chunk whose secondary index is empty — so this keeps
        // the two paths agreeing. `last_chunk_on_disk` is what tracks the
        // files themselves.
        Self::write_empty_chunks(&self.dir, gap_from..target, chunk_size)?;

        let chunk_path = self.dir.join(format!("{target:05}.chunk"));
        // #926 belt-and-braces: after reconciliation every non-empty chunk file
        // is indexed, so a collision here means the caller is re-writing history
        // (or the database predates #1081 and its tail overshot into this
        // chunk's range). Refuse to truncate rather than trust that reasoning.
        if let Ok(meta) = chunk_path.metadata() {
            if meta.len() > 0 {
                return Err(ImmutableDBError::NoPlace {
                    chunk: target,
                    reason: format!(
                        "refusing to reuse chunk number {target}: target chunk file \
                         already contains {} bytes of data",
                        meta.len()
                    ),
                });
            }
        }
        let file = std::fs::File::create(&chunk_path)?;
        let secondary_path = self.dir.join(format!("{target:05}.secondary"));
        let secondary_file = std::fs::File::create(&secondary_path)?;

        let active = ActiveChunk {
            chunk_num: target,
            chunk_file: Arc::new(file),
            secondary_file: Arc::new(secondary_file),
            secondary_entries: Vec::new(),
            current_offset: 0,
            torn: false,
            pending_blocks: HashMap::new(),
        };
        self.durability.publish(&active, &self.dir);
        self.active_chunk = Some(active);
        self.last_chunk_on_disk = Some(target);
        Ok(())
    }

    /// Continue writing into a chunk a previous session left on disk.
    ///
    /// A chunk covers a fixed slot range, so a restart almost always lands
    /// back inside the chunk it stopped in. Its existing blocks stay where
    /// they are — the file is opened for APPEND and the secondary index is
    /// read back so subsequent offsets continue from the right place.
    fn reopen_chunk_for_append(
        &mut self,
        chunk_num: u64,
        chunk_size: u64,
    ) -> Result<(), ImmutableDBError> {
        let chunk_path = self.dir.join(format!("{chunk_num:05}.chunk"));
        let secondary_path = self.dir.join(format!("{chunk_num:05}.secondary"));

        // The chunk is on disk (`last_chunk_on_disk`).
        let current_offset = chunk_path.metadata()?.len();

        // Reconciliation at open already truncated both files to a mutually
        // consistent prefix (#926), so what is here is what we continue from.
        let secondary_data = read_file(&secondary_path)?.unwrap_or_default();
        let mut secondary_entries = Vec::with_capacity(secondary_data.len() / SECONDARY_ENTRY_SIZE);
        for (i, raw) in secondary_data
            .chunks_exact(SECONDARY_ENTRY_SIZE)
            .enumerate()
        {
            let block_offset = read_be_u64(&raw[0..8]).unwrap_or(0);
            let block_or_ebb = read_be_u64(&raw[48..56]).unwrap_or(0);
            let mut header_hash = [0u8; 32];
            header_hash.copy_from_slice(&raw[16..48]);
            // An EBB is the chunk's first entry AND carries the chunk's own
            // number — but at chunk 0 those two conditions are also met by a
            // regular block at slot 0, and the two are NOT interchangeable:
            // they belong at relative slots 0 and 1. A Shelley-from-genesis
            // chain such as preview has the slot-0 block and no EBB at all.
            //
            // cardano-node never has to guess: `getEntry` takes `IsEBB` as an
            // input, recovered from the block itself while parsing the chunk
            // file. Do the same and read the envelope — a Byron EBB is
            // `[0, ebb]`, CBOR `0x82 0x00`, where a regular block is
            // `0x82 0x01`.
            let is_ebb = i == 0
                && block_or_ebb == chunk_num
                && Self::first_block_is_ebb_envelope(&chunk_path)?;
            secondary_entries.push(SecondaryEntry {
                block_offset,
                header_hash,
                // Restore the in-memory invariant: `slot` is the real slot.
                slot: if is_ebb {
                    chunk_num.saturating_mul(chunk_size)
                } else {
                    block_or_ebb
                },
                checksum: u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]),
                header_offset: u16::from_be_bytes([raw[8], raw[9]]),
                header_size: u16::from_be_bytes([raw[10], raw[11]]),
                is_ebb,
            });
        }

        let chunk_file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&chunk_path)?;
        let secondary_file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&secondary_path)?;

        debug!(
            chunk = chunk_num,
            entries = secondary_entries.len(),
            current_offset,
            "ImmutableDB: continuing the tail chunk"
        );

        let active = ActiveChunk {
            chunk_num,
            chunk_file: Arc::new(chunk_file),
            secondary_file: Arc::new(secondary_file),
            secondary_entries,
            current_offset,
            torn: false,
            pending_blocks: HashMap::new(),
        };
        self.durability.publish(&active, &self.dir);
        self.active_chunk = Some(active);
        Ok(())
    }

    /// Whether a chunk file's FIRST block is a Byron Epoch Boundary Block.
    ///
    /// Reads the two-byte envelope rather than inferring it from the index:
    /// `0x82 0x00` is `[0, ebb]`, `0x82 0x01` a regular Byron block, and a
    /// Shelley+ block carries its own era tag. Cheap — two bytes, once per
    /// chunk reopen — and it is the only way to separate chunk 0's EBB from
    /// chunk 0's slot-0 block, which are indistinguishable in the index.
    fn first_block_is_ebb_envelope(chunk_path: &Path) -> std::io::Result<bool> {
        use std::io::Read;
        let mut envelope = Vec::with_capacity(2);
        std::fs::File::open(chunk_path)?
            .take(2)
            .read_to_end(&mut envelope)?;
        Ok(envelope == [0x82, 0x00])
    }

    /// Write the three files of each chunk in `range`, which contain no blocks.
    ///
    /// Empty `.chunk` and `.secondary`, and a `.primary` whose offsets are all
    /// zero — the shape upstream's `backfillChunk` produces for a chunk it
    /// starts and immediately finalises.
    ///
    /// They are at the end of the database until the next block is stored, and every
    /// open removes empty chunks there (`reconcile_tail_chunk`), whatever is in their
    /// indexes. So nothing has to be whole if this is cut off, and no file needs a
    /// temporary name. All of them must be durable before that block is: one fsync for
    /// each index, and one of the directory for all names.
    fn write_empty_chunks(
        dir: &Path,
        range: std::ops::Range<u64>,
        chunk_size: u64,
    ) -> Result<(), ImmutableDBError> {
        use std::io::Write;

        if range.is_empty() {
            return Ok(());
        }
        // The same for every chunk: it has no entry.
        let index = Self::primary_index(range.start, chunk_size, &[]);
        for chunk_num in range {
            std::fs::File::create(dir.join(format!("{chunk_num:05}.chunk")))?;
            std::fs::File::create(dir.join(format!("{chunk_num:05}.secondary")))?;
            let mut primary = std::fs::File::create(dir.join(format!("{chunk_num:05}.primary")))?;
            #[cfg(test)]
            fault::point(fault::Step::EmptyChunk).inspect_err(|_| {
                let _ = primary.write_all(&index[..1]);
            })?;
            primary.write_all(&index)?;
            primary.sync_data()?;
        }
        sync_dir(dir)?;
        Ok(())
    }

    /// Finalize the active chunk: fsync its data and write its primary index.
    /// Leaves the DB with no active chunk, or, on an error, unchanged.
    fn finalize_active_chunk(&mut self, chunk_size: u64) -> Result<(), ImmutableDBError> {
        let Some(active) = self.active_chunk.as_mut() else {
            return Ok(());
        };
        active.cut_to_last_block()?;

        // Fsync the chunk file, then the secondary index, then the
        // directory, in that order: a crash must not leave the chunk with
        // missing tail data while the secondary index already references those
        // blocks. The secondary entries were appended incrementally on every
        // append_block (issue #926), so the fsync makes them recoverable.
        //
        // The chunk stays the active one, and the durability handle keeps
        // pointing at it, until the LAST step below succeeds. If any step
        // fails, its blocks are still served from memory, the next
        // `make_durable` re-syncs it or fails (so the VolatileDB refuses to drop
        // the WAL entries of blocks that are not durable), and the next append
        // finalizes it again: no chunk is left behind without its primary
        // index, which cardano-node needs (#1751).
        self.durability.make_durable()?;

        // As cardano-node's `validateChunk`, only if it is missing or another one: the
        // last chunk of an earlier session can have the right one, after an import for
        // example.
        let index = Self::primary_index(active.chunk_num, chunk_size, &active.secondary_entries);
        let path = self.dir.join(format!("{:05}.primary", active.chunk_num));
        if fs::read(path).ok().as_ref() != Some(&index) {
            Self::write_primary_index(
                &self.dir,
                active.chunk_num,
                chunk_size,
                &active.secondary_entries,
            )?;
        }

        #[cfg(test)]
        if self.fail_finalize_for_test {
            return Err(ImmutableDBError::Io(std::io::Error::other(
                "injected finalize failure",
            )));
        }

        // Every durability step succeeded (chunk, secondary, directory, primary
        // index): only now does the handle stop pointing at this chunk.
        self.durability.clear();

        debug!(chunk = active.chunk_num, "ImmutableDB: chunk finalized");
        self.active_chunk = None;
        Ok(())
    }

    /// Record a chunk's slot range, replacing any entry it already has.
    ///
    /// Upsert, never push: a chunk REOPENED for append across a restart already
    /// has an entry from the open scan, and a second one would make a range
    /// return its blocks twice.
    ///
    /// `chunks` is kept sorted by slot because every reader binary-searches it.
    /// The chunk being written is the last one.
    fn upsert_chunk_meta(chunks: &mut Vec<ChunkMeta>, chunk_num: u64, first: u64, last: u64) {
        if let Some(existing) = chunks.iter_mut().rev().find(|c| c.chunk_num == chunk_num) {
            existing.first_slot = first;
            existing.last_slot = last;
        } else {
            chunks.push(ChunkMeta {
                chunk_num,
                first_slot: first,
                last_slot: last,
                ordered: true,
            });
        }
    }

    /// Append a block to the active chunk.
    ///
    /// The block is visible to every lookup when this returns.
    ///
    /// `slot` is always the block's own slot, EBB or not.
    ///
    /// For a Byron Epoch Boundary Block (`is_ebb = true`) the secondary index
    /// records the EPOCH NUMBER rather than the slot — upstream's `BlockOrEBB`
    /// is a union and `chunkSlotForBlockOrEBB` dispatches on it:
    ///
    /// ```haskell
    /// data BlockOrEBB = Block !SlotNo | EBB !EpochNo
    /// chunkSlotForBoundaryBlock ci epoch = ... unsafeEpochNoToChunkNo epoch ...
    /// ```
    ///
    /// The epoch is DERIVED here rather than demanded from the caller. dugite's
    /// Byron decoder sets an EBB's slot to `epoch * byron_epoch_length`, and the
    /// chunk size *is* the Byron epoch length, so `slot / chunk_size` recovers
    /// the epoch exactly. Requiring the caller to substitute the epoch number
    /// for the slot is what produced a mainnet secondary index carrying
    /// `…, 21600, 21600, …` — the EBB's slot where its epoch number belonged,
    /// which cardano-node rejects as non-increasing (issue #1081).
    pub fn append_block(
        &mut self,
        slot: u64,
        _block_no: u64,
        hash: &Hash32,
        cbor: &[u8],
        is_ebb: bool,
    ) -> Result<(), ImmutableDBError> {
        let chunk_size = self.chunk_size.ok_or_else(|| {
            ImmutableDBError::Io(std::io::Error::other("ImmutableDB not opened for writing"))
        })?;

        // Closed for writing at the first failure, as `withOpenState` closes the
        // database "to prevent further appending to a database in a potentially
        // inconsistent state" (`ImmutableDB/Impl/State.hs`). What is appended after
        // the damage would only be cut off again at the next start.
        match self.stop.cause() {
            None => {}
            Some(StopCause::Unreadable(failure)) => {
                return Err(ImmutableDBError::UnreadableChunk(failure));
            }
            Some(cause) => return Err(ImmutableDBError::Io(cause.into())),
        }
        // The chunk is a function of the block, not of when the DB was opened.
        let by_slot = slot / chunk_size;
        // cardano-node compares the slot, then "an EBB comes before the block of
        // its slot" (`CompareTip`), and refuses what is not after its tip
        // (`appendBlockImpl`). The slot lookups binary-search on that order.
        if self.total_blocks > 0 && slot < self.tip_slot {
            return Err(self.not_newer_than_tip(slot, hash));
        }
        if self.may_have_clean_marker {
            remove_clean_marker(&self.dir)?;
            self.may_have_clean_marker = false;
        }
        if self.active_chunk.is_none() {
            // Once in a session: from the first append on a chunk is open.
            self.chunk_shift = self.shift_of_old_numbers(chunk_size);
            if self.chunk_shift != 0 {
                info!(
                    shift = self.chunk_shift,
                    chunk = by_slot.saturating_add_signed(self.chunk_shift),
                    "ImmutableDB: new blocks go on with the chunk numbers of dugite v2.7.1 \
                     and older, not with those of their slots"
                );
            }
        }
        if is_ebb && self.chunk_shift != 0 {
            return Err(ImmutableDBError::NoPlace {
                chunk: by_slot,
                reason: format!(
                    "it is a Byron boundary block, which is stored under the number of its \
                     epoch, and the chunks of this database are numbered as v2.7.1 and older \
                     did, {} away from that",
                    self.chunk_shift
                ),
            });
        }
        let target = by_slot.saturating_add_signed(self.chunk_shift);
        self.roll_to_chunk(target, chunk_size)?;

        let active = self
            .active_chunk
            .as_mut()
            .expect("roll_to_chunk installs an active chunk");

        if self.total_blocks > 0 && slot == self.tip_slot {
            let after_ebb = active.secondary_entries.last().is_some_and(|e| e.is_ebb);
            if is_ebb || !after_ebb {
                return Err(self.not_newer_than_tip(slot, hash));
            }
        }

        let block_offset = active.current_offset;

        // Compute CRC32 of the block CBOR for integrity verification
        let checksum = crc32fast::hash(cbor);

        // Extract header offset and size for db-sync compatibility
        let (header_offset, header_size) = extract_header_bounds(cbor);

        // Persist the secondary entry incrementally (issue #926) and buffer
        // it (plus the block data) for reads and primary-index generation.
        let entry = SecondaryEntry {
            block_offset,
            header_hash: *hash.as_bytes(),
            slot,
            checksum,
            header_offset,
            header_size,
            is_ebb,
        };
        active.write_block(
            cbor,
            &entry.encode(active.chunk_num),
            #[cfg(test)]
            std::mem::take(&mut self.fail_secondary_write_for_test),
        )?;
        active.current_offset += cbor.len() as u64;
        active.secondary_entries.push(entry);
        active.pending_blocks.insert(*hash, cbor.to_vec());
        Self::upsert_chunk_meta(
            &mut self.chunks,
            active.chunk_num,
            active.secondary_entries[0].slot,
            slot,
        );

        // Update index for immediate reads
        let block_end = active.current_offset;
        self.block_index.insert(
            *hash,
            BlockLocation {
                chunk_num: active.chunk_num,
                block_offset,
                block_end,
            },
        );

        // Store checksum for read-time verification
        self.checksums.insert(*hash, checksum);

        self.total_blocks += 1;
        if slot >= self.tip_slot {
            self.tip_slot = slot;
            self.tip_hash = *hash;
            self.tip_block_no = _block_no;
            self.tip_block_no_known = true;
        }

        Ok(())
    }

    /// Make the tail chunk, its secondary index and the directory durable.
    ///
    /// Opening does not fsync a pristine tail chunk, so after a crash the blocks
    /// flushed into it may be in the page cache only. Anything that durably
    /// drops the WAL entries of such blocks (the open-time prune) must run
    /// after this, and refuse if it fails. A no-op for a read-only open or an
    /// empty store.
    pub fn sync_tail(&self) -> std::io::Result<()> {
        #[cfg(test)]
        test_events::record("tail_sync");
        if self.chunk_size.is_none() {
            return Ok(());
        }
        if let Some(chunk) = self.last_chunk_on_disk {
            for ext in ["chunk", "secondary"] {
                let path = self.dir.join(format!("{chunk:05}.{ext}"));
                match std::fs::File::open(&path) {
                    Ok(f) => f.sync_all()?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            sync_dir(&self.dir)?;
        }
        Ok(())
    }

    /// A handle that makes the blocks appended so far durable; see
    /// [`DurabilityHandle`].
    pub fn durability_handle(&self) -> DurabilityHandle {
        self.durability.clone()
    }

    /// Flush the active chunk's data and secondary index to disk without
    /// starting a new chunk, and stamp the clean-shutdown marker.
    ///
    /// Call this on graceful shutdown only — the marker asserts that all
    /// on-disk state (including the mmap hash index) was written by an
    /// orderly stop. If a periodic flush is ever introduced, it must NOT
    /// write the marker (see [`CLEAN_MARKER`]).
    ///
    /// After a [`StopCause`] that requires recovery nothing is written, no marker
    /// either: as in cardano-node, the database is closed at the failure and the next
    /// start validates all of it (`ImmutableDB/Impl/State.hs`, `Node/Recovery.hs`).
    ///
    /// After any other cause the marker is written, and what the failed write left
    /// is gone by then or found by every open:
    /// - the active chunk and its secondary index are cut back to the last whole
    ///   block here, or there is no marker. There is none after a failed sync of them
    ///   either (see [`DurabilityHandle::make_durable`]);
    /// - with no active chunk there is nothing to cut. Either nothing was appended in
    ///   this run, or the last chunk was finalized, durable and with its primary
    ///   index, and the next one, or an empty one before it, could not be begun: they
    ///   hold no block, and every open removes such chunks at the end and corrects
    ///   `tip.meta`;
    /// - a primary index appears under its name only when it is whole;
    /// - `tip.meta` comes before the marker, so a failed write leaves none;
    /// - the hash index is changed in place, and an open with a marker checks only
    ///   its size and the last block of every chunk. After a failed write of the
    ///   ImmutableDB it is removed, and built again from the secondary indexes.
    pub fn flush(&mut self) -> Result<(), ImmutableDBError> {
        if self.stop.requires_recovery() {
            // The marker is gone, unless the first try failed.
            self.stop.require_recovery();
            return Ok(());
        }

        // Read before the mutable borrow of `active_chunk` below.
        let Some(chunk_size) = self.chunk_size else {
            // Read-only: nothing to flush and no claim to make about the
            // on-disk state.
            return Ok(());
        };

        let active = match self.active_chunk.as_mut() {
            Some(a) => a,
            None => {
                // Opened for writing but no block was ever appended, so there
                // is no active chunk. The on-disk state is still exactly what
                // the last graceful stop left, so stamp the marker — otherwise
                // an open/close with no writes would force the next open to
                // rebuild the hash index for nothing (#928).
                self.persist_block_index()?;
                self.stamp_clean_marker()?;
                return Ok(());
            }
        };

        // Fsync chunk data to guarantee durability. Without sync_data(), the OS
        // may buffer writes indefinitely and a crash could lose the tail of the
        // active chunk.
        active.cut_to_last_block()?;
        active.chunk_file.sync_data()?;

        // The secondary entries were appended incrementally on every
        // append_block (issue #926); fsync them.
        active.secondary_file.sync_data()?;

        // Write primary index for Haskell ImmutableDB interoperability
        Self::write_primary_index(
            &self.dir,
            active.chunk_num,
            chunk_size,
            &active.secondary_entries,
        )?;

        let (chunk, entries) = (active.chunk_num, active.secondary_entries.len());

        // Persist tip metadata
        if self.tip_slot > 0 {
            Self::write_tip_meta(&self.dir, self.tip_slot, &self.tip_hash, self.tip_block_no)?;
        }

        // Persist block index (mmap flush)
        self.persist_block_index()?;

        // Everything durable — stamp the clean-shutdown marker (#928).
        self.stamp_clean_marker()?;

        debug!(chunk, entries, "ImmutableDB: flushed active chunk");
        Ok(())
    }

    fn stamp_clean_marker(&mut self) -> std::io::Result<()> {
        self.may_have_clean_marker = true;
        fs::write(self.dir.join(CLEAN_MARKER), CLEAN_MARKER_CONTENT)
    }

    /// Make the hash index durable, or remove it when a write of this database has
    /// failed.
    fn persist_block_index(&self) -> std::io::Result<()> {
        let cause = self.stop.cause();
        let failed = cause.as_ref().and_then(StopCause::write_failure);
        if failed.is_none_or(|f| f.database != WriteFailure::IMMUTABLE_DB) {
            return self.block_index.persist();
        }
        match fs::remove_file(self.dir.join("hash_index.dat")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Write the `.primary` index file for a finalized chunk.
    ///
    /// Uses the exact Haskell ImmutableDB format from
    /// `Ouroboros.Consensus.Storage.ImmutableDB.Impl.Index.Primary`:
    ///
    /// ## On-disk format
    /// - **Version byte**: `0x01` (1 byte)
    /// - **Entries**: sequence of `u32 BE` values — each is a **byte offset**
    ///   into the `.secondary` file (always a multiple of 56)
    ///
    /// ## Entry layout
    ///
    /// A chunk of `C` slots always gets `C + 2` offsets, whatever its era and
    /// whether or not it actually holds an EBB:
    ///
    /// - relative slot **0** is the EBB slot,
    /// - relative slots `1..=C` are the regular slots, so a block at absolute
    ///   slot `s` sits at `s - chunk_num * C + 1`,
    /// - one trailing sentinel holding the total `.secondary` size.
    ///
    /// Upstream derives both from `ChunkSize`, not from the chunk's contents:
    ///
    /// ```haskell
    /// -- Chunks/Internal.hs
    /// simpleChunkInfo (EpochSize sz) = UniformChunkSize (ChunkSize True sz)
    ///
    /// maxRelativeIndex ChunkSize{..}
    ///   | chunkCanContainEBB = numRegularBlocks
    ///   | otherwise          = numRegularBlocks - 1
    ///
    /// -- Chunks/Layout.hs
    /// chunkSlotForRegularBlock (UniformChunkSize sz@ChunkSize{..}) (SlotNo slot) =
    ///   ... RelativeSlot ... $ if chunkCanContainEBB then withinChunk + 1
    ///                                                else withinChunk
    ///   where (chunk, withinChunk) = slot `divMod` numRegularBlocks
    /// ```
    ///
    /// `chunkCanContainEBB` is `True` for the whole Cardano chain — the hard-fork
    /// combinator takes its `ChunkInfo` from the FIRST era (`hd cfgs`), which is
    /// always Byron. Confirmed by measurement: 3102 of 3103 primary indexes in a
    /// real cardano-node mainnet DB are byte-identical in size at 86409 =
    /// `1 + 21602 * 4`, Byron through Alonzo (issue #1081).
    ///
    /// Deciding the arity from whether an EBB is *present* — which dugite did
    /// until #1081 — makes every Shelley+ chunk both the wrong length and
    /// shifted one slot down, since index 0 stays reserved regardless.
    ///
    /// ## Slot lookup
    /// To check if slot `r` has a block: `offset[r+1] > offset[r]`
    /// The secondary entry is at byte `offset[r]` in the `.secondary` file.
    pub(crate) fn primary_index(
        chunk_num: u64,
        chunk_size: u64,
        secondary_entries: &[SecondaryEntry],
    ) -> Vec<u8> {
        // Relative slots 0..=chunk_size — index 0 is the EBB slot.
        let num_slots = chunk_size + 1;
        let first_slot_of_chunk = chunk_num.saturating_mul(chunk_size);

        // Which relative slots are filled, in secondary-file order.
        let mut filled: HashSet<u64> = HashSet::with_capacity(secondary_entries.len());
        for entry in secondary_entries {
            let relative_slot = if entry.is_ebb {
                0
            } else {
                entry.slot.saturating_sub(first_slot_of_chunk) + 1
            };
            filled.insert(relative_slot);
        }

        let mut offsets: Vec<u32> = Vec::with_capacity(num_slots as usize + 1);
        // Running byte offset into the secondary index; each entry is
        // SECONDARY_ENTRY_SIZE (56) bytes.
        let mut current_offset: u32 = 0;
        for r in 0..num_slots {
            offsets.push(current_offset);
            if filled.contains(&r) {
                current_offset += SECONDARY_ENTRY_SIZE as u32;
            }
        }
        // Sentinel: total size of the secondary file
        offsets.push(current_offset);

        // Version byte (matches Haskell currentVersionNumber = 1)
        let mut bytes = vec![0x01];
        bytes.extend(offsets.iter().flat_map(|offset| offset.to_be_bytes()));
        bytes
    }

    /// Write [`Self::primary_index`] to the `.primary` file of the chunk.
    pub(crate) fn write_primary_index(
        dir: &Path,
        chunk_num: u64,
        chunk_size: u64,
        secondary_entries: &[SecondaryEntry],
    ) -> Result<(), ImmutableDBError> {
        use std::io::Write;

        let bytes = Self::primary_index(chunk_num, chunk_size, secondary_entries);
        // Write to disk ATOMICALLY: temp file, fsync, rename, fsync dir.
        //
        // `File::create` on the real path truncates in place, so a crash
        // between the truncate and the last `write_all` leaves a SHORT
        // `.primary` on disk — structurally valid to dugite (which never reads
        // one back) and unusable to cardano-node, which indexes into it by
        // relative slot and would read past the end or land on the wrong
        // entry. This is the one file dugite writes purely for another
        // implementation to consume, which is exactly why nothing here noticed.
        //
        // A rename is atomic within a directory, so a reader sees either the
        // whole previous file or the whole new one, never a prefix. The
        // directory fsync is what makes the rename itself durable — without it
        // the rename can be lost on power failure even though the data was
        // synced.
        let primary_path = dir.join(format!("{chunk_num:05}.primary"));
        let tmp_path = dir.join(format!("{chunk_num:05}.primary.tmp"));
        {
            let mut file = std::fs::File::create(&tmp_path)?;
            #[cfg(test)]
            fault::point(fault::Step::PrimaryIndex).inspect_err(|_| {
                let _ = file.write_all(&bytes[..1]);
            })?;
            file.write_all(&bytes)?;
            file.sync_data()?;
        }
        std::fs::rename(&tmp_path, &primary_path)?;
        sync_dir(dir)?;

        debug!(
            chunk = chunk_num,
            bytes = bytes.len(),
            blocks = secondary_entries.len(),
            "ImmutableDB: primary index written"
        );

        Ok(())
    }

    /// Return up to `max_count` historical (slot, hash) points sampled at
    /// **Fibonacci-spaced chunk offsets** from the immutable tip.
    ///
    /// The offsets are `1, 2, 3, 5, 8, 13, 21, 34, …` chunks behind the
    /// most-recent chunk, capped at the total number of chunks.  This gives
    /// exponential-ish coverage back toward genesis with the densest sampling
    /// near the tip — matching the Haskell ChainSync intersection-discovery
    /// heuristic in `ouroboros-network` (`updateBestKnownPoints`).
    ///
    /// Used for ChainSync `MsgFindIntersect`.  When the immutable tip itself
    /// is contaminated (orphan fork block) or the peer's chain diverged many
    /// epochs back, the Fibonacci-spaced anchors give the peer a high
    /// probability of finding a common ancestor without falling back to
    /// `Origin`.  Issue #701.
    pub fn get_historical_points(&self, max_count: usize) -> Vec<(u64, Hash32)> {
        if self.chunks.is_empty() || max_count == 0 {
            return Vec::new();
        }
        let total_chunks = self.chunks.len();
        let offsets = fibonacci_chunk_offsets(total_chunks, max_count);

        let mut points = Vec::with_capacity(offsets.len());
        for offset in offsets {
            // `total_chunks - 1` is the most-recent chunk; subtract offset
            // to walk back.  Clamp to 0 (oldest chunk) if offset exceeds.
            let idx = total_chunks.saturating_sub(1 + offset);
            let Some(chunk_meta) = self.chunks.get(idx) else {
                continue;
            };
            let Ok(index) = self.noting_failure(self.chunk_index(chunk_meta)) else {
                continue;
            };
            // The LAST entry is the chunk's tip block.
            let last = index.len() - 1;
            let point = (index.slot(last), index.hash(last));
            if !points.contains(&point) {
                points.push(point);
            }
        }
        points
    }

    /// Resolve a secondary entry's `blockOrEBB` union into an absolute slot.
    ///
    /// `blockOrEBB` holds the EPOCH NUMBER for a Byron boundary block and the
    /// slot for everything else. Two conditions identify the EBB, and BOTH are
    /// needed:
    ///
    /// * the value equals the chunk number (a Byron epoch and its chunk are the
    ///   same number), and
    /// * it is the chunk's FIRST entry — an EBB occupies relative slot 0, and
    ///   entries are stored in increasing relative-slot order, so nothing can
    ///   precede it.
    ///
    /// Dropping the positional half silently breaks CHUNK 0, where the epoch-0
    /// EBB and the genesis block at slot 0 both store `0`. They belong at
    /// relative slots 0 and 1; treating both as the EBB merges them into one.
    /// Verified against a real cardano-node mainnet database — with the
    /// positional test, regenerating the primary index of chunks 0, 1, 7, 100,
    /// 207, 208, 1000, 2351, 3000 and 3050 is byte-identical; without it,
    /// chunk 0 alone differs.
    ///
    /// Returns the raw value when the chunk size is unknown (a read-only open),
    /// which is what every reader did unconditionally before #1081 — including
    /// for the cardano-node-written Byron chunks a Mithril bootstrap installs.
    pub(crate) fn entry_slot(
        chunk_size: Option<u64>,
        chunk_num: u64,
        block_or_ebb: u64,
        is_first_entry: bool,
    ) -> u64 {
        match chunk_size {
            Some(cs) if is_first_entry && block_or_ebb == chunk_num => chunk_num.saturating_mul(cs),
            _ => block_or_ebb,
        }
    }

    /// Whether this ImmutableDB is open for writing.
    ///
    /// Keyed on the chunk size rather than on an active chunk: a chunk is only
    /// opened once a block establishes which one it should be, so a writable DB
    /// has no active chunk until its first `append_block`.
    pub fn is_writable(&self) -> bool {
        self.chunk_size.is_some()
    }

    /// Read a byte range from a chunk file with plain std I/O.
    ///
    /// Repair-path only (open-time tip.meta recovery) — runs before the
    /// configured reader backend is available.
    fn read_range_std(dir: &Path, chunk_num: u64, start: u64, end: u64) -> Option<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        if end <= start {
            return None;
        }
        let mut f = fs::File::open(dir.join(format!("{chunk_num:05}.chunk"))).ok()?;
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; (end - start) as usize];
        f.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    /// Offset and length of a block in its chunk file.
    fn byte_range(&self, loc: &BlockLocation) -> Result<(u64, usize), ImmutableDBError> {
        match loc.block_end.checked_sub(loc.block_offset) {
            Some(len) if len > 0 => Ok((loc.block_offset, len as usize)),
            _ => Err(self.unreadable(
                loc.chunk_num,
                format!(
                    "a block starts at offset {} and ends at {}",
                    loc.block_offset, loc.block_end
                ),
                None,
            )),
        }
    }

    /// The error for something in chunk `chunk` that cannot be read.
    fn unreadable(&self, chunk: u64, reason: String, os_error: Option<i32>) -> ImmutableDBError {
        ImmutableDBError::UnreadableChunk(self.storage_failure_in(chunk, reason, os_error))
    }

    fn storage_failure_in(
        &self,
        chunk: u64,
        reason: String,
        os_error: Option<i32>,
    ) -> StorageFailure {
        let meta = self.chunks.iter().rev().find(|c| c.chunk_num == chunk);
        StorageFailure {
            chunk,
            first_slot: meta.map_or(0, |c| c.first_slot),
            last_slot: meta.map_or(0, |c| c.last_slot),
            reason,
            os_error,
        }
    }

    /// The `bytes` read for the block `hash`, checked against its CRC32 if one
    /// is stored. Legacy entries (no stored CRC) are not verified.
    fn verified(
        &self,
        hash: &Hash32,
        chunk: u64,
        (offset, len): (u64, usize),
        bytes: std::io::Result<Vec<u8>>,
    ) -> Result<Vec<u8>, ImmutableDBError> {
        let cbor = bytes.map_err(|e| {
            self.unreadable(
                chunk,
                format!("{len} bytes at offset {offset} of the .chunk file: {e}"),
                e.raw_os_error(),
            )
        })?;
        if let Some(&expected) = self.checksums.get(hash) {
            let actual = crc32fast::hash(&cbor);
            if actual != expected {
                return Err(self.unreadable(
                    chunk,
                    format!("CRC32 mismatch at offset {offset}: expected {expected}, got {actual}"),
                    None,
                ));
            }
        }
        Ok(cbor)
    }

    /// Read the block `hash` from a chunk file at the given location.
    ///
    /// Uses the configured I/O backend (memmap2 or io_uring).
    fn read_block_at(
        &self,
        hash: &Hash32,
        loc: &BlockLocation,
    ) -> Result<Vec<u8>, ImmutableDBError> {
        let range = self.byte_range(loc)?;
        let chunk_path = self.dir.join(format!("{:05}.chunk", loc.chunk_num));
        let bytes = chunk_reader::default_reader().read_range(&chunk_path, range.0, range.1);
        self.verified(hash, loc.chunk_num, range, bytes)
    }
}

/// The error of a read, narrowed to the slot of the block that was read.
fn at_slot(error: ImmutableDBError, slot: u64) -> ImmutableDBError {
    match error {
        ImmutableDBError::UnreadableChunk(failure) => {
            ImmutableDBError::UnreadableChunk(StorageFailure {
                first_slot: slot,
                last_slot: slot,
                ..failure
            })
        }
        other => other,
    }
}

/// Generate Fibonacci-spaced offsets `[1, 2, 3, 5, 8, 13, 21, …]` bounded
/// by `total_chunks` (offsets must be strictly less than this) and capped at
/// `max_count` entries.
///
/// Used by [`ImmutableDB::get_historical_points`] to produce
/// exponential-density anchors for ChainSync intersection.  Issue #701.
fn fibonacci_chunk_offsets(total_chunks: usize, max_count: usize) -> Vec<usize> {
    if total_chunks == 0 || max_count == 0 {
        return Vec::new();
    }
    let mut offsets: Vec<usize> = Vec::with_capacity(max_count);
    let mut a: usize = 1;
    let mut b: usize = 2;
    while offsets.len() < max_count && a < total_chunks {
        offsets.push(a);
        let next = a.saturating_add(b);
        a = b;
        b = next;
        if b == a {
            // Saturation guard (unreachable in practice — usize overflow).
            break;
        }
    }
    offsets
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A failed index write (a full disk) after the block's bytes were written:
    /// nothing of the block may stay behind, or the block before it, or the next
    /// one, would fail its CRC32 for good. Retried with the same block, with a
    /// shorter one, and not at all before the chunk is finished or the node stops.
    #[test]
    fn a_failed_index_write_leaves_nothing_behind() {
        let hash = |n: u8| Hash32::from_bytes([n; 32]);
        for case in ["same", "shorter", "next chunk", "stop"] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
            let mut stored = Vec::new();
            let mut add = |db: &mut ImmutableDB, n: u8, slot: u64, len: usize| {
                let cbor = envelope_payload(n, len);
                let added = db.append_block(slot, n as u64, &hash(n), &cbor, false);
                if added.is_ok() {
                    stored.push((slot, hash(n), cbor));
                }
                added
            };
            add(&mut db, 1, 10, 300).unwrap();
            add(&mut db, 2, 20, 300).unwrap();
            db.fail_secondary_write_for_test = true;
            add(&mut db, 3, 30, 9_000).unwrap_err();
            assert_eq!((db.tip_slot(), db.total_blocks()), (20, 2), "{case}");
            assert!(!db.has_block(&hash(3)), "{case}: the block is not stored");
            let len = |ext: &str| {
                let path = dir.path().join(format!("00000.{ext}"));
                std::fs::metadata(path).unwrap().len()
            };
            assert_eq!((len("chunk"), len("secondary")), (600, 112), "{case}");
            match case {
                "same" => add(&mut db, 3, 30, 9_000).unwrap(),
                "shorter" => add(&mut db, 4, 40, 50).unwrap(),
                "next chunk" => add(&mut db, 5, 150, 50).unwrap(),
                _ => {}
            }
            if case != "stop" {
                add(&mut db, 6, 160, 70).unwrap();
                add(&mut db, 7, 250, 70).unwrap();
            }
            for reopened in [false, true] {
                if reopened {
                    db.flush().unwrap();
                    drop(db);
                    db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
                }
                let mut next = db.get_block_at_or_after_slot(0).unwrap();
                for want in &stored {
                    assert_eq!(next.as_ref(), Some(want), "{case}, reopened: {reopened}");
                    next = db.get_next_block_after_point(want.0, &want.1).unwrap();
                }
                assert_eq!(next, None, "{case}, reopened: {reopened}");
            }
        }
    }

    /// Haskell's `AppendBlockNotNewerThanTipError`: a block must come after the
    /// tip. At the tip's slot only the main block after an EBB does.
    #[test]
    fn a_block_that_is_not_newer_than_the_tip_is_refused() {
        let hash = |n: u8| Hash32::from_bytes([n; 32]);
        let ebb = |n: u8| {
            let mut cbor = envelope_payload(n, 64);
            cbor[..2].copy_from_slice(&[0x82, 0x00]);
            cbor
        };
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
        let refused = |db: &mut ImmutableDB, slot: u64, is_ebb: bool, what: &str| {
            let before = (db.tip_slot(), db.tip_hash(), db.total_blocks());
            let err = db
                .append_block(slot, 9, &hash(99), &envelope_payload(99, 64), is_ebb)
                .unwrap_err();
            assert!(
                matches!(&err, ImmutableDBError::NotNewerThanTip { slot: s, tip_slot, .. }
                    if (*s, *tip_slot) == (slot, before.0)),
                "{what}: {err}"
            );
            assert_eq!(
                (db.tip_slot(), db.tip_hash(), db.total_blocks()),
                before,
                "{what}: nothing changed"
            );
            assert!(!db.has_block(&hash(99)), "{what}: not stored");
        };
        db.append_block(50, 1, &hash(1), &envelope_payload(1, 64), false)
            .unwrap();
        refused(&mut db, 50, false, "a second block at the slot");
        refused(&mut db, 49, false, "an earlier slot in the chunk");
        db.append_block(100, 1, &hash(2), &ebb(2), true).unwrap();
        refused(&mut db, 100, true, "a second EBB");
        refused(&mut db, 60, false, "an earlier chunk");
        // The next session continues the chunk that ends with the EBB.
        db.flush().unwrap();
        drop(db);
        let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
        refused(&mut db, 60, false, "an earlier chunk, reopened");
        refused(&mut db, 100, true, "a second EBB, reopened");
        db.append_block(100, 2, &hash(3), &envelope_payload(3, 64), false)
            .expect("the main block of the EBB's slot");
        refused(&mut db, 100, false, "a third block at the slot");
        refused(&mut db, 100, true, "an EBB after its main block");
        db.append_block(101, 3, &hash(4), &envelope_payload(4, 64), false)
            .unwrap();
    }

    /// A failure anywhere in `finalize_active_chunk` leaves the durability
    /// handle pointing at the chunk, so the next WAL rewrite re-syncs it (here:
    /// fails) and REFUSES instead of dropping blocks that are not durable.
    #[test]
    fn failed_finalize_keeps_the_durability_handle_so_the_wal_refuses() {
        use crate::volatile_db::{Durability, VolatileDB};

        let dir = tempfile::tempdir().unwrap();
        let wal_dir = tempfile::tempdir().unwrap();
        let mut imm = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
        let handle = imm.durability_handle();

        // A block in chunk 0, then a block in chunk 1: rolling finalizes
        // chunk 0, which fails after its durability steps.
        imm.append_block(10, 1, &Hash32::from_bytes([1; 32]), &[0x82, 1, 1, 1], false)
            .unwrap();
        imm.fail_finalize_for_test = true;
        assert!(imm
            .append_block(
                150,
                2,
                &Hash32::from_bytes([2; 32]),
                &[0x82, 1, 2, 2],
                false
            )
            .is_err());

        // The volatile store flushed block 1 to the (unsynced) ImmutableDB.
        let mk = |i: u8| {
            (
                Hash32::from_bytes([i; 32]),
                i as u64,
                i as u64,
                Hash32::from_bytes([i - 1; 32]),
            )
        };
        let mut vol = VolatileDB::open(wal_dir.path(), Durability::Store(handle.clone())).unwrap();
        for i in 1..=3u8 {
            let (h, slot, bn, prev) = mk(i);
            vol.add_block(h, slot, bn, prev, vec![i; 8]);
        }
        vol.remove_flushed_blocks(&[mk(1).0]);
        let wal_path = wal_dir.path().join("volatile-wal.bin");
        let before = std::fs::read(&wal_path).unwrap();

        // The sync of the still-published chunk fails: the rewrite refuses.
        handle
            .fail_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        vol.compact_wal();
        assert_eq!(
            std::fs::read(&wal_path).unwrap(),
            before,
            "the WAL must not be rewritten while the chunk cannot be made durable"
        );

        // The node stops for it, so this store writes nothing more. The next start
        // still has the block that left memory.
        let noted = vol.stop_cause().expect("noted");
        assert_eq!(noted.write_failure().unwrap().operation, "rewritten");
        handle
            .fail_sync
            .store(false, std::sync::atomic::Ordering::SeqCst);
        vol.compact_wal();
        assert_eq!(std::fs::read(&wal_path).unwrap(), before);
        drop(vol);
        let mut vol = VolatileDB::open(wal_dir.path(), Durability::Store(handle.clone())).unwrap();
        assert!(vol.get_block(&mk(1).0).is_some());

        // Now that the sync works the handle still reaches the chunk, and the
        // rewrite goes through.
        vol.remove_flushed_blocks(&[mk(1).0]);
        vol.compact_wal();
        assert!(std::fs::read(&wal_path).unwrap().len() < before.len());
    }

    /// Only "directory fsync unsupported" errnos are tolerated; a real I/O
    /// error is not.
    #[test]
    fn dir_fsync_classifier_tolerates_only_unsupported_errnos() {
        for code in [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP] {
            assert!(dir_fsync_unsupported(&std::io::Error::from_raw_os_error(
                code
            )));
        }
        for code in [libc::EIO, libc::ENOSPC, libc::EACCES, libc::ENOENT] {
            assert!(!dir_fsync_unsupported(&std::io::Error::from_raw_os_error(
                code
            )));
        }
        assert!(!dir_fsync_unsupported(&std::io::Error::other("no errno")));
    }

    /// A failed roll keeps the chunk active (its sync failed, so its data may
    /// not be durable): two failed rolls, then an append into the same chunk,
    /// then a successful roll. Without the restore, the append after the
    /// failed roll tries to recreate chunk 0 and fails.
    #[test]
    fn failed_roll_restores_the_active_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let mut imm = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
        let handle = imm.durability_handle();
        let block = |n: u8| Hash32::from_bytes([n; 32]);
        imm.append_block(10, 1, &block(1), &[0x82, 1, 1, 1], false)
            .unwrap();

        handle
            .fail_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for n in [2u8, 3] {
            assert!(imm
                .append_block(150, n as u64, &block(n), &[0x82, 1, n, n], false)
                .is_err());
        }
        // Still in chunk 0.
        imm.append_block(20, 2, &block(4), &[0x82, 1, 4, 4], false)
            .unwrap();

        handle
            .fail_sync
            .store(false, std::sync::atomic::Ordering::SeqCst);
        imm.append_block(150, 3, &block(5), &[0x82, 1, 5, 5], false)
            .unwrap();
        for n in [1u8, 4, 5] {
            assert!(imm.get_block(&block(n)).is_some(), "block {n} readable");
        }
    }

    /// Build a minimal chunk file + secondary index for testing.
    fn create_test_chunk(
        dir: &Path,
        chunk_num: u64,
        blocks: &[(&[u8], [u8; 32], u64)], // (cbor, hash, slot)
    ) {
        let chunk_path = dir.join(format!("{chunk_num:05}.chunk"));
        let secondary_path = dir.join(format!("{chunk_num:05}.secondary"));

        let mut chunk_file = fs::File::create(&chunk_path).unwrap();
        let mut secondary_file = fs::File::create(&secondary_path).unwrap();

        let mut offset = 0u64;
        for (cbor, hash, slot) in blocks {
            // Write block CBOR to chunk file
            chunk_file.write_all(cbor).unwrap();

            // Write 56-byte secondary index entry
            let mut entry = [0u8; 56];
            entry[0..8].copy_from_slice(&offset.to_be_bytes()); // block_offset
                                                                // header_offset (2), header_size (2), checksum (4) — zeros for test
            entry[16..48].copy_from_slice(hash); // header_hash
            entry[48..56].copy_from_slice(&slot.to_be_bytes()); // block_or_ebb
            secondary_file.write_all(&entry).unwrap();

            offset += cbor.len() as u64;
        }
    }

    #[test]
    fn test_open_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 0);
        assert_eq!(db.tip_slot(), 0);
    }

    // ── #926 / #928 crash-durability and open-time reconciliation ──────────

    /// A block payload that looks like an on-disk Cardano block for
    /// reconciliation purposes: every stored block is the multi-era
    /// envelope `array(2) [era_tag, inner]`, so it starts with 0x82. The
    /// reconcile CRC-scan uses that prefix to delimit un-indexed tails.
    /// `fill` gives each block distinct content; `len` controls whether the
    /// write path's BufWriter writes through (len > 8 KiB) or buffers.
    fn envelope_payload(fill: u8, len: usize) -> Vec<u8> {
        let mut v = vec![fill; len];
        v[0] = 0x82;
        v
    }

    /// #926 (durability): secondary-index entries are written incrementally
    /// on append, so a hard process kill without flush() loses at most the
    /// buffered tail — NOT ten hours of index like the 2026-07-28 incident.
    /// Large blocks force the chunk BufWriter to write through, so both data
    /// and index are on disk; the reopened DB must serve all blocks.
    #[test]
    fn secondary_index_survives_kill_without_flush() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        let payloads: Vec<Vec<u8>> = (1..=3u8).map(|i| envelope_payload(i, 16 * 1024)).collect();
        for (i, p) in payloads.iter().enumerate() {
            let hash = Hash32::from_bytes([(i + 1) as u8; 32]);
            db.append_block(100 + i as u64, 1 + i as u64, &hash, p, false)
                .unwrap();
        }
        // Simulated hard kill: no flush(), no Drop (Drop would flush the
        // BufWriter). File descriptors leak until process exit — fine.
        std::mem::forget(db);

        let db2 = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(
            db2.total_blocks(),
            3,
            "incrementally-written index must survive a kill"
        );
        for (i, p) in payloads.iter().enumerate() {
            let hash = Hash32::from_bytes([(i + 1) as u8; 32]);
            assert_eq!(
                db2.get_block(&hash).as_deref(),
                Some(p.as_slice()),
                "block {i} must be readable after crash-reopen"
            );
        }
    }

    /// #926: chunk data beyond the last valid secondary entry (index lost
    /// its tail in a crash) is truncated at open — never silently served,
    /// never left to be overwritten in place. The truncated blocks are
    /// re-fetched from peers by the normal sync path.
    #[test]
    fn unindexed_chunk_tail_is_truncated_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        let payloads: Vec<Vec<u8>> = (1..=3u8).map(|i| envelope_payload(i, 16 * 1024)).collect();
        for (i, p) in payloads.iter().enumerate() {
            let hash = Hash32::from_bytes([(i + 1) as u8; 32]);
            db.append_block(100 + i as u64, 1 + i as u64, &hash, p, false)
                .unwrap();
        }
        db.flush().unwrap();
        drop(db);

        // Damage: index covers only the first 2 blocks (the incident's
        // "index behind data" shape).
        let secondary_path = dir.path().join("00000.secondary");
        let sec = fs::read(&secondary_path).unwrap();
        fs::write(&secondary_path, &sec[..2 * SECONDARY_ENTRY_SIZE]).unwrap();

        let db2 = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db2.total_blocks(), 2, "only indexed blocks survive");
        assert_eq!(db2.tip_slot(), 101);
        assert!(db2.get_block(&Hash32::from_bytes([3u8; 32])).is_none());
        // The chunk file itself must have been truncated to the indexed
        // prefix so a later writer can never collide with orphan bytes.
        let chunk_len = dir.path().join("00000.chunk").metadata().unwrap().len();
        assert_eq!(
            chunk_len,
            (payloads[0].len() + payloads[1].len()) as u64,
            "un-indexed tail must be physically truncated"
        );
    }

    /// #926: a non-empty chunk with NO secondary index at the chain tail is
    /// quarantined (renamed, never silently skipped) and its data preserved;
    /// the DB opens consistently at the previous chunk's tip.
    #[test]
    fn index_less_last_chunk_is_quarantined_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        db.append_block(
            100,
            1,
            &Hash32::from_bytes([1u8; 32]),
            &envelope_payload(1, 16 * 1024),
            false,
        )
        .unwrap();
        db.append_block(
            432_100,
            2,
            &Hash32::from_bytes([2u8; 32]),
            &envelope_payload(2, 16 * 1024),
            false,
        )
        .unwrap();
        db.flush().unwrap();
        drop(db);

        // External damage: chunk 1 loses its whole secondary index.
        fs::remove_file(dir.path().join("00001.secondary")).unwrap();
        let _ = fs::remove_file(dir.path().join("00001.primary"));

        let db2 = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db2.total_blocks(), 1, "chunk 0 must survive");
        assert_eq!(db2.tip_slot(), 100, "tip falls back to chunk 0's tip");
        // Data preserved for forensics, out of the writer's namespace.
        assert!(
            dir.path().join("00001.chunk.orphaned").exists(),
            "quarantined chunk data must be preserved"
        );
        assert!(
            !dir.path().join("00001.chunk").exists(),
            "an index-less chunk file must not remain where a writer could \
             collide with it"
        );
    }

    /// #926: an index-less chunk in the MIDDLE of the chain (not the tail)
    /// is a hard open error — silently skipping it produced a served chain
    /// with a hole below the claimed tip in the 2026-07-28 incident.
    #[test]
    fn index_less_middle_chunk_is_hard_error() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(dir.path(), 0, &[(b"aaaa", [1u8; 32], 10)]);
        create_test_chunk(dir.path(), 1, &[(b"bbbb", [2u8; 32], 20)]);
        create_test_chunk(dir.path(), 2, &[(b"cccc", [3u8; 32], 30)]);
        fs::remove_file(dir.path().join("00001.secondary")).unwrap();

        let res = ImmutableDB::open(dir.path());
        assert!(
            res.is_err(),
            "an index-less middle chunk must refuse to open, not skip"
        );
    }

    /// #928: a stale tip.meta (pointing past the indexed chain, as in the
    /// incident: 38k slots ahead) is clamped to the last indexed entry at
    /// open and rewritten.
    #[test]
    fn stale_tip_meta_is_clamped_to_indexed_chain() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        for i in 1..=2u8 {
            db.append_block(
                100 + i as u64,
                i as u64,
                &Hash32::from_bytes([i; 32]),
                &envelope_payload(i, 16 * 1024),
                false,
            )
            .unwrap();
        }
        db.flush().unwrap();
        drop(db);

        // Damage: tip.meta claims a tip 38k slots past the indexed chain.
        ImmutableDB::write_tip_meta(
            dir.path(),
            140_000,
            &Hash32::from_bytes([9u8; 32]),
            4_985_211,
        )
        .unwrap();

        let db2 = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db2.tip_slot(), 102, "tip slot comes from the indexed chain");
        assert_eq!(
            db2.tip_hash(),
            Hash32::from_bytes([2u8; 32]),
            "tip hash comes from the indexed chain"
        );
        assert_ne!(
            db2.tip_block_no(),
            4_985_211,
            "a tip.meta block_no unbacked by the index must not be trusted"
        );
        // And the on-disk tip.meta must have been repaired.
        let (s, h, _) = ImmutableDB::read_tip_meta(dir.path()).unwrap();
        assert_eq!((s, h), (102, Hash32::from_bytes([2u8; 32])));
    }

    /// The tip's number is the one in the tip block, also when `tip.meta` names
    /// the right block with a wrong number. Without either it is the block count.
    #[test]
    fn the_tip_block_decides_its_own_number() {
        let real = crate::praos_fixtures::numbered(3);
        let undecodable = (Hash32::from_bytes([7; 32]), vec![0x55; 64]);
        for (hash, cbor, meta, number, known) in [
            (real.hash, &real.cbor, Some(9), 3, true),
            (real.hash, &real.cbor, None, 3, true),
            (undecodable.0, &undecodable.1, Some(9), 9, false),
            (undecodable.0, &undecodable.1, None, 1, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
            assert!(!db.tip_block_no_is_known(), "an empty database has no tip");
            db.append_block(real.slot, 3, &hash, cbor, false).unwrap();
            assert!(db.tip_block_no_is_known());
            db.flush().unwrap();
            drop(db);
            match meta {
                Some(n) => {
                    ImmutableDB::write_tip_meta(dir.path(), real.slot, &hash, n).unwrap();
                }
                None => fs::remove_file(dir.path().join("tip.meta")).unwrap(),
            }
            let db = ImmutableDB::open(dir.path()).unwrap();
            assert_eq!(
                (db.tip_block_no(), db.tip_block_no_is_known()),
                (number, known)
            );
        }
    }

    /// #928: `has_verified_block` reads the block and checks its CRC —
    /// an index entry whose backing bytes are corrupt must NOT count as
    /// present (the flush path uses this so a phantom index entry can no
    /// longer suppress the re-flush of a live volatile block).
    #[test]
    fn has_verified_block_rejects_corrupt_backing_data() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        let hash = Hash32::from_bytes([1u8; 32]);
        db.append_block(100, 1, &hash, &envelope_payload(1, 16 * 1024), false)
            .unwrap();
        db.flush().unwrap();
        drop(db);

        let db2 = ImmutableDB::open(dir.path()).unwrap();
        assert!(db2.has_block(&hash));
        assert!(
            db2.has_verified_block(&hash).unwrap(),
            "intact block verifies"
        );
        assert!(!db2.has_verified_block(&Hash32::ZERO).unwrap());

        // Bit rot AFTER open: flip one payload byte on disk.
        let chunk_path = dir.path().join("00000.chunk");
        let mut data = fs::read(&chunk_path).unwrap();
        data[1024] ^= 0xff;
        fs::write(&chunk_path, &data).unwrap();

        assert!(db2.has_block(&hash), "the index still claims the block");
        assert!(
            matches!(
                db2.has_verified_block(&hash),
                Err(ImmutableDBError::UnreadableChunk(_))
            ),
            "corrupt backing data must not count as present"
        );
        assert!(db2.storage_failure().borrow().is_some(), "and is noted");
    }

    /// #926: tail-grade reconciliation cascades below removed empty tail
    /// artifacts — a crash-damaged data tail sitting under a fresh empty
    /// chunk (created by an open that was itself killed) must still get the
    /// full CRC + truncation treatment, not body-grade checks.
    #[test]
    fn tail_reconcile_cascades_below_empty_tail_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        let payloads: Vec<Vec<u8>> = (1..=3u8).map(|i| envelope_payload(i, 16 * 1024)).collect();
        for (i, p) in payloads.iter().enumerate() {
            let hash = Hash32::from_bytes([(i + 1) as u8; 32]);
            db.append_block(100 + i as u64, 1 + i as u64, &hash, p, false)
                .unwrap();
        }
        db.flush().unwrap();
        drop(db);

        // Chunk 0's index loses its last entry (crash shape), and an empty
        // chunk-1 artifact sits above it (a later open was killed before
        // appending anything).
        let secondary_path = dir.path().join("00000.secondary");
        let sec = fs::read(&secondary_path).unwrap();
        fs::write(&secondary_path, &sec[..2 * SECONDARY_ENTRY_SIZE]).unwrap();
        fs::write(dir.path().join("00001.chunk"), b"").unwrap();
        fs::write(dir.path().join("00001.secondary"), b"").unwrap();

        let db2 = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db2.total_blocks(), 2, "damaged true tail must be repaired");
        assert!(!dir.path().join("00001.chunk").exists());
        let chunk_len = dir.path().join("00000.chunk").metadata().unwrap().len();
        assert_eq!(
            chunk_len,
            (payloads[0].len() + payloads[1].len()) as u64,
            "un-indexed tail must be truncated despite the artifact above it"
        );
    }

    /// Stub prev-hash decoder for boundary-check tests: reads the prev hash
    /// from bytes[1..33] of the junk payload (production uses
    /// `decode_block_minimal`, injected at the same seam).
    fn stub_decode_prev(cbor: &[u8]) -> Option<[u8; 32]> {
        if cbor.len() < 33 || cbor[0] != 0x82 {
            return None;
        }
        let mut h = [0u8; 32];
        h.copy_from_slice(&cbor[1..33]);
        Some(h)
    }

    /// Envelope payload carrying an explicit prev-hash for the stub decoder.
    fn linked_payload(prev: [u8; 32], fill: u8, len: usize) -> Vec<u8> {
        let mut v = vec![fill; len.max(64)];
        v[0] = 0x82;
        v[1..33].copy_from_slice(&prev);
        v
    }

    /// #1083: a break must still be caught when an EMPTY chunk sits between
    /// the two chunks that actually hold the blocks.
    ///
    /// #1081 made empty gap chunks durable so numbering stays slot-derived.
    /// The check used to window over adjacent chunk NUMBERS, so the pairs it
    /// examined were `(0, gap)` and `(gap, 2)` — both skipped, because a gap
    /// chunk has no entries to compare. The break between chunk 0 and chunk 2
    /// was therefore invisible: every empty chunk punched a hole in exactly the
    /// check that exists to find holes.
    ///
    /// Chunk 3 is present so the offending chunk is NOT the tail, which routes
    /// the violation to the hard error rather than the lenient quarantine.
    #[test]
    fn chunk_boundary_check_links_across_an_empty_gap_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let h1 = [1u8; 32];
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        // chunk 0
        db.append_block(
            100,
            1,
            &Hash32::from_bytes(h1),
            &linked_payload([0u8; 32], 1, 64),
            false,
        )
        .unwrap();
        // chunk 1 is skipped entirely -> durable empty gap chunk
        // chunk 2: first block does NOT chain onto chunk 0's tip (h1)
        let wrong = [0xAAu8; 32];
        let h2 = [2u8; 32];
        db.append_block(
            864_100,
            2,
            &Hash32::from_bytes(h2),
            &linked_payload(wrong, 2, 64),
            false,
        )
        .unwrap();
        // chunk 3, so chunk 2 is not the tail
        db.append_block(
            1_296_100,
            3,
            &Hash32::from_bytes([3u8; 32]),
            &linked_payload(h2, 3, 64),
            false,
        )
        .unwrap();
        db.flush().unwrap();
        drop(db);

        // The gap chunk must actually exist, or this test proves nothing.
        assert!(
            dir.path().join("00001.secondary").exists(),
            "expected a durable empty gap chunk 00001 — without it this test \
             does not exercise the gap path at all"
        );

        let res = ImmutableDB::check_chunk_boundaries(dir.path(), stub_decode_prev);
        match res {
            Err(ImmutableDBError::InconsistentChunk { chunk, .. }) => assert_eq!(chunk, 2),
            other => panic!("a break across an empty gap chunk must be detected, got {other:?}"),
        }
    }

    /// #1082: the `.primary` write leaves no temporary file behind.
    ///
    /// It is written via a temp file + rename so a crash cannot expose a
    /// truncated index to cardano-node — the one file dugite writes purely for
    /// another implementation to read, and the one it never reads back. This
    /// asserts the cleanup half; true crash-atomicity needs fault injection and
    /// is not claimed here.
    #[test]
    fn primary_index_write_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        db.append_block(
            100,
            1,
            &Hash32::from_bytes([1u8; 32]),
            &linked_payload([0u8; 32], 1, 64),
            false,
        )
        .unwrap();
        db.flush().unwrap();
        drop(db);

        let strays: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(strays.is_empty(), "temp files left behind: {strays:?}");
        assert!(dir.path().join("00000.primary").exists());
    }

    /// #926: adjacent chunks whose blocks chain correctly pass the boundary
    /// check untouched.
    #[test]
    fn chunk_boundary_check_passes_linked_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let h1 = [1u8; 32];
        let h2 = [2u8; 32];
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        db.append_block(
            100,
            1,
            &Hash32::from_bytes(h1),
            &linked_payload([0u8; 32], 1, 64),
            false,
        )
        .unwrap();
        db.append_block(
            101,
            2,
            &Hash32::from_bytes(h2),
            &linked_payload(h1, 2, 64),
            false,
        )
        .unwrap();
        db.append_block(
            432_100,
            3,
            &Hash32::from_bytes([3u8; 32]),
            &linked_payload(h2, 3, 64),
            false,
        )
        .unwrap();
        db.flush().unwrap();
        drop(db);

        ImmutableDB::check_chunk_boundaries(dir.path(), stub_decode_prev).unwrap();
        assert!(dir.path().join("00001.chunk").exists());
        assert!(!dir.path().join("00001.chunk.orphaned").exists());
    }

    /// #926 (the incident shape): a tail chunk that does NOT chain onto the
    /// previous chunk is an orphan island above a hole — it must be
    /// quarantined so the tip falls back to the last connected block.
    #[test]
    fn chunk_boundary_break_at_tail_quarantines_orphan_island() {
        let dir = tempfile::tempdir().unwrap();
        let h1 = [1u8; 32];
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        db.append_block(
            100,
            1,
            &Hash32::from_bytes(h1),
            &linked_payload([0u8; 32], 1, 64),
            false,
        )
        .unwrap();
        // Tail chunk's first block claims a prev that is NOT chunk 0's tip
        // (simulating the incident's 38k-slot indexed hole).
        db.append_block(
            432_100,
            9,
            &Hash32::from_bytes([9u8; 32]),
            &linked_payload([0x77u8; 32], 9, 64),
            false,
        )
        .unwrap();
        db.flush().unwrap();
        drop(db);

        ImmutableDB::check_chunk_boundaries(dir.path(), stub_decode_prev).unwrap();
        assert!(
            dir.path().join("00001.chunk.orphaned").exists(),
            "orphan island must be quarantined"
        );
        assert!(!dir.path().join("00001.secondary").exists());

        // End-to-end: a subsequent open lands on the last connected block.
        let db2 = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db2.total_blocks(), 1);
        assert_eq!(db2.tip_slot(), 100);
        assert_eq!(db2.tip_hash(), Hash32::from_bytes(h1));
    }

    /// #926: a chain break BELOW the tail refuses to open (no unbounded
    /// auto-truncation).
    #[test]
    fn chunk_boundary_break_below_tail_is_hard_error() {
        let dir = tempfile::tempdir().unwrap();
        let h1 = [1u8; 32];
        let h9 = [9u8; 32];
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        db.append_block(
            100,
            1,
            &Hash32::from_bytes(h1),
            &linked_payload([0u8; 32], 1, 64),
            false,
        )
        .unwrap();
        // Chunk 1 breaks the chain (prev = garbage)…
        db.append_block(
            432_100,
            9,
            &Hash32::from_bytes(h9),
            &linked_payload([0x77u8; 32], 9, 64),
            false,
        )
        .unwrap();
        // …and chunk 2 chains onto chunk 1, so the break is NOT at the tail.
        db.append_block(
            864_100,
            10,
            &Hash32::from_bytes([10u8; 32]),
            &linked_payload(h9, 10, 64),
            false,
        )
        .unwrap();
        db.flush().unwrap();
        drop(db);

        let res = ImmutableDB::check_chunk_boundaries(dir.path(), stub_decode_prev);
        assert!(
            res.is_err(),
            "a chain break below the tail must refuse, not auto-truncate"
        );
    }

    /// #928: clean-shutdown marker lifecycle: created by flush(), kept when the DB
    /// is opened again, removed by the first append.
    #[test]
    fn clean_marker_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        assert!(
            !dir.path().join("clean").exists(),
            "no marker while in write mode"
        );
        db.append_block(
            100,
            1,
            &Hash32::from_bytes([1u8; 32]),
            &envelope_payload(1, 64),
            false,
        )
        .unwrap();
        db.flush().unwrap();
        assert!(
            dir.path().join("clean").exists(),
            "flush (graceful shutdown) writes the marker"
        );
        drop(db);

        let mut db2 = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        assert!(
            dir.path().join("clean").exists(),
            "opening for writing changes nothing yet"
        );
        db2.append_block(
            200,
            2,
            &Hash32::from_bytes([2u8; 32]),
            &envelope_payload(2, 64),
            false,
        )
        .unwrap();
        assert!(
            !dir.path().join("clean").exists(),
            "the first append removes the marker"
        );
        drop(db2);
    }

    /// A Byron EBB and the first main block of the epoch share an absolute
    /// slot (mainnet: 171 of 176 Byron boundaries).  A slot-only cursor
    /// (`get_next_block_after_slot`) cannot step from the EBB to the
    /// same-slot main block — the point-aware lookup must.
    #[test]
    fn test_get_next_block_after_point_steps_through_same_slot_pair() {
        let dir = tempfile::tempdir().unwrap();
        let pred = [1u8; 32];
        let ebb = [2u8; 32];
        let main = [3u8; 32];
        let next = [4u8; 32];
        create_test_chunk(
            dir.path(),
            0,
            &[
                (b"pred", pred, 99),
                (b"ebb_", ebb, 100),
                (b"main", main, 100),
                (b"next", next, 101),
            ],
        );
        let db = ImmutableDB::open(dir.path()).unwrap();

        // pred -> EBB (first block at slot 100, chain order)
        let (s, h, cbor) = db
            .get_next_block_after_point(99, &Hash32::from_bytes(pred))
            .unwrap()
            .expect("EBB after pred");
        assert_eq!((s, h), (100, Hash32::from_bytes(ebb)));
        assert_eq!(cbor, b"ebb_");

        // EBB -> same-slot main block (the case slot-only cursors skip)
        let (s, h, cbor) = db
            .get_next_block_after_point(100, &Hash32::from_bytes(ebb))
            .unwrap()
            .expect("main block after EBB at the same slot");
        assert_eq!((s, h), (100, Hash32::from_bytes(main)));
        assert_eq!(cbor, b"main");

        // main -> next slot
        let (s, h, _) = db
            .get_next_block_after_point(100, &Hash32::from_bytes(main))
            .unwrap()
            .expect("block after slot-100 main");
        assert_eq!((s, h), (101, Hash32::from_bytes(next)));

        // tip -> none
        assert!(db
            .get_next_block_after_point(101, &Hash32::from_bytes(next))
            .unwrap()
            .is_none());
    }

    /// When the cursor hash is not stored at the given slot (e.g. a fork or
    /// volatile-only block), fall back to the strict `slot >` lookup.
    #[test]
    fn test_get_next_block_after_point_falls_back_for_unknown_hash() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[
                (b"ebb_", [2u8; 32], 100),
                (b"main", [3u8; 32], 100),
                (b"next", [4u8; 32], 101),
            ],
        );
        let db = ImmutableDB::open(dir.path()).unwrap();

        let (s, h, _) = db
            .get_next_block_after_point(100, &Hash32::from_bytes([0x99; 32]))
            .unwrap()
            .expect("fallback to strict-after lookup");
        assert_eq!((s, h), (101, Hash32::from_bytes([4u8; 32])));
    }

    /// The chain-order successor of a chunk's last block is the next chunk's
    /// first block.
    #[test]
    fn test_get_next_block_after_point_crosses_chunk_boundary() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[(b"a", [1u8; 32], 10), (b"b", [2u8; 32], 20)],
        );
        create_test_chunk(dir.path(), 1, &[(b"c", [3u8; 32], 30)]);
        let db = ImmutableDB::open(dir.path()).unwrap();

        let (s, h, cbor) = db
            .get_next_block_after_point(20, &Hash32::from_bytes([2u8; 32]))
            .unwrap()
            .expect("first block of next chunk");
        assert_eq!((s, h), (30, Hash32::from_bytes([3u8; 32])));
        assert_eq!(cbor, b"c");
    }

    #[test]
    fn test_get_block_by_hash() {
        let dir = tempfile::tempdir().unwrap();
        let hash = [42u8; 32];
        create_test_chunk(dir.path(), 0, &[(b"block_data", hash, 100)]);

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 1);
        assert!(db.has_block(&Hash32::from_bytes(hash)));
        assert_eq!(
            db.get_block(&Hash32::from_bytes(hash)).unwrap(),
            b"block_data"
        );
    }

    #[test]
    fn test_missing_block() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(dir.path(), 0, &[(b"data", [1u8; 32], 100)]);

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert!(!db.has_block(&Hash32::from_bytes([99u8; 32])));
        assert!(db.get_block(&Hash32::from_bytes([99u8; 32])).is_none());
    }

    #[test]
    fn test_chunk_covers_slot_within_chunk() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[(b"a", [1u8; 32], 10), (b"b", [2u8; 32], 30)],
        );
        let db = ImmutableDB::open(dir.path()).unwrap();
        // Slot at first/last entry and slot between them are all covered.
        assert!(db.chunk_covers_slot(10));
        assert!(db.chunk_covers_slot(20));
        assert!(db.chunk_covers_slot(30));
        // Outside the chunk's observed range: not covered.
        assert!(!db.chunk_covers_slot(9));
        assert!(!db.chunk_covers_slot(31));
    }

    #[test]
    fn test_chunk_covers_slot_with_gap_between_chunks() {
        // Mirror the production failure mode: main mithril provides chunks
        // 0 and 2 (i.e. the chunk number-skipping case where the aggregator
        // delivers a non-contiguous chunk sequence). A snapshot tip slot that
        // falls in the gap between two present chunks must NOT be reported
        // as covered — that's the signal the canonicality check needs to
        // trust the haskell-ledger snapshot.
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(dir.path(), 0, &[(b"a", [1u8; 32], 10)]);
        create_test_chunk(dir.path(), 2, &[(b"c", [3u8; 32], 50)]);
        let db = ImmutableDB::open(dir.path()).unwrap();

        assert!(db.chunk_covers_slot(10), "first chunk's slot is covered");
        assert!(db.chunk_covers_slot(50), "third chunk's slot is covered");
        assert!(
            !db.chunk_covers_slot(20),
            "slot inside the missing-chunk gap must report uncovered"
        );
        assert!(
            !db.chunk_covers_slot(40),
            "slot just before next chunk's first block must report uncovered"
        );
    }

    #[test]
    fn test_chunk_covers_slot_empty_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert!(!db.chunk_covers_slot(0));
        assert!(!db.chunk_covers_slot(1_000_000));
    }

    #[test]
    fn test_multiple_chunks() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[(b"block_a", [1u8; 32], 10), (b"block_b", [2u8; 32], 20)],
        );
        create_test_chunk(dir.path(), 1, &[(b"block_c", [3u8; 32], 30)]);

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 3);
        assert_eq!(db.tip_slot(), 30);
        assert!(db.has_block(&Hash32::from_bytes([1u8; 32])));
        assert!(db.has_block(&Hash32::from_bytes([3u8; 32])));
    }

    #[test]
    fn test_get_next_block_after_slot() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[
                (b"b1", [1u8; 32], 10),
                (b"b2", [2u8; 32], 20),
                (b"b3", [3u8; 32], 30),
            ],
        );

        let db = ImmutableDB::open(dir.path()).unwrap();

        let (slot, hash, cbor) = db.get_next_block_after_slot(0).unwrap().unwrap();
        assert_eq!(slot, 10);
        assert_eq!(hash, Hash32::from_bytes([1u8; 32]));
        assert_eq!(cbor, b"b1");

        let (slot, _, cbor) = db.get_next_block_after_slot(10).unwrap().unwrap();
        assert_eq!(slot, 20);
        assert_eq!(cbor, b"b2");

        let (slot, _, _) = db.get_next_block_after_slot(20).unwrap().unwrap();
        assert_eq!(slot, 30);

        assert!(db.get_next_block_after_slot(30).unwrap().is_none());
    }

    #[test]
    fn test_get_blocks_in_slot_range() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[
                (b"b1", [1u8; 32], 10),
                (b"b2", [2u8; 32], 20),
                (b"b3", [3u8; 32], 30),
            ],
        );

        let db = ImmutableDB::open(dir.path()).unwrap();

        let blocks = db.get_blocks_in_slot_range(10, 20).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0], b"b1");
        assert_eq!(blocks[1], b"b2");

        let blocks = db.get_blocks_in_slot_range(25, 35).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0], b"b3");
    }

    #[test]
    fn test_count_blocks_in_slot_range_matches_the_blocks_it_would_read() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[(b"b1", [1u8; 32], 10), (b"b2", [2u8; 32], 20)],
        );
        create_test_chunk(dir.path(), 1, &[(b"b3", [3u8; 32], 30)]);
        let db = ImmutableDB::open(dir.path()).unwrap();
        for (from, to) in [(0, 100), (10, 20), (11, 29), (20, 30), (31, 99), (25, 35)] {
            assert_eq!(
                db.count_blocks_in_slot_range(from, to).unwrap(),
                db.get_blocks_in_slot_range(from, to).unwrap().len(),
                "[{from}, {to}]"
            );
        }
    }

    /// The tail chunk is counted once, however it came to be both on disk and active: before
    /// and after `flush()`, after a reopen, and after appending to the reopened chunk.
    #[test]
    fn test_count_blocks_in_slot_range_counts_the_tail_chunk_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        let mut prev = [0u8; 32];
        let mut append = |db: &mut ImmutableDB, slot: u64| {
            let hash = [slot as u8; 32];
            db.append_block(
                slot,
                slot,
                &Hash32::from_bytes(hash),
                &linked_payload(prev, slot as u8, 64),
                false,
            )
            .unwrap();
            prev = hash;
        };
        for slot in [100, 101, 102] {
            append(&mut db, slot);
        }
        assert_eq!(
            db.count_blocks_in_slot_range(0, 1_000).unwrap(),
            3,
            "unflushed"
        );
        db.flush().unwrap();
        assert_eq!(
            db.count_blocks_in_slot_range(0, 1_000).unwrap(),
            3,
            "after flush"
        );
        assert_eq!(db.count_blocks_in_slot_range(101, 1_000).unwrap(), 2);
        drop(db);

        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        assert_eq!(
            db.count_blocks_in_slot_range(0, 1_000).unwrap(),
            3,
            "after reopen"
        );
        append(&mut db, 103);
        assert_eq!(
            db.count_blocks_in_slot_range(0, 1_000).unwrap(),
            4,
            "reopened + 1"
        );
        db.flush().unwrap();
        assert_eq!(
            db.count_blocks_in_slot_range(0, 1_000).unwrap(),
            4,
            "reopened + 1, flushed"
        );
        // A block in the next chunk finalises the first; both are then counted once.
        append(&mut db, 432_100);
        assert_eq!(db.count_blocks_in_slot_range(0, 500_000).unwrap(), 5);
        assert_eq!(db.count_blocks_in_slot_range(432_000, 500_000).unwrap(), 1);
    }

    #[test]
    fn test_cross_chunk_slot_range() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(dir.path(), 0, &[(b"b1", [1u8; 32], 10)]);
        create_test_chunk(dir.path(), 1, &[(b"b2", [2u8; 32], 20)]);

        let db = ImmutableDB::open(dir.path()).unwrap();

        let blocks = db.get_blocks_in_slot_range(5, 25).unwrap();
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn test_tip_tracking() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[(b"b1", [1u8; 32], 100), (b"b2", [2u8; 32], 200)],
        );
        create_test_chunk(dir.path(), 1, &[(b"b3", [3u8; 32], 300)]);

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.tip_slot(), 300);
        assert_eq!(db.tip_hash(), Hash32::from_bytes([3u8; 32]));
    }

    // -----------------------------------------------------------------------
    // Malformed / truncated secondary index handling
    // -----------------------------------------------------------------------

    #[test]
    fn test_empty_secondary_index() {
        // Empty secondary file should be gracefully skipped
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        // Create a non-empty chunk but an empty secondary index
        fs::File::create(&chunk_path)
            .unwrap()
            .write_all(b"some block data")
            .unwrap();
        fs::File::create(&secondary_path).unwrap();

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 0);
        assert_eq!(db.tip_slot(), 0);
    }

    #[test]
    fn test_truncated_secondary_index_less_than_entry_size() {
        // Secondary file with fewer than 56 bytes should be skipped
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        fs::File::create(&chunk_path)
            .unwrap()
            .write_all(b"block data")
            .unwrap();
        // Write only 30 bytes — not enough for a single 56-byte entry
        fs::File::create(&secondary_path)
            .unwrap()
            .write_all(&[0u8; 30])
            .unwrap();

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 0);
    }

    #[test]
    fn test_truncated_secondary_index_trailing_bytes() {
        // Secondary file with one valid entry + trailing bytes that
        // don't form a complete entry. The valid entry should be parsed;
        // the trailing bytes should be ignored.
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        let block_data = b"hello_block";
        fs::File::create(&chunk_path)
            .unwrap()
            .write_all(block_data)
            .unwrap();

        // Build one valid 56-byte secondary entry
        let mut entry = [0u8; 56];
        entry[0..8].copy_from_slice(&0u64.to_be_bytes()); // block_offset = 0
        entry[16..48].copy_from_slice(&[7u8; 32]); // header_hash
        entry[48..56].copy_from_slice(&42u64.to_be_bytes()); // slot = 42

        let mut secondary_file = fs::File::create(&secondary_path).unwrap();
        secondary_file.write_all(&entry).unwrap();
        // Append 20 trailing garbage bytes (less than a full entry)
        secondary_file.write_all(&[0xFFu8; 20]).unwrap();

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 1);
        assert_eq!(db.tip_slot(), 42);
        assert!(db.has_block(&Hash32::from_bytes([7u8; 32])));

        // Block data should be readable
        let cbor = db.get_block(&Hash32::from_bytes([7u8; 32])).unwrap();
        assert_eq!(cbor, block_data);
    }

    #[test]
    fn test_corrupted_secondary_data_graceful() {
        // Even with corrupted data in the secondary index, the parser
        // should not panic. It may produce wrong block locations, but
        // read_block_at will catch invalid offsets.
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        fs::File::create(&chunk_path)
            .unwrap()
            .write_all(b"data")
            .unwrap();

        // Write 56 bytes of garbage — valid entry size but nonsensical values
        let garbage = [0xABu8; 56];
        fs::File::create(&secondary_path)
            .unwrap()
            .write_all(&garbage)
            .unwrap();

        // Should not panic — open-time reconciliation detects that the
        // garbage secondary entry fails the offset/CRC check against the
        // chunk data, so the tail chunk is quarantined.  The result is 0
        // blocks rather than 1, because no valid blocks survived.
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 0);

        // Lookup for the garbage hash must not panic
        let hash = {
            let mut h = [0u8; 32];
            h.copy_from_slice(&garbage[16..48]);
            Hash32::from_bytes(h)
        };
        // Block was rejected during validation; get_block returns None
        let result = db.get_block(&hash);
        assert!(result.is_none());
    }

    #[test]
    fn test_missing_chunk_file_skipped() {
        // Secondary exists but chunk file is missing — should skip gracefully
        let dir = tempfile::tempdir().unwrap();
        // Only create a secondary file, no .chunk file
        let secondary_path = dir.path().join("00000.secondary");
        let mut entry = [0u8; 56];
        entry[48..56].copy_from_slice(&100u64.to_be_bytes());
        fs::File::create(&secondary_path)
            .unwrap()
            .write_all(&entry)
            .unwrap();

        // Also need the chunk file to exist for it to be discovered
        // (chunks are discovered by scanning for .chunk files)
        // So this should result in 0 blocks since there's no .chunk
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 0);
    }

    #[test]
    fn test_read_be_u64_helper() {
        // Verify the helper function
        assert_eq!(read_be_u64(&[0, 0, 0, 0, 0, 0, 0, 1]), Some(1));
        assert_eq!(
            read_be_u64(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
            Some(u64::MAX)
        );
        assert_eq!(read_be_u64(&[0, 0, 0, 0, 0, 0, 0]), None); // 7 bytes
        assert_eq!(read_be_u64(&[0, 0, 0, 0, 0, 0, 0, 0, 0]), None); // 9 bytes
        assert_eq!(read_be_u64(&[]), None); // empty
    }

    #[test]
    fn test_get_next_block_after_slot_with_truncated_secondary() {
        // Create a valid chunk + secondary, then verify queries work with
        // trailing bytes in the secondary index.
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        fs::File::create(&chunk_path)
            .unwrap()
            .write_all(b"b1b2")
            .unwrap();

        let mut secondary_file = fs::File::create(&secondary_path).unwrap();

        // Entry 1: offset=0, hash=[1;32], slot=10
        let mut e1 = [0u8; 56];
        e1[0..8].copy_from_slice(&0u64.to_be_bytes());
        e1[16..48].copy_from_slice(&[1u8; 32]);
        e1[48..56].copy_from_slice(&10u64.to_be_bytes());
        secondary_file.write_all(&e1).unwrap();

        // Entry 2: offset=2, hash=[2;32], slot=20
        let mut e2 = [0u8; 56];
        e2[0..8].copy_from_slice(&2u64.to_be_bytes());
        e2[16..48].copy_from_slice(&[2u8; 32]);
        e2[48..56].copy_from_slice(&20u64.to_be_bytes());
        secondary_file.write_all(&e2).unwrap();

        // Trailing garbage (less than a full entry)
        secondary_file.write_all(&[0xCC; 10]).unwrap();

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 2);

        // get_next_block_after_slot should work correctly
        let result = db.get_next_block_after_slot(0).unwrap();
        assert!(result.is_some());
        let (slot, _, _) = result.unwrap();
        assert_eq!(slot, 10);

        let result = db.get_next_block_after_slot(10).unwrap();
        assert!(result.is_some());
        let (slot, _, _) = result.unwrap();
        assert_eq!(slot, 20);
    }

    #[test]
    fn test_get_blocks_in_slot_range_with_truncated_secondary() {
        // Verify slot range queries gracefully handle trailing bytes
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        fs::File::create(&chunk_path)
            .unwrap()
            .write_all(b"aabb")
            .unwrap();

        let mut secondary_file = fs::File::create(&secondary_path).unwrap();

        let mut e1 = [0u8; 56];
        e1[0..8].copy_from_slice(&0u64.to_be_bytes());
        e1[16..48].copy_from_slice(&[1u8; 32]);
        e1[48..56].copy_from_slice(&10u64.to_be_bytes());
        secondary_file.write_all(&e1).unwrap();

        let mut e2 = [0u8; 56];
        e2[0..8].copy_from_slice(&2u64.to_be_bytes());
        e2[16..48].copy_from_slice(&[2u8; 32]);
        e2[48..56].copy_from_slice(&20u64.to_be_bytes());
        secondary_file.write_all(&e2).unwrap();

        // 40 trailing garbage bytes
        secondary_file.write_all(&[0xDD; 40]).unwrap();

        let db = ImmutableDB::open(dir.path()).unwrap();

        let blocks = db.get_blocks_in_slot_range(5, 25).unwrap();
        assert_eq!(blocks.len(), 2);
    }

    // -----------------------------------------------------------------------
    // Mmap block index integration tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_open_with_mmap_config() {
        let dir = tempfile::tempdir().unwrap();
        let hash = [42u8; 32];
        create_test_chunk(dir.path(), 0, &[(b"block_data", hash, 100)]);

        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        };
        let db = ImmutableDB::open_with_config(dir.path(), &config).unwrap();
        assert_eq!(db.total_blocks(), 1);
        assert!(db.has_block(&Hash32::from_bytes(hash)));
        assert_eq!(
            db.get_block(&Hash32::from_bytes(hash)).unwrap(),
            b"block_data"
        );
        // hash_index.dat should be created
        assert!(dir.path().join("hash_index.dat").exists());
    }

    #[test]
    fn test_mmap_multiple_chunks() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[(b"block_a", [1u8; 32], 10), (b"block_b", [2u8; 32], 20)],
        );
        create_test_chunk(dir.path(), 1, &[(b"block_c", [3u8; 32], 30)]);

        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        };
        let db = ImmutableDB::open_with_config(dir.path(), &config).unwrap();
        assert_eq!(db.total_blocks(), 3);
        assert_eq!(db.tip_slot(), 30);
        assert!(db.has_block(&Hash32::from_bytes([1u8; 32])));
        assert!(db.has_block(&Hash32::from_bytes([3u8; 32])));
    }

    #[test]
    fn test_mmap_reuses_existing_index() {
        let dir = tempfile::tempdir().unwrap();
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        };

        create_test_chunk(dir.path(), 0, &[(b"b1", [1u8; 32], 10)]);

        // First open — builds hash_index.dat
        let db1 = ImmutableDB::open_with_config(dir.path(), &config).unwrap();
        assert_eq!(db1.total_blocks(), 1);
        drop(db1);

        // Second open — should reuse existing hash_index.dat (count matches)
        let db2 = ImmutableDB::open_with_config(dir.path(), &config).unwrap();
        assert_eq!(db2.total_blocks(), 1);
        assert!(db2.has_block(&Hash32::from_bytes([1u8; 32])));
    }

    #[test]
    fn test_mmap_rebuild_when_stale() {
        let dir = tempfile::tempdir().unwrap();
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        };

        create_test_chunk(dir.path(), 0, &[(b"b1", [1u8; 32], 10)]);

        // First open — builds hash_index.dat
        let db1 = ImmutableDB::open_with_config(dir.path(), &config).unwrap();
        drop(db1);

        // Add another chunk — now the index is stale
        create_test_chunk(dir.path(), 1, &[(b"b2", [2u8; 32], 20)]);

        // Reopen — should rebuild since count changed
        let db2 = ImmutableDB::open_with_config(dir.path(), &config).unwrap();
        assert_eq!(db2.total_blocks(), 2);
        assert!(db2.has_block(&Hash32::from_bytes([1u8; 32])));
        assert!(db2.has_block(&Hash32::from_bytes([2u8; 32])));
    }

    #[test]
    fn test_open_empty_dir_with_mmap() {
        let dir = tempfile::tempdir().unwrap();
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        };
        let db = ImmutableDB::open_with_config(dir.path(), &config).unwrap();
        assert_eq!(db.total_blocks(), 0);
        assert_eq!(db.tip_slot(), 0);
    }

    /// The only chunk goes because its first block is damaged: the index of its
    /// blocks must not be loaded again, or the store claims to have them.
    #[test]
    fn a_cut_that_leaves_no_block_leaves_no_index_entry() {
        let dir = tempfile::tempdir().unwrap();
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            ..ImmutableConfig::default()
        };
        let open = || ImmutableDB::open_for_writing_with_config(dir.path(), &config, 432_000);
        let hashes = [Hash32::from_bytes([1; 32]), Hash32::from_bytes([2; 32])];
        let mut db = open().unwrap();
        for (n, hash) in (1u64..).zip(&hashes) {
            db.append_block(n * 10, n, hash, b"a block", false).unwrap();
        }
        drop(db);
        let _ = std::fs::remove_file(dir.path().join(CLEAN_MARKER));
        let chunk = dir.path().join("00000.chunk");
        let mut data = std::fs::read(&chunk).unwrap();
        data[0] ^= 1;
        std::fs::write(&chunk, data).unwrap();

        let db = open().unwrap();
        assert_eq!(db.total_blocks(), 0, "control: nothing is left");
        for hash in &hashes {
            assert!(!db.has_block(hash));
        }
    }

    #[test]
    fn test_open_for_writing_with_mmap_config() {
        let dir = tempfile::tempdir().unwrap();
        let (hash, cbor) = numbered_block(1);
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
        db.append_block(10, 1, &hash, &cbor, false).unwrap();
        db.flush().unwrap();
        drop(db);

        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        };
        let mut db =
            ImmutableDB::open_for_writing_with_config(dir.path(), &config, 432_000).unwrap();
        assert!(db.is_writable());
        assert_eq!(db.total_blocks(), 1);

        // Append a block
        let new_hash = Hash32::from_bytes([99u8; 32]);
        db.append_block(20, 2, &new_hash, b"new_block", false)
            .unwrap();
        assert!(db.has_block(&new_hash));
        assert_eq!(db.get_block(&new_hash).unwrap(), b"new_block");
        assert_eq!(db.total_blocks(), 2);
    }

    #[test]
    fn test_default_config_matches_original_behavior() {
        // Default config should produce identical results to open()
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(
            dir.path(),
            0,
            &[(b"b1", [1u8; 32], 10), (b"b2", [2u8; 32], 20)],
        );

        let db_default = ImmutableDB::open(dir.path()).unwrap();
        let db_config =
            ImmutableDB::open_with_config(dir.path(), &ImmutableConfig::default()).unwrap();

        assert_eq!(db_default.total_blocks(), db_config.total_blocks());
        assert_eq!(db_default.tip_slot(), db_config.tip_slot());
        assert_eq!(db_default.tip_hash(), db_config.tip_hash());
    }

    // -----------------------------------------------------------------------
    // CRC32 verification tests
    // -----------------------------------------------------------------------

    /// Build a chunk file + secondary index with CRC32 checksums in the
    /// secondary entries.
    fn create_test_chunk_with_crc(
        dir: &Path,
        chunk_num: u64,
        blocks: &[(&[u8], [u8; 32], u64)], // (cbor, hash, slot)
    ) {
        let chunk_path = dir.join(format!("{chunk_num:05}.chunk"));
        let secondary_path = dir.join(format!("{chunk_num:05}.secondary"));

        let mut chunk_file = fs::File::create(&chunk_path).unwrap();
        let mut secondary_file = fs::File::create(&secondary_path).unwrap();

        let mut offset = 0u64;
        for (cbor, hash, slot) in blocks {
            chunk_file.write_all(cbor).unwrap();

            let checksum = crc32fast::hash(cbor);

            let mut entry = [0u8; 56];
            entry[0..8].copy_from_slice(&offset.to_be_bytes());
            // bytes 12..16: CRC32 checksum
            entry[12..16].copy_from_slice(&checksum.to_be_bytes());
            entry[16..48].copy_from_slice(hash);
            entry[48..56].copy_from_slice(&slot.to_be_bytes());
            secondary_file.write_all(&entry).unwrap();

            offset += cbor.len() as u64;
        }
    }

    #[test]
    fn test_crc32_write_and_verify() {
        // Blocks written via append_block should have CRC32 stored
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();

        let hash = Hash32::from_bytes([42u8; 32]);
        let cbor = b"test block data with CRC";
        db.append_block(100, 1, &hash, cbor, false).unwrap();

        // Read back — should succeed with valid CRC
        let result = db.get_block(&hash).unwrap();
        assert_eq!(result, cbor);

        // Verify the checksum was stored
        assert_eq!(db.checksums.get(&hash), Some(&crc32fast::hash(cbor)));
    }

    #[test]
    fn test_crc32_persisted_in_secondary_index() {
        // Write blocks, flush, re-open, verify CRC is loaded from secondary index
        let dir = tempfile::tempdir().unwrap();
        let hash = Hash32::from_bytes([42u8; 32]);
        let cbor = b"block for CRC persistence test";

        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
            db.append_block(100, 1, &hash, cbor, false).unwrap();
            db.flush().unwrap();
        }

        // Re-open and verify CRC is loaded
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert!(db.checksums.contains_key(&hash));
        assert_eq!(db.checksums[&hash], crc32fast::hash(cbor));

        // Read should succeed
        let result = db.get_block(&hash).unwrap();
        assert_eq!(result, cbor);
    }

    #[test]
    fn test_crc32_mismatch_detection_rejects_corrupted_data() {
        // Create a chunk with valid CRC, then corrupt the chunk data.
        // The read should return None to prevent propagation of corrupt data.
        let dir = tempfile::tempdir().unwrap();
        let hash = [42u8; 32];
        let cbor = b"original data";

        // Create chunk with correct CRC
        create_test_chunk_with_crc(dir.path(), 0, &[(cbor, hash, 100)]);

        // Now corrupt the chunk file by overwriting the data
        let chunk_path = dir.path().join("00000.chunk");
        fs::write(&chunk_path, b"corrupted dat").unwrap(); // same length, different content

        let db = ImmutableDB::open(dir.path()).unwrap();

        // Open-time reconciliation detects the CRC mismatch and quarantines
        // the unverifiable tail chunk entirely.
        // The block is no longer accessible — not just rejected at read time.
        let hash32 = Hash32::from_bytes(hash);
        assert!(
            !db.checksums.contains_key(&hash32),
            "corrupted block should be evicted from checksums on startup validation"
        );

        // Read must return None — the block was removed from the index
        let result = db.get_block(&hash32);
        assert!(result.is_none());
    }

    #[test]
    fn test_crc32_legacy_entries_no_checksum() {
        // Legacy entries (checksum=0) should not trigger CRC verification
        let dir = tempfile::tempdir().unwrap();
        let hash = [42u8; 32];

        // create_test_chunk writes entries with checksum=0 (legacy)
        create_test_chunk(dir.path(), 0, &[(b"block_data", hash, 100)]);

        let db = ImmutableDB::open(dir.path()).unwrap();

        // No checksum should be stored for legacy entries
        assert!(!db.checksums.contains_key(&Hash32::from_bytes(hash)));

        // Read should work without CRC verification
        let result = db.get_block(&Hash32::from_bytes(hash)).unwrap();
        assert_eq!(result, b"block_data");
    }

    #[test]
    fn test_crc32_valid_read_after_write_and_reopen() {
        // Full round-trip: write, flush, reopen, read with CRC verification
        let dir = tempfile::tempdir().unwrap();
        let blocks = vec![
            (Hash32::from_bytes([1u8; 32]), b"block_one".as_slice()),
            (Hash32::from_bytes([2u8; 32]), b"block_two".as_slice()),
            (Hash32::from_bytes([3u8; 32]), b"block_three".as_slice()),
        ];

        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
            for (i, (hash, cbor)) in blocks.iter().enumerate() {
                db.append_block((i as u64 + 1) * 10, i as u64 + 1, hash, cbor, false)
                    .unwrap();
            }
            db.flush().unwrap();
        }

        // Re-open and verify all blocks pass CRC verification
        let db = ImmutableDB::open(dir.path()).unwrap();
        for (hash, cbor) in &blocks {
            let result = db.get_block(hash).unwrap();
            assert_eq!(result, *cbor);
            assert!(db.checksums.contains_key(hash));
        }
    }

    // -----------------------------------------------------------------------
    // Additional edge case tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_append_block_at_slot_zero() {
        // First block at slot 0 should work correctly
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();

        let hash = Hash32::from_bytes([1u8; 32]);
        db.append_block(0, 0, &hash, b"genesis_block", false)
            .unwrap();

        assert_eq!(db.total_blocks(), 1);
        assert_eq!(db.tip_slot(), 0);
        assert!(db.has_block(&hash));
        assert_eq!(db.get_block(&hash).unwrap(), b"genesis_block");
    }

    #[test]
    fn a_gap_of_hundreds_of_chunks_is_written() {
        a_gap_is_written(300);
    }

    /// Above the limit there once was.
    #[test]
    #[ignore = "an fsync for each chunk: over a minute on macOS"]
    fn a_gap_of_more_than_ten_thousand_chunks_is_written() {
        a_gap_is_written(10_001);
    }

    /// `gap` chunks without a block get their files, and the database is the same after
    /// a restart.
    fn a_gap_is_written(gap: u64) {
        let dir = tempfile::tempdir().unwrap();
        let (b1, b2) = (Hash32::from_bytes([1; 32]), Hash32::from_bytes([2; 32]));
        let mut db = ImmutableDB::open_for_writing(dir.path(), 2).unwrap();
        db.append_block(1, 1, &b1, b"one", false).unwrap();
        db.append_block((gap + 1) * 2, 2, &b2, b"two", false)
            .unwrap();
        db.flush().unwrap();
        drop(db);

        let empty = ImmutableDB::primary_index(0, 2, &[]);
        for n in 1..=gap {
            let read = |ext| fs::read(dir.path().join(format!("{n:05}.{ext}"))).unwrap();
            assert!(read("chunk").is_empty(), "chunk {n}");
            assert!(read("secondary").is_empty(), "chunk {n}");
            assert_eq!(read("primary"), empty, "chunk {n}");
        }
        let db = ImmutableDB::open_for_writing(dir.path(), 2).unwrap();
        assert_eq!(db.total_blocks(), 2);
        assert_eq!(db.last_chunk_on_disk, Some(gap + 1));
        assert_eq!(db.get_block(&b2).unwrap(), b"two");
    }

    #[test]
    fn test_secondary_index_survives_flush_and_reopen() {
        // Write blocks, flush, reopen and verify all data survives
        let dir = tempfile::tempdir().unwrap();
        let hashes: Vec<Hash32> = (1..=5u8).map(|i| Hash32::from_bytes([i; 32])).collect();

        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
            for (i, hash) in hashes.iter().enumerate() {
                let cbor = format!("block_{}", i + 1);
                db.append_block(
                    (i as u64 + 1) * 100,
                    i as u64 + 1,
                    hash,
                    cbor.as_bytes(),
                    false,
                )
                .unwrap();
            }
            db.flush().unwrap();
        }

        // Reopen and verify all blocks
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 5);
        assert_eq!(db.tip_slot(), 500);
        for (i, hash) in hashes.iter().enumerate() {
            assert!(db.has_block(hash));
            let cbor = db.get_block(hash).unwrap();
            assert_eq!(cbor, format!("block_{}", i + 1).as_bytes());
        }
    }

    #[test]
    fn test_secondary_index_missing_chunk_file_read() {
        // Create chunk + secondary, then delete chunk file.
        // has_block returns true (index exists) but get_block returns None (can't read).
        let dir = tempfile::tempdir().unwrap();
        let hash = [42u8; 32];
        create_test_chunk(dir.path(), 0, &[(b"block_data", hash, 100)]);

        // Delete the chunk file but keep secondary
        fs::remove_file(dir.path().join("00000.chunk")).unwrap();

        let db = ImmutableDB::open(dir.path()).unwrap();
        // Chunk file is gone so no blocks discovered (chunks found by .chunk files)
        assert_eq!(db.total_blocks(), 0);
    }

    #[test]
    fn test_crc32_mismatch_rejects_corrupted_block() {
        // Corrupt the block data on disk, verify get_block returns None
        // (CRC mismatch rejects the block to prevent propagation of corrupt data)
        let dir = tempfile::tempdir().unwrap();
        let hash = Hash32::from_bytes([42u8; 32]);
        let original = b"original_block_data_here";

        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
            db.append_block(100, 1, &hash, original, false).unwrap();
            db.flush().unwrap();
        }

        // Corrupt the chunk file (overwrite with same-length different content)
        let chunk_path = dir.path().join("00000.chunk");
        let corrupted = b"CORRUPTED_block_data_hXX";
        assert_eq!(corrupted.len(), original.len());
        fs::write(&chunk_path, corrupted).unwrap();

        // Reopen - CRC mismatch should reject the corrupted block
        let db = ImmutableDB::open(dir.path()).unwrap();
        let result = db.get_block(&hash);
        assert!(result.is_none());
    }

    #[test]
    fn test_finalize_and_reopen() {
        // Write blocks to active chunk, finalize, write more, flush, reopen
        let dir = tempfile::tempdir().unwrap();
        let h1 = Hash32::from_bytes([1u8; 32]);
        let h2 = Hash32::from_bytes([2u8; 32]);
        let h3 = Hash32::from_bytes([3u8; 32]);

        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 432_000).unwrap();
            db.append_block(10, 1, &h1, b"epoch0_block1", false)
                .unwrap();
            db.append_block(20, 2, &h2, b"epoch0_block2", false)
                .unwrap();
            db.append_block(30, 3, &h3, b"epoch1_block1", false)
                .unwrap();
            db.flush().unwrap();
        }

        // Reopen and verify all blocks across finalized + active chunks
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 3);
        assert!(db.has_block(&h1));
        assert!(db.has_block(&h2));
        assert!(db.has_block(&h3));
        assert_eq!(db.get_block(&h1).unwrap(), b"epoch0_block1");
        assert_eq!(db.get_block(&h3).unwrap(), b"epoch1_block1");
    }

    #[test]
    fn test_read_crc32_from_entry_helper() {
        // Short entry returns 0
        assert_eq!(read_crc32_from_entry(&[0u8; 10]), 0);

        // Entry with CRC at bytes 12..16
        let mut entry = [0u8; 56];
        entry[12..16].copy_from_slice(&42u32.to_be_bytes());
        assert_eq!(read_crc32_from_entry(&entry), 42);

        // All-zero CRC field
        assert_eq!(read_crc32_from_entry(&[0u8; 56]), 0);
    }

    // -----------------------------------------------------------------------
    // Primary index, EBB, and chunk numbering tests (issue #312)
    // -----------------------------------------------------------------------

    /// Helper to read a u32 BE at a given byte offset within the primary index data.
    fn read_primary_offset(data: &[u8], entry_index: usize) -> u32 {
        // Skip the 1-byte version header, then each entry is 4 bytes
        let offset = 1 + entry_index * 4;
        u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ])
    }

    /// A chunk holding NO EBB still reserves relative slot 0 for one, so a
    /// block at absolute slot `s` sits at primary entry `s - first + 1` and the
    /// index has `chunk_size + 2` entries.
    ///
    /// Both facts are measured off a real cardano-node mainnet database, where
    /// chunks 208 (Shelley), 2351 (Mary) and 3000 (Alonzo) all carry 21602
    /// entries and all match `slot - first + 1` — never `slot - first`.
    /// dugite chose the arity and the mapping from whether an EBB happened to
    /// be present, so every Shelley+ chunk was both the wrong length and
    /// shifted down one slot (issue #1081).
    #[test]
    fn primary_index_reserves_the_ebb_slot_even_with_no_ebb() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_size = 1000u64;

        let mut db = ImmutableDB::open_for_writing(dir.path(), chunk_size).unwrap();
        db.append_block(100, 1, &Hash32::from_bytes([1u8; 32]), b"b1", false)
            .unwrap();
        db.append_block(200, 2, &Hash32::from_bytes([2u8; 32]), b"b2", false)
            .unwrap();
        db.append_block(300, 3, &Hash32::from_bytes([3u8; 32]), b"b3", false)
            .unwrap();
        db.flush().unwrap();

        let data = fs::read(dir.path().join("00000.primary")).unwrap();

        // `chunk_size` regular slots + 1 EBB slot + 1 sentinel.
        let num_entries = chunk_size as usize + 2;
        assert_eq!(
            data.len(),
            1 + num_entries * 4,
            "primary index arity must come from the chunk size, not the contents"
        );
        assert_eq!(data[0], 0x01, "Version byte should be 0x01");

        // Slot 0 is the EBB slot and is empty here, so nothing has moved yet.
        assert_eq!(read_primary_offset(&data, 0), 0);
        assert_eq!(read_primary_offset(&data, 100), 0);

        // Slot 100 → entry 101. Entry 100 must be EMPTY: that is the whole
        // off-by-one, and asserting only entry 101 would pass under the bug
        // too, because offsets are non-decreasing.
        assert_eq!(read_primary_offset(&data, 101), 0);
        assert_eq!(read_primary_offset(&data, 102), 56);

        // Slot 200 → entry 201; slot 300 → entry 301.
        assert_eq!(read_primary_offset(&data, 201), 56);
        assert_eq!(read_primary_offset(&data, 202), 112);
        assert_eq!(read_primary_offset(&data, 301), 112);
        assert_eq!(read_primary_offset(&data, 302), 168);

        // Sentinel (last entry) = total secondary file size = 3 * 56 = 168
        assert_eq!(read_primary_offset(&data, num_entries - 1), 168);
    }

    #[test]
    fn test_primary_index_written_on_flush() {
        // flush() should also write .primary for the active chunk.
        let dir = tempfile::tempdir().unwrap();

        let mut db = ImmutableDB::open_for_writing(dir.path(), 1000).unwrap();
        db.append_block(50, 1, &Hash32::from_bytes([1u8; 32]), b"b1", false)
            .unwrap();
        db.flush().unwrap();

        let primary_path = dir.path().join("00000.primary");
        assert!(
            primary_path.exists(),
            ".primary file should exist after flush"
        );
    }

    #[test]
    fn test_primary_index_ebb_entry() {
        // EBB-capable chunk (has_ebb=true): epoch_length + 2 entries.
        // Slot 0 = EBB, slots 1..epoch_length = regular.
        let dir = tempfile::tempdir().unwrap();
        let epoch_length = 500u64;

        let mut db = ImmutableDB::open_for_writing(dir.path(), epoch_length).unwrap();
        // EBB: pass epoch number (0) as slot, is_ebb=true
        db.append_block(0, 0, &Hash32::from_bytes([1u8; 32]), b"ebb", true)
            .unwrap();
        // Regular block at slot 100
        db.append_block(100, 1, &Hash32::from_bytes([2u8; 32]), b"regular", false)
            .unwrap();
        db.flush().unwrap();

        let data = fs::read(dir.path().join("00000.primary")).unwrap();

        // EBB chunk: chunk_size + 2 entries + version byte — the SAME arity as
        // the no-EBB chunk above.
        let num_entries = epoch_length as usize + 2;
        assert_eq!(data.len(), 1 + num_entries * 4);
        assert_eq!(data[0], 0x01, "Version byte");

        // Entry 0 (EBB position): offset = 0 (EBB is first secondary entry)
        assert_eq!(read_primary_offset(&data, 0), 0);
        // Entry 1 (after EBB): offset = 56 (EBB consumed one secondary entry)
        assert_eq!(read_primary_offset(&data, 1), 56);

        // Slot 100 maps to entry[101] in EBB-capable chunk (offset by 1 for EBB slot)
        // No blocks between slot 0 and slot 100, so offset stays at 56
        assert_eq!(read_primary_offset(&data, 100), 56);
        // Entry after slot 100: offset = 56 + 56 = 112
        assert_eq!(read_primary_offset(&data, 101), 56);
        assert_eq!(read_primary_offset(&data, 102), 112);

        // Sentinel = total secondary size = 2 * 56 = 112
        assert_eq!(read_primary_offset(&data, num_entries - 1), 112);
    }

    /// An EBB is appended with its own SLOT, like every other block, and the
    /// secondary index records its EPOCH NUMBER — the two differ by a factor of
    /// the chunk size, and writing the slot is what made a dugite mainnet DB
    /// read `…, 21600, 21600, …` where cardano-node writes `…, 1, …` (#1081).
    #[test]
    fn test_secondary_entry_ebb_stores_epoch_number() {
        let dir = tempfile::tempdir().unwrap();

        let mut db = ImmutableDB::open_for_writing(dir.path(), 1000).unwrap();
        // The EBB for epoch 5 sits at slot 5 * 1000, as dugite's Byron decoder
        // assigns it (`epoch * byron_epoch_length`).
        db.append_block(5000, 0, &Hash32::from_bytes([1u8; 32]), b"ebb_epoch5", true)
            .unwrap();
        db.flush().unwrap();

        // It lands in chunk 5, and its `blockOrEBB` is the epoch, not the slot.
        let secondary_data = fs::read(dir.path().join("00005.secondary")).unwrap();
        assert_eq!(secondary_data.len(), SECONDARY_ENTRY_SIZE);

        let slot_bytes: [u8; 8] = secondary_data[48..56].try_into().unwrap();
        let slot_value = u64::from_be_bytes(slot_bytes);
        assert_eq!(
            slot_value, 5,
            "EBB block_or_ebb should contain the epoch number, not slot 5000"
        );

        // And it occupies relative slot 0, so entry 1 has already advanced.
        let primary = fs::read(dir.path().join("00005.primary")).unwrap();
        assert_eq!(read_primary_offset(&primary, 0), 0);
        assert_eq!(read_primary_offset(&primary, 1), 56);
    }

    /// The slot of a boundary block is its own, whichever index names it: a peer
    /// that offers the block as a point names that slot.
    #[test]
    fn the_slot_of_a_boundary_block_is_not_its_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 1000).unwrap();
        let (ebb, main, later) = (
            Hash32::from_bytes([1u8; 32]),
            Hash32::from_bytes([2u8; 32]),
            Hash32::from_bytes([3u8; 32]),
        );
        db.append_block(5000, 0, &ebb, &[0x82, 0x00, 0x83], true)
            .unwrap();
        db.append_block(5000, 1, &main, &[0x82, 0x01, 0x83], false)
            .unwrap();
        let both = |db: &ImmutableDB| [&ebb, &main].map(|h| db.slot_of(h).unwrap());
        assert_eq!(both(&db), [Some(5000); 2], "the open chunk");
        db.append_block(6005, 2, &later, &[0x82, 0x01, 0x83], false)
            .unwrap();
        db.flush().unwrap();
        assert_eq!(both(&db), [Some(5000); 2], "a closed chunk");
        assert_eq!(db.slot_of(&later).unwrap(), Some(6005));
    }

    fn numbered_block(n: u64) -> (Hash32, Vec<u8>) {
        let mut cbor = vec![0x82, 0x01];
        cbor.extend(n.to_be_bytes());
        (Hash32::from_bytes([n as u8; 32]), cbor)
    }

    /// Append block `n` at slot `n * 5`: two blocks to a chunk of 10 slots.
    fn append_numbered(db: &mut ImmutableDB, n: u64) -> Result<(), ImmutableDBError> {
        let (hash, cbor) = numbered_block(n);
        db.append_block(n * 5, n, &hash, &cbor, false)
    }

    fn index_configs() -> [ImmutableConfig; 2] {
        use crate::config::BlockIndexType::{InMemory, Mmap};
        [InMemory, Mmap].map(|index_type| ImmutableConfig {
            index_type,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        })
    }

    /// The block index and the chunk indexes agree after every step of a write,
    /// a failed one included. No reader runs during one: it has `&mut self`.
    #[test]
    fn every_stored_block_has_a_slot_after_every_step_of_a_write() {
        for config in index_configs() {
            let dir = tempfile::tempdir().unwrap();
            let mut db =
                ImmutableDB::open_for_writing_with_config(dir.path(), &config, 10).unwrap();
            let agree = |db: &ImmutableDB, stored: u64, step: &str| {
                for n in 1..=stored + 1 {
                    let slot = db.slot_of(&numbered_block(n).0).unwrap();
                    assert_eq!(slot, (n <= stored).then_some(n * 5), "block {n} {step}");
                }
                assert!(db.storage_failure().borrow().is_none(), "{step}");
            };
            for n in 1..=9 {
                // Blocks 2, 4, .. begin a chunk, so the one before is finished.
                if n % 2 == 0 {
                    db.fail_finalize_for_test = true;
                    append_numbered(&mut db, n).unwrap_err();
                    db.fail_finalize_for_test = false;
                    agree(&db, n - 1, "after a chunk that could not be finished");
                }
                db.fail_secondary_write_for_test = true;
                append_numbered(&mut db, n).unwrap_err();
                agree(&db, n - 1, "after a failed write");
                append_numbered(&mut db, n).unwrap();
                agree(&db, n, "after an append");
            }
            db.flush().unwrap();
            agree(&db, 9, "after a flush");
        }
    }

    /// Chunks that changed while no node ran, with the clean marker of the last
    /// stop still there: a block that is gone is an unknown hash, not damage.
    #[test]
    fn a_block_index_of_other_chunks_is_not_used() {
        type Change = fn(&Path);
        fn remove(dir: &Path, chunks: std::ops::RangeInclusive<u64>) {
            for n in chunks {
                for ext in ["chunk", "secondary", "primary"] {
                    fs::remove_file(dir.join(format!("{n:05}.{ext}"))).unwrap();
                }
            }
        }
        fn damage(path: PathBuf) {
            let mut bytes = fs::read(&path).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            fs::write(path, bytes).unwrap();
        }
        let changes: [(&str, u64, Change); 5] = [
            ("nothing", 9, |_| {}),
            // Block 9 is the second of the last chunk, 4.
            ("the last block damaged", 8, |d| {
                damage(d.join("00004.chunk"))
            }),
            ("the last chunks removed", 5, |d| remove(d, 3..=4)),
            ("the last index removed", 7, |d| {
                fs::remove_file(d.join("00004.secondary")).unwrap()
            }),
            ("every chunk removed", 0, |d| remove(d, 0..=4)),
        ];
        for (what, left, change) in changes {
            for config in index_configs() {
                let dir = tempfile::tempdir().unwrap();
                let open = || ImmutableDB::open_for_writing_with_config(dir.path(), &config, 10);
                let mut db = open().unwrap();
                (1..=9).for_each(|n| append_numbered(&mut db, n).unwrap());
                db.flush().unwrap();
                drop(db);
                assert!(dir.path().join(CLEAN_MARKER).exists(), "control");
                change(dir.path());

                let db = open().unwrap();
                for n in 1..=9 {
                    let hash = numbered_block(n).0;
                    let slot = db.slot_of(&hash).unwrap();
                    assert_eq!(slot, (n <= left).then_some(n * 5), "{what}: block {n}");
                    assert_eq!(db.has_block(&hash), n <= left, "{what}: block {n}");
                }
                assert!(db.storage_failure().borrow().is_none(), "{what}");
            }
        }
    }

    /// An index of all blocks that cannot be read is a failed read, not an answer
    /// that a stored block does not exist, and the next start builds it again.
    #[test]
    fn an_unreadable_block_index_is_not_an_answer() {
        type Ask = fn(&ImmutableDB, &Hash32) -> bool;
        let questions: [(&str, Ask); 4] = [
            ("has_block", |db, h| db.has_block(h)),
            ("get_block", |db, h| db.get_block(h).is_some()),
            ("slot_of", |db, h| db.slot_of(h).is_ok_and(|s| s.is_some())),
            ("has_verified_block", |db, h| {
                db.has_verified_block(h).is_ok_and(|b| b)
            }),
        ];
        let [_, mmap] = index_configs();
        for (what, ask) in questions {
            let dir = tempfile::tempdir().unwrap();
            let open = || ImmutableDB::open_for_writing_with_config(dir.path(), &mmap, 10).unwrap();
            let mut db = open();
            (1..=9).for_each(|n| append_numbered(&mut db, n).unwrap());
            db.flush().unwrap();
            drop(db);
            let marker = dir.path().join(CLEAN_MARKER);
            let mut db = open();
            let hash = numbered_block(2).0;
            assert!(ask(&db, &hash), "{what}: control");
            assert!(marker.exists(), "{what}: control");

            db.block_index.make_unreadable_for_test();
            assert!(!ask(&db, &hash), "{what}");
            let cause = db.storage_failure().borrow().clone().expect(what);
            let failure = cause.unreadable().expect(what);
            assert!(failure.reason.contains("hash_index.dat"), "{failure}");
            assert_eq!((failure.first_slot, failure.last_slot), (5, 45), "{what}");
            assert!(db.slot_of(&hash).is_err(), "{what}: an error, not None");
            assert!(!marker.exists(), "{what}: the next start checks");
            drop(db);

            let db = open();
            assert!(ask(&db, &hash), "{what}: after the next start");
            assert!(db.storage_failure().borrow().is_none(), "{what}");
        }
    }

    /// A block written before the database was opened again is found in the chunk
    /// that is open, by its slot as by its hash, also once that chunk has grown.
    #[test]
    fn an_old_block_of_a_continued_chunk_is_found_by_its_slot() {
        for config in index_configs() {
            let dir = tempfile::tempdir().unwrap();
            let open = || ImmutableDB::open_for_writing_with_config(dir.path(), &config, 100);
            let mut db = open().unwrap();
            (1..=3).for_each(|n| append_numbered(&mut db, n).unwrap());
            db.flush().unwrap();
            drop(db);
            let mut db = open().unwrap();
            (4..=5).for_each(|n| append_numbered(&mut db, n).unwrap());
            for n in 1..=5 {
                let (hash, cbor) = numbered_block(n);
                let block = Some((n * 5, hash, cbor));
                assert_eq!(db.get_block_at_or_after_slot(n * 5).unwrap(), block, "{n}");
                assert_eq!(
                    db.get_next_block_after_slot(n * 5 - 1).unwrap(),
                    block,
                    "{n}"
                );
                assert_eq!(db.slot_of(&hash).unwrap(), Some(n * 5), "{n}");
            }
            assert!(db.storage_failure().borrow().is_none());
        }
    }

    /// As many blocks, but others: the number of entries does not show it.
    #[test]
    fn a_block_index_of_another_chain_of_the_same_length_is_not_used() {
        let [_, config] = index_configs();
        let make = |blocks: std::ops::RangeInclusive<u64>| {
            let dir = tempfile::tempdir().unwrap();
            let mut db =
                ImmutableDB::open_for_writing_with_config(dir.path(), &config, 10).unwrap();
            for (i, n) in blocks.enumerate() {
                let (hash, cbor) = numbered_block(n);
                let at = i as u64 + 1;
                db.append_block(at * 5, at, &hash, &cbor, false).unwrap();
            }
            db.flush().unwrap();
            dir
        };
        let (ours, other) = (make(1..=9), make(11..=19));
        fs::copy(
            other.path().join("hash_index.dat"),
            ours.path().join("hash_index.dat"),
        )
        .unwrap();
        let db = ImmutableDB::open_for_writing_with_config(ours.path(), &config, 10).unwrap();
        for n in 1..=9 {
            assert_eq!(db.slot_of(&numbered_block(n).0).unwrap(), Some(n * 5));
            assert_eq!(db.slot_of(&numbered_block(n + 10).0).unwrap(), None);
        }
    }

    /// dugite's primary index is BYTE-IDENTICAL to cardano-node's for the same
    /// chunk contents.
    ///
    /// The fixture is a real cardano-node mainnet chunk — 00208, the first
    /// Shelley chunk, 1079 blocks — copied unmodified out of a synced
    /// `db-cn-mainnet`. Its secondary index is fed through dugite's writer and
    /// the result compared against cardano-node's own `.primary`.
    ///
    /// This is the only check that can see the whole of #1081's second half.
    /// The chunk-number invariant (`slot / chunkSize == chunkIndex`) is
    /// satisfied by an index with the wrong arity, the wrong relative-slot
    /// mapping, or both — cardano-node still could not open it. Comparing
    /// against the real bytes cannot be satisfied by a self-consistent wrong
    /// answer, which a same-process round-trip always can.
    #[test]
    fn primary_index_is_byte_identical_to_cardano_nodes() {
        const MAINNET_CHUNK_SIZE: u64 = 21600; // 10 * k, k = 2160
        const CHUNK: u64 = 208;

        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/cardano-node-immutable");
        let secondary = fs::read(fixtures.join("00208.secondary")).unwrap();
        let expected_primary = fs::read(fixtures.join("00208.primary")).unwrap();

        // Rebuild the entries exactly as `append_block` would have recorded
        // them, from cardano-node's own secondary index.
        let first_slot = CHUNK * MAINNET_CHUNK_SIZE;
        let entries: Vec<SecondaryEntry> = secondary
            .chunks_exact(SECONDARY_ENTRY_SIZE)
            .enumerate()
            .map(|(i, raw)| {
                let block_or_ebb = read_be_u64(&raw[48..56]).unwrap();
                let is_ebb = i == 0 && block_or_ebb == CHUNK;
                let mut header_hash = [0u8; 32];
                header_hash.copy_from_slice(&raw[16..48]);
                SecondaryEntry {
                    block_offset: read_be_u64(&raw[0..8]).unwrap(),
                    header_hash,
                    slot: if is_ebb { first_slot } else { block_or_ebb },
                    checksum: u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]),
                    header_offset: u16::from_be_bytes([raw[8], raw[9]]),
                    header_size: u16::from_be_bytes([raw[10], raw[11]]),
                    is_ebb,
                }
            })
            .collect();
        assert_eq!(entries.len(), 1079, "fixture should hold 1079 blocks");

        let dir = tempfile::tempdir().unwrap();
        ImmutableDB::write_primary_index(dir.path(), CHUNK, MAINNET_CHUNK_SIZE, &entries).unwrap();
        let ours = fs::read(dir.path().join("00208.primary")).unwrap();

        assert_eq!(
            ours.len(),
            expected_primary.len(),
            "primary index length differs: {} vs cardano-node's {}",
            ours.len(),
            expected_primary.len()
        );
        if ours != expected_primary {
            let first = ours
                .iter()
                .zip(&expected_primary)
                .position(|(a, b)| a != b)
                .unwrap();
            panic!(
                "primary index differs from cardano-node's at byte {first} \
                 (entry {}): ours {:?} vs theirs {:?}",
                first.saturating_sub(1) / 4,
                &ours[first..(first + 8).min(ours.len())],
                &expected_primary[first..(first + 8).min(expected_primary.len())]
            );
        }
    }

    /// Re-encoding cardano-node's secondary index reproduces it byte for byte.
    ///
    /// Pins the entry layout and, with a Byron fixture, would pin the
    /// `blockOrEBB` union too. Chunk 00208 holds no EBB — every Byron chunk is
    /// ~21600 entries and too large to vendor — so the EBB arm is covered by
    /// [`test_secondary_entry_ebb_stores_epoch_number`] instead.
    #[test]
    fn secondary_index_round_trips_cardano_nodes_bytes() {
        const CHUNK: u64 = 208;
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/cardano-node-immutable");
        let secondary = fs::read(fixtures.join("00208.secondary")).unwrap();

        let mut ours = Vec::with_capacity(secondary.len());
        for (i, raw) in secondary.chunks_exact(SECONDARY_ENTRY_SIZE).enumerate() {
            let block_or_ebb = read_be_u64(&raw[48..56]).unwrap();
            let is_ebb = i == 0 && block_or_ebb == CHUNK;
            let mut header_hash = [0u8; 32];
            header_hash.copy_from_slice(&raw[16..48]);
            let entry = SecondaryEntry {
                block_offset: read_be_u64(&raw[0..8]).unwrap(),
                header_hash,
                slot: if is_ebb { CHUNK * 21600 } else { block_or_ebb },
                checksum: u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]),
                header_offset: u16::from_be_bytes([raw[8], raw[9]]),
                header_size: u16::from_be_bytes([raw[10], raw[11]]),
                is_ebb,
            };
            ours.extend_from_slice(&entry.encode(CHUNK));
        }

        assert_eq!(ours, secondary, "secondary entry layout differs");
    }

    /// Chunk 0's epoch-0 EBB and its genesis block both store `blockOrEBB = 0`,
    /// and they must still occupy DIFFERENT relative slots (0 and 1).
    ///
    /// This is the one place the union is genuinely ambiguous on disk, and it
    /// is resolved positionally: only a chunk's first entry can be an EBB.
    /// Reading it back must not merge the two — which is what a
    /// `blockOrEBB == chunk_num` test alone does, and it survives a restart
    /// into `reopen_chunk_for_append` where the primary index is rewritten.
    ///
    /// Found by regenerating chunk 0 of a real cardano-node mainnet database:
    /// with the value test alone it was the ONLY chunk of ten that differed.
    #[test]
    fn chunk_zero_ebb_and_genesis_block_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let ebb = Hash32::from_bytes([0xEBu8; 32]);
        let genesis = Hash32::from_bytes([0x01u8; 32]);
        let second = Hash32::from_bytes([0x02u8; 32]);

        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 1000).unwrap();
            // The epoch-0 boundary block carries the real `[0, ebb]` envelope —
            // it is what tells the reopen path this is a boundary block and not
            // the slot-0 block that follows it with the same `blockOrEBB`.
            db.append_block(0, 0, &ebb, &[0x82, 0x00, 0x83], true)
                .unwrap();
            db.append_block(0, 1, &genesis, &[0x82, 0x01, 0x83], false)
                .unwrap();
            db.flush().unwrap();
        }

        let expected = fs::read(dir.path().join("00000.primary")).unwrap();
        // Relative slot 0 = EBB, relative slot 1 = the slot-0 block.
        assert_eq!(read_primary_offset(&expected, 0), 0);
        assert_eq!(read_primary_offset(&expected, 1), 56);
        assert_eq!(read_primary_offset(&expected, 2), 112);

        // Restart and append into the same chunk: the reopen path re-reads the
        // secondary index and rewrites the primary from it.
        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 1000).unwrap();
            db.append_block(5, 2, &second, b"slot5", false).unwrap();
            db.flush().unwrap();
        }

        let after = fs::read(dir.path().join("00000.primary")).unwrap();
        assert_eq!(
            read_primary_offset(&after, 0),
            0,
            "the EBB must stay at relative slot 0"
        );
        assert_eq!(
            read_primary_offset(&after, 1),
            56,
            "the genesis block must stay at relative slot 1, not merged into the EBB"
        );
        assert_eq!(read_primary_offset(&after, 2), 112);
        // Slot 5 → relative slot 6.
        assert_eq!(read_primary_offset(&after, 6), 112);
        assert_eq!(read_primary_offset(&after, 7), 168);

        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 3);
        assert!(db.has_block(&ebb) && db.has_block(&genesis) && db.has_block(&second));
    }

    /// A session that ends without an orderly stop in a chunk leaves it without its
    /// primary index, or with the one of the stop before. If the next session begins with
    /// a later chunk, it writes that index first, for the blocks that the start kept.
    #[test]
    fn the_last_chunk_of_a_killed_session_gets_its_primary_index() {
        use crate::praos_fixtures::{numbered_at, Fixture};
        // Real blocks, which the check of the start reads. Chunks of 10 slots.
        let chain = |slots: &[u32]| {
            let mut chain: Vec<Fixture> = Vec::new();
            for (n, slot) in (1..).zip(slots) {
                let parent = chain.last().map_or(Hash32::ZERO, |b| b.hash);
                chain.push(numbered_at(n, *slot, parent));
            }
            chain
        };
        let open = |dir: &Path| ImmutableDB::open_for_writing(dir, 10).unwrap();
        let append = |db: &mut ImmutableDB, blocks: &[Fixture]| {
            for b in blocks {
                db.append_block(b.slot, b.block_no, &b.hash, &b.cbor, false)
                    .unwrap();
            }
        };
        let index = |dir: &Path, chunk: u64| fs::read(dir.join(format!("{chunk:05}.primary"))).ok();

        /// What the kill leaves of the last chunk's file.
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Tail {
            Whole,
            /// A part of the next block follows, without an index entry.
            PartOfTheNext,
            /// The last block is not all there.
            LastBlockTorn,
        }
        // The slots stored before the kill, how many of them before an orderly stop
        // (0: there was none), the tail, and the slot the next session begins with.
        let cases: [(&[u32], usize, Tail, u32); 10] = [
            (&[3, 6, 9], 0, Tail::Whole, 12),
            (&[3, 6, 9], 2, Tail::Whole, 12),
            (&[3, 6, 9], 0, Tail::PartOfTheNext, 12),
            (&[3, 6, 9], 2, Tail::PartOfTheNext, 12),
            (&[3, 6, 9], 0, Tail::LastBlockTorn, 12),
            (&[3, 6, 9], 3, Tail::LastBlockTorn, 12),
            // Killed after the first block of the last chunk.
            (&[3], 0, Tail::Whole, 12),
            (&[3, 6, 12], 0, Tail::Whole, 22),
            (&[3, 6, 12], 2, Tail::Whole, 22),
            // With a chunk without blocks in between.
            (&[3, 6, 12], 0, Tail::Whole, 35),
        ];
        for (slots, stopped_after, tail, next) in cases {
            let what = format!("{slots:?}, stopped after {stopped_after}, {tail:?}, {next}");
            let dir = tempfile::tempdir().unwrap();
            let stored = chain(slots);
            let last = u64::from(slots[slots.len() - 1] / 10);
            let mut db = open(dir.path());
            append(&mut db, &stored[..stopped_after]);
            if stopped_after > 0 {
                db.flush().unwrap();
            }
            append(&mut db, &stored[stopped_after..]);
            drop(db);
            // An append would have removed it.
            let _ = fs::remove_file(dir.path().join(CLEAN_MARKER));
            let path = dir.path().join(format!("{last:05}.chunk"));
            let mut bytes = fs::read(&path).unwrap();
            match tail {
                Tail::Whole => {}
                Tail::PartOfTheNext => bytes.extend_from_slice(&stored[0].cbor[..100]),
                Tail::LastBlockTorn => bytes.truncate(bytes.len() - 10),
            }
            fs::write(&path, bytes).unwrap();

            let kept = slots.len() - usize::from(tail == Tail::LastBlockTorn);
            let mut slots = slots[..kept].to_vec();
            slots.push(next);
            let rest = chain(&slots);
            // One session that is not interrupted, for comparison.
            let whole = tempfile::tempdir().unwrap();
            append(&mut open(whole.path()), &rest);

            let mut db = open(dir.path());
            assert_eq!(db.total_blocks(), kept as u64, "{what}: control");
            if tail == Tail::Whole {
                let left = index(dir.path(), last);
                assert_ne!(left, index(whole.path(), last), "{what}: control");
            }
            append(&mut db, &rest[kept..]);
            for chunk in 0..u64::from(next / 10) {
                let expected = index(whole.path(), chunk);
                assert!(expected.is_some(), "{what}: control");
                assert!(index(dir.path(), chunk) == expected, "{what}: {chunk}");
            }
        }
    }

    /// The right primary index is not written again, by the first append after a stop.
    #[test]
    fn the_right_primary_index_of_the_last_session_stays_as_it_is() {
        use std::os::unix::fs::MetadataExt;
        for right in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let open = || ImmutableDB::open_for_writing(dir.path(), 10).unwrap();
            let append = |db: &mut ImmutableDB, n: u8| {
                let hash = Hash32::from_bytes([n; 32]);
                db.append_block(n.into(), n.into(), &hash, b"block", false)
                    .unwrap();
            };
            let mut db = open();
            append(&mut db, 3);
            db.flush().unwrap();
            drop(db);
            let path = dir.path().join("00000.primary");
            let whole = fs::read(&path).unwrap();
            if !right {
                fs::write(&path, &whole[..20]).unwrap();
            }
            // Writing it puts another file in its place.
            let file = || fs::metadata(&path).unwrap().ino();
            let before = file();
            append(&mut open(), 12);
            assert_eq!(file() == before, right);
            assert!(fs::read(&path).unwrap() == whole, "right before: {right}");
        }
    }

    /// v2.7.1 and older did not number the chunks by slot. In such a database the numbers
    /// go on from the last one, with empty chunks only where slots have no block: every
    /// block is stored, over restarts with and without an orderly stop, and none is cut by
    /// the check of every block. Each start says once what the database is, and each
    /// session once that it goes on like this. A database with the numbers of the slots
    /// says neither.
    #[test]
    fn a_database_with_old_chunk_numbers_is_continued() {
        use crate::praos_fixtures::{numbered_at, Fixture};
        const NEW: u64 = 10;
        // The slots per chunk that give the old numbers, the slots stored with them, the
        // last number, the slots stored after the upgrade, and the numbers of all chunks
        // with blocks.
        for (what, old, stored, tail, rest, numbers) in [
            (
                "far behind",
                200_000,
                vec![3, 6, 200_003, 200_006],
                1,
                vec![200_008, 200_013, 200_015, 200_041],
                vec![0, 1, 2, 5],
            ),
            (
                "behind",
                100,
                vec![3, 6, 103, 106],
                1,
                vec![108, 113, 115, 141],
                vec![0, 1, 2, 5],
            ),
            (
                "ahead",
                2,
                vec![1, 3, 5],
                2,
                vec![7, 12, 14, 45],
                vec![0, 1, 2, 3, 6],
            ),
            (
                "by slot",
                NEW,
                vec![3, 6, 13],
                1,
                vec![15, 21, 24, 45],
                vec![0, 1, 2, 4],
            ),
        ] {
            for killed in [false, true] {
                let what = format!("{what}, killed {killed}");
                let mut chain: Vec<Fixture> = Vec::new();
                for (n, slot) in (1..).zip(stored.iter().chain(&rest)) {
                    let parent = chain.last().map_or(Hash32::ZERO, |b| b.hash);
                    chain.push(numbered_at(n, *slot, parent));
                }
                let append = |db: &mut ImmutableDB, b: &Fixture| {
                    db.append_block(b.slot, b.block_no, &b.hash, &b.cbor, false)
                        .unwrap_or_else(|e| panic!("{what}, slot {}: {e}", b.slot));
                };
                let dir = tempfile::tempdir().unwrap();
                let mut db = ImmutableDB::open_for_writing(dir.path(), old).unwrap();
                for b in &chain[..stored.len()] {
                    append(&mut db, b);
                }
                db.flush().unwrap();
                drop(db);
                fs::remove_file(dir.path().join(CHUNK_SIZE_MARKER)).unwrap();
                assert!(dir.path().join(format!("{tail:05}.chunk")).exists());
                assert!(!dir.path().join(format!("{:05}.chunk", tail + 1)).exists());

                // A session for each block.
                for (n, b) in chain.iter().enumerate().skip(stored.len()) {
                    let said = said_in(|| {
                        let mut db = ImmutableDB::open_for_writing(dir.path(), NEW).unwrap();
                        assert_eq!(db.total_blocks(), n as u64, "{what}");
                        append(&mut db, b);
                        if !killed {
                            db.flush().unwrap();
                        }
                    });
                    let times = |text| said.iter().filter(|s| s.contains(text)).count();
                    let expected = usize::from(old != NEW);
                    assert_eq!(
                        times("begun by dugite v2.7.1"),
                        expected,
                        "{what}: {said:?}"
                    );
                    assert_eq!(
                        times("go on with the chunk numbers"),
                        expected,
                        "{what}: {said:?}"
                    );
                }
                let _ = fs::remove_file(dir.path().join(CLEAN_MARKER));
                let db = ImmutableDB::open_for_writing(dir.path(), NEW).unwrap();
                assert_eq!(db.total_blocks(), chain.len() as u64, "{what}");
                for b in &chain {
                    assert_eq!(db.get_block(&b.hash).unwrap(), b.cbor, "{what}");
                }
                let found: Vec<u64> = db.chunks.iter().map(|c| c.chunk_num).collect();
                assert_eq!(found, numbers, "{what}");
            }
        }
    }

    /// What is logged at INFO and above while `f` runs.
    fn said_in(f: impl FnOnce()) -> Vec<String> {
        #[derive(Clone, Default)]
        struct Said(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Said {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let said = Said::default();
        let writer = said.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        crate::test_log::keep_callsites_live();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = said.0.lock().unwrap().clone();
        let text = String::from_utf8(bytes).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    /// The start also says it of a database that a later version went on with by slot, so
    /// that its last chunk has the right number.
    #[test]
    fn old_chunk_numbers_below_the_last_chunk_are_named_too() {
        let dir = tempfile::tempdir().unwrap();
        create_test_chunk(dir.path(), 0, &[(b"one", [1; 32], 3)]);
        create_test_chunk(dir.path(), 1, &[(b"two", [2; 32], 103)]);
        create_test_chunk(dir.path(), 11, &[(b"three", [3; 32], 113)]);
        let db = ImmutableDB::open_with_config(dir.path(), &ImmutableConfig::default()).unwrap();
        for (chunks, old) in [(&db.chunks[..], true), (&db.chunks[..1], false)] {
            assert_eq!(first_old_number(chunks, 10).is_some(), old);
        }
    }

    /// Reopening a chunk to append must not record it twice.
    ///
    /// `open()` already has a `ChunkMeta` for the tail; finalizing it later has
    /// to REPLACE that entry. Pushing a second one makes
    /// `get_blocks_in_slot_range` scan the same secondary index twice and
    /// return every block in the chunk twice. Restarting mid-chunk is the
    /// common case — a chunk spans `10 * k` slots — so this is not an edge.
    #[test]
    fn reopening_a_chunk_does_not_duplicate_its_metadata() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
            db.append_block(10, 1, &Hash32::from_bytes([1u8; 32]), b"a", false)
                .unwrap();
            db.flush().unwrap();
        }
        {
            // Restart, append into the SAME chunk, then roll out of it so the
            // chunk is finalized by the roll rather than by flush.
            let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
            db.append_block(20, 2, &Hash32::from_bytes([2u8; 32]), b"b", false)
                .unwrap();
            db.append_block(150, 3, &Hash32::from_bytes([3u8; 32]), b"c", false)
                .unwrap();
            db.flush().unwrap();

            assert_eq!(
                db.chunks.iter().filter(|c| c.chunk_num == 0).count(),
                1,
                "chunk 0 recorded more than once: {:?}",
                db.chunks.iter().map(|c| c.chunk_num).collect::<Vec<_>>()
            );
            // The duplicate's observable effect.
            let blocks = db.get_blocks_in_slot_range(0, 99).unwrap();
            assert_eq!(blocks.len(), 2, "blocks served twice from one chunk");
        }
    }

    /// A skipped chunk range must not appear in `chunks`.
    ///
    /// That vector is binary-searched by `last_slot`; an empty chunk has no
    /// slot range, and a sentinel entry makes the search predicate
    /// non-monotonic, after which `partition_point` may return any boundary.
    #[test]
    fn gap_chunks_are_not_recorded_in_the_slot_ordered_index() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
        db.append_block(10, 1, &Hash32::from_bytes([1u8; 32]), b"a", false)
            .unwrap();
        // Skip chunks 1..=4.
        db.append_block(510, 2, &Hash32::from_bytes([2u8; 32]), b"b", false)
            .unwrap();
        db.flush().unwrap();

        assert_eq!(
            db.chunks.iter().map(|c| c.chunk_num).collect::<Vec<_>>(),
            vec![0, 5],
            "only chunks holding blocks belong in the slot-ordered index"
        );
        assert!(
            db.chunks
                .windows(2)
                .all(|w| w[0].last_slot <= w[1].last_slot),
            "chunks must stay sorted by slot for partition_point to be valid"
        );
        // The gap chunks still exist on disk for consensus to walk through.
        for n in 1..=4u64 {
            assert!(dir.path().join(format!("{n:05}.primary")).exists());
        }
        // And a lookup past the gap still finds the later block.
        assert_eq!(db.get_block_at_or_after_slot(100).unwrap().unwrap().0, 510);
    }

    /// Chunk 0 of a chain with NO Byron era: the slot-0 block is a regular
    /// block, not the epoch-0 EBB, even though both would store `blockOrEBB = 0`.
    ///
    /// preview is exactly this shape. Deciding from the index alone files the
    /// block at relative slot 0 and invents an EBB that cardano-node then sees.
    /// The envelope bytes are the discriminator.
    #[test]
    fn slot_zero_block_without_an_ebb_is_not_read_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let genesis = Hash32::from_bytes([0x11u8; 32]);
        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
            // A Shelley block envelope: `[1, block]`, not `[0, ebb]`.
            db.append_block(0, 1, &genesis, &[0x82, 0x01, 0x83], false)
                .unwrap();
            db.flush().unwrap();
        }
        let before = fs::read(dir.path().join("00000.primary")).unwrap();
        assert_eq!(read_primary_offset(&before, 0), 0, "EBB slot stays empty");
        assert_eq!(read_primary_offset(&before, 1), 0);
        assert_eq!(
            read_primary_offset(&before, 2),
            56,
            "the slot-0 block belongs at relative slot 1"
        );

        // Restart into the same chunk: the reopen path re-derives `is_ebb` and
        // rewrites the primary index from it.
        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
            db.append_block(
                4,
                2,
                &Hash32::from_bytes([0x22u8; 32]),
                &[0x82, 0x01],
                false,
            )
            .unwrap();
            db.flush().unwrap();
        }
        let after = fs::read(dir.path().join("00000.primary")).unwrap();
        assert_eq!(
            read_primary_offset(&after, 1),
            0,
            "no EBB may be invented at relative slot 0"
        );
        assert_eq!(read_primary_offset(&after, 2), 56);
        assert_eq!(read_primary_offset(&after, 5), 56);
        assert_eq!(read_primary_offset(&after, 6), 112);
    }

    /// Reopening a database with a different chunk size is refused.
    ///
    /// `k` is a GENESIS parameter — it is not in `PParams` and no governance
    /// action can change it — so the size is stable for a given network. What
    /// is not stable is dugite's ability to read the genesis file: `Node::new`
    /// falls back to `DEFAULT_SECURITY_PARAM_K` on a load failure and only
    /// warns, which on preview would re-lay the database at 21600 slots per
    /// chunk instead of 4320.
    #[test]
    fn reopening_with_a_different_chunk_size_is_refused() {
        let dir = tempfile::tempdir().unwrap();

        let mut db = ImmutableDB::open_for_writing(dir.path(), 4320).unwrap();
        db.append_block(10, 1, &Hash32::from_bytes([1u8; 32]), b"b1", false)
            .unwrap();
        db.flush().unwrap();
        drop(db);

        // Same size: fine.
        drop(ImmutableDB::open_for_writing(dir.path(), 4320).unwrap());

        // preview's 4320 vs mainnet's 21600 — the exact confusion the Byron
        // genesis fallback can produce.
        let msg = match ImmutableDB::open_for_writing(dir.path(), 21600) {
            Err(e) => format!("{e}"),
            Ok(_) => panic!("a chunk-size change must be refused"),
        };
        assert!(
            msg.contains("4320") && msg.contains("21600"),
            "the error must name both sizes, got: {msg}"
        );

        // The refusal must not have damaged anything.
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 1);
    }

    #[test]
    fn every_block_lands_in_the_chunk_its_slot_maps_to() {
        // THE ImmutableDB INVARIANT, and the reason cardano-node cannot open a
        // dugite-written database:
        //
        //     for chunk NNNNN, every block's slot satisfies
        //         slot / chunkSize == NNNNN
        //
        // cardano-node numbers chunks by a FIXED slot range — the Byron epoch
        // length, held constant across every era — and computes
        // `chunkIndex(slot)` to locate any block. dugite instead names the chunk
        // after the caller's epoch, clamped to `last + 1`, and only ever rolls on
        // `open_for_writing`. So one chunk absorbs everything written between
        // restarts: measured on real databases, 235 MB against cardano-node's
        // uniform ~2 MB, with blocks up to 33 chunk-ranges past where their
        // number says they belong.
        //
        // Consensus then computes an index for the tip's slot, finds no such
        // file, and fails to open:
        //
        //     FsResourceDoesNotExist … immutable/06040.primary
        //
        // This test drives the WRITER rather than inspecting an existing
        // database, so it fails on the defect itself and not on a historical
        // artefact — a DB fixture would also be repaired away by any future
        // reconciliation change.
        const CHUNK_SIZE: u64 = 21600; // mainnet/preprod Byron epoch length
        let dir = tempfile::tempdir().unwrap();
        let mut db = ImmutableDB::open_for_writing(dir.path(), CHUNK_SIZE).unwrap();

        // Blocks spanning three nominal chunk ranges, written in one session —
        // exactly what a node does between restarts.
        let slots = [10u64, 500, CHUNK_SIZE + 7, CHUNK_SIZE * 2 + 3];
        for (i, slot) in slots.iter().enumerate() {
            db.append_block(
                *slot,
                i as u64 + 1,
                &Hash32::from_bytes([i as u8 + 1; 32]),
                b"block",
                false,
            )
            .unwrap();
        }
        db.flush().unwrap();
        drop(db);

        // Read every secondary index back and check the invariant per chunk.
        let mut violations = Vec::new();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("secondary") {
                continue;
            }
            let idx: u64 = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
            let bytes = std::fs::read(&path).unwrap();
            for chunk in bytes.chunks_exact(56) {
                let slot = u64::from_be_bytes(chunk[48..56].try_into().unwrap());
                // An EBB stores the EPOCH NUMBER here, which in Byron equals the
                // chunk index — not a violation. (Skipping this is what made the
                // standalone checker condemn every correct database.)
                if slot == idx {
                    continue;
                }
                if slot / CHUNK_SIZE != idx {
                    violations.push((idx, slot, slot / CHUNK_SIZE));
                }
            }
        }

        assert!(
            violations.is_empty(),
            "blocks landed in the wrong chunk — cardano-node cannot open this DB. \
             (chunk, slot, chunk consensus would look for): {violations:?}"
        );
    }

    /// A block whose slot skips several chunk ranges rolls straight to its own
    /// chunk AND materialises the ranges it jumped over.
    ///
    /// Upstream does the same in `appendBlockImpl` — it starts
    /// `countChunks chunk initialChunk` new chunks, not one — because its
    /// iterator walks chunk numbers one at a time and reads each chunk's
    /// primary index to find the next filled slot. A missing file is not read
    /// as "empty"; it raises `FsResourceDoesNotExist` and aborts the open,
    /// which is the failure originally reported in #1081.
    #[test]
    fn skipped_chunk_ranges_are_materialised_not_left_as_holes() {
        let dir = tempfile::tempdir().unwrap();

        let mut db = ImmutableDB::open_for_writing(dir.path(), 1000).unwrap();
        db.append_block(10, 1, &Hash32::from_bytes([1u8; 32]), b"b1", false)
            .unwrap();
        // Slot 5010 belongs in chunk 5, four chunk ranges beyond chunk 0.
        db.append_block(5010, 2, &Hash32::from_bytes([2u8; 32]), b"b2", false)
            .unwrap();
        db.flush().unwrap();

        // Every chunk from 0 through 5 must have all three files — the empty
        // ones included.
        for n in 0..=5u64 {
            for ext in ["chunk", "secondary", "primary"] {
                let p = dir.path().join(format!("{n:05}.{ext}"));
                assert!(p.exists(), "chunk {n} is missing its .{ext} file");
            }
        }

        // The skipped chunks are genuinely empty, and their primary index is a
        // full-length run of zero offsets rather than a truncated file.
        for n in 1..=4u64 {
            let data = fs::read(dir.path().join(format!("{n:05}.primary"))).unwrap();
            assert_eq!(data.len(), 1 + (1000 + 2) * 4, "chunk {n} primary length");
            assert!(
                data[1..].iter().all(|&b| b == 0),
                "chunk {n} must have all-zero offsets"
            );
            assert_eq!(
                fs::read(dir.path().join(format!("{n:05}.secondary")))
                    .unwrap()
                    .len(),
                0
            );
        }

        // And the blocks are still readable across the gap after a reopen.
        drop(db);
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 2);
        assert_eq!(db.tip_slot(), 5010);
    }

    #[test]
    fn test_primary_index_round_trip() {
        // Write, finalize, reopen → verify all three index files exist
        // and the DB reads correctly.
        let dir = tempfile::tempdir().unwrap();
        let h1 = Hash32::from_bytes([1u8; 32]);
        let h2 = Hash32::from_bytes([2u8; 32]);
        let h3 = Hash32::from_bytes([3u8; 32]);

        {
            let mut db = ImmutableDB::open_for_writing(dir.path(), 1000).unwrap();
            db.append_block(10, 1, &h1, b"block1", false).unwrap();
            db.append_block(20, 2, &h2, b"block2", false).unwrap();
            // Slot 1050 is in chunk 1 — the roll is driven by the slot.
            db.append_block(1050, 3, &h3, b"block3", false).unwrap();
            db.flush().unwrap();
        }

        // Verify all index files exist
        assert!(dir.path().join("00000.chunk").exists());
        assert!(dir.path().join("00000.secondary").exists());
        assert!(dir.path().join("00000.primary").exists());
        assert!(dir.path().join("00001.chunk").exists());
        assert!(dir.path().join("00001.secondary").exists());
        assert!(dir.path().join("00001.primary").exists());

        // Reopen and verify all blocks readable
        let db = ImmutableDB::open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), 3);
        assert_eq!(db.get_block(&h1).unwrap(), b"block1");
        assert_eq!(db.get_block(&h2).unwrap(), b"block2");
        assert_eq!(db.get_block(&h3).unwrap(), b"block3");
    }

    #[test]
    fn test_primary_index_empty_chunk() {
        // An empty chunk should produce a valid primary index with all offsets = 0.
        let dir = tempfile::tempdir().unwrap();

        let mut db = ImmutableDB::open_for_writing(dir.path(), 100).unwrap();
        // Chunk 0 is skipped over entirely by a block in chunk 1, and is
        // materialised as an empty chunk rather than left as a hole.
        db.append_block(150, 1, &Hash32::from_bytes([1u8; 32]), b"b1", false)
            .unwrap();
        db.flush().unwrap();

        let primary_path = dir.path().join("00000.primary");
        assert!(primary_path.exists());

        let data = fs::read(&primary_path).unwrap();
        // 100 regular slots + 1 EBB slot + 1 sentinel + version byte
        assert_eq!(data.len(), 1 + 102 * 4);
        assert_eq!(data[0], 0x01, "Version byte");
        for i in 0..102 {
            assert_eq!(
                read_primary_offset(&data, i),
                0,
                "Empty chunk: all offsets should be 0"
            );
        }
    }

    /// The chunk's first slot is `chunk_num * chunk_size` — derived, never
    /// carried alongside. A block at absolute slot 5100 with chunk size 500
    /// lands in chunk 10 at relative slot 100, hence entry 101.
    #[test]
    fn test_primary_index_nonzero_epoch_start() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_size = 500u64;

        let mut db = ImmutableDB::open_for_writing(dir.path(), chunk_size).unwrap();
        // Blocks at absolute slots 5100, 5200, 5300 → all in chunk 10
        // (5100 / 500 == 10), relative slots 100, 200, 300.
        db.append_block(5100, 1, &Hash32::from_bytes([1u8; 32]), b"b1", false)
            .unwrap();
        db.append_block(5200, 2, &Hash32::from_bytes([2u8; 32]), b"b2", false)
            .unwrap();
        db.append_block(5300, 3, &Hash32::from_bytes([3u8; 32]), b"b3", false)
            .unwrap();
        db.flush().unwrap();

        let data = fs::read(dir.path().join("00010.primary")).unwrap();
        assert_eq!(data[0], 0x01);

        // Relative slot 100 → entry[101]; entry[100] must stay empty.
        assert_eq!(read_primary_offset(&data, 101), 0);
        assert_eq!(read_primary_offset(&data, 102), 56);

        // Relative slot 200 → entry[201]; relative slot 300 → entry[301].
        assert_eq!(read_primary_offset(&data, 202), 112);
        assert_eq!(read_primary_offset(&data, 302), 168);

        // Sentinel = 3 * 56 = 168
        let sentinel_idx = chunk_size as usize + 1;
        assert_eq!(read_primary_offset(&data, sentinel_idx), 168);
    }

    /// Fibonacci offsets must start [1, 2, 3, 5, 8, 13, 21, …] and stop when
    /// offset >= total_chunks OR max_count reached.
    #[test]
    fn fibonacci_chunk_offsets_basic_sequence() {
        assert_eq!(
            fibonacci_chunk_offsets(100, 8),
            vec![1, 2, 3, 5, 8, 13, 21, 34]
        );
        assert_eq!(fibonacci_chunk_offsets(100, 0), Vec::<usize>::new());
        assert_eq!(fibonacci_chunk_offsets(0, 8), Vec::<usize>::new());
    }

    /// Bound check — offsets never reach total_chunks.
    #[test]
    fn fibonacci_chunk_offsets_bounded_by_total_chunks() {
        // 10 chunks: 1,2,3,5,8 — next would be 13 ≥ 10, stop.
        assert_eq!(fibonacci_chunk_offsets(10, 100), vec![1, 2, 3, 5, 8]);
        assert_eq!(fibonacci_chunk_offsets(5, 100), vec![1, 2, 3]);
        assert_eq!(fibonacci_chunk_offsets(2, 100), vec![1]);
        assert_eq!(fibonacci_chunk_offsets(1, 100), Vec::<usize>::new());
    }

    /// max_count cap honoured.
    #[test]
    fn fibonacci_chunk_offsets_max_count_cap() {
        assert_eq!(fibonacci_chunk_offsets(1000, 3), vec![1, 2, 3]);
        assert_eq!(fibonacci_chunk_offsets(1000, 5), vec![1, 2, 3, 5, 8]);
    }

    /// At Haskell's mainnet `k=2160` we expect 18 chunks at the deepest
    /// offset (Fibonacci value just below the k-block window) — the
    /// distribution should give logarithmic-spaced anchors that fit in
    /// `DEEP_HISTORICAL_DEPTH = 8` slots.
    #[test]
    fn fibonacci_chunk_offsets_haskell_parity_for_deep_historical_depth() {
        let offsets = fibonacci_chunk_offsets(5000, 8);
        assert_eq!(offsets, vec![1, 2, 3, 5, 8, 13, 21, 34]);
        // Densest near tip, sparse far from tip — the gap between
        // consecutive offsets grows geometrically.
        for win in offsets.windows(2) {
            assert!(win[1] > win[0]);
        }
    }

    /// The header bounds recorded in the secondary index are those of the whole header, also when
    /// the header or its body is an indefinite-length record (`9f <fields> ff`, or the Praos
    /// `RecD` header `9f ff <body> <sig>`, which ends a structural walk at the `9f ff`).
    #[test]
    fn header_bounds_cover_the_whole_header_in_every_indefinite_form() {
        fn unhex(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        }
        for name in ["shelley", "mary", "alonzo", "babbage", "conway"] {
            let path = format!(
                "{}/../dugite-serialization/tests/test_vectors/{name}.hex",
                env!("CARGO_MANIFEST_DIR")
            );
            let full = unhex(std::fs::read_to_string(path).unwrap().trim());
            let (hs, he) = dugite_serialization::block_header_span(&full).unwrap();
            let header = &full[hs..he];
            assert_eq!(header[0], 0x82);
            let body_len =
                dugite_serialization::haskell_snapshot::cbor_utils::skip_cbor_value(&header[1..])
                    .unwrap();
            let body = &header[1..1 + body_len];
            let sig = &header[1 + body_len..];
            let tpraos = body[0] == 0x8f;
            let fields = &body[1..];
            let (open, close): (&[u8], &[u8]) = if tpraos {
                (&[0x9f], &[0xff])
            } else {
                (&[0x9f, 0xff], &[])
            };
            let indef_body = [&[0x9f][..], fields, &[0xff]].concat();
            let headers = [
                header.to_vec(),
                [&[0x82][..], &indef_body, sig].concat(),
                [open, body, sig, close].concat(),
                [open, &indef_body, sig, close].concat(),
            ];
            for (i, h) in headers.iter().enumerate() {
                let block = [&full[..hs], h, &full[he..]].concat();
                assert_eq!(
                    extract_header_bounds(&block),
                    (hs as u16, h.len() as u16),
                    "{name}/{i}"
                );
            }
        }
    }
}
