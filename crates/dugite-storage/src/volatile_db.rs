//! In-memory volatile block storage with optional write-ahead log.
//!
//! Stores the last k blocks (and any forks) in memory. The optional WAL
//! persists volatile blocks to disk so they survive crashes — on restart
//! the WAL is replayed to rebuild the in-memory state.
//!
//! Use `VolatileDB::new(durability)` for a pure in-memory store or
//! `VolatileDB::open(path, durability)` to enable crash recovery via WAL. The
//! [`Durability`] says how blocks flushed to the ImmutableDB are made durable
//! there before the WAL drops them; it is required, never defaulted.
//!
//! # WAL Format
//!
//! Each entry in the write-ahead log uses the following 88-byte header:
//!
//! ```text
//! magic(4) + slot(8) + block_no(8) + hash(32) + prev_hash(32) + cbor_len(4)
//! = 88 bytes total, followed by cbor_len bytes of block CBOR
//! ```
//!
//! Fields are stored big-endian. Magic is the ASCII bytes `TWAL`.
//!
//! ## Legacy format (56 bytes)
//!
//! An older format without `prev_hash` was used before this version:
//!
//! ```text
//! magic(4) + slot(8) + block_no(8) + hash(32) + cbor_len(4)
//! = 56 bytes total
//! ```
//!
//! On open, legacy entries are detected by checking the byte at offset 56:
//! if bytes `[56..60]` equal the `TWAL` magic (meaning the next entry starts
//! immediately after a 56-byte header), or if the `cbor_len` field encoded at
//! offset 52 would produce a `cbor_end` that aligns with a `TWAL` magic at
//! that position, we treat the file as legacy. A one-time warning is logged
//! and `prev_hash` is set to `Hash32::ZERO` for all legacy entries.

use dugite_consensus::SelectView;
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use crate::leios_db::InHeader;
use crate::stop::{StopCause, StopState};
#[cfg(test)]
use crate::write_failure::fault;
use crate::write_failure::WriteFailure;

mod followers;
mod visible;
pub(crate) use followers::RollState;
pub use followers::{Follower, Followers};
pub use visible::Shown;

/// WAL entry magic bytes: "TWAL"
const WAL_MAGIC: [u8; 4] = *b"TWAL";

/// Size of the v2 WAL entry header (no trailing CRC).
///
/// Layout: magic(4) + slot(8) + block_no(8) + hash(32) + prev_hash(32) + cbor_len(4)
const WAL_HEADER_SIZE: usize = 4 + 8 + 8 + 32 + 32 + 4; // 88 bytes

/// Size of the CRC32 trailer appended after CBOR in v3 entries.
const WAL_CRC_SIZE: usize = 4;

/// Size of the legacy (v1) WAL entry header, which lacked prev_hash.
///
/// Layout: magic(4) + slot(8) + block_no(8) + hash(32) + cbor_len(4)
const WAL_HEADER_SIZE_LEGACY: usize = 4 + 8 + 8 + 32 + 4; // 56 bytes

/// WAL file name within the volatile directory.
const WAL_FILENAME: &str = "volatile-wal.bin";

/// Reclaimable-garbage slack tolerated in the WAL before a preemptive compact
/// is triggered, measured ABOVE the live-set floor recorded at the last
/// compaction (see `wal_size_floor`).
///
/// This is NOT an absolute size cap.  `compact_wal()` rewrites the WAL to
/// contain exactly the current in-memory volatile blocks, so the WAL can never
/// shrink below the serialized live set.  With a large volatile retention
/// (`DUGITE_VOLATILE_RETAIN`, k blocks by default) that live set can itself
/// exceed any fixed cap as block sizes grow — e.g. ~10 000 deep-Byron blocks
/// serialize to >400 MiB.  An absolute `WAL > cap` trigger would then fire on
/// EVERY append (compaction rewrites to ~live-set size, still > cap, so the
/// next block recompacts the whole WAL) — observed as a sync collapse to
/// ~2 blk/s at 99 % CPU once the WAL crossed 400 MiB mid-Byron.
///
/// Instead we compact only once the WAL has accumulated this much reclaimable
/// garbage beyond the live-set floor, which bounds compaction to O(1) amortised
/// (one rewrite per `WAL_COMPACTION_SLACK_BYTES` of appends) and the WAL to
/// `floor + slack`.  This still guards the G4 unbounded-growth attack: a peer
/// serving blocks that stay just below the k-depth flush threshold accumulates
/// garbage that is reclaimed every slack window.
///
/// Over a larger live set the slack is the size of that set. Otherwise the log of a
/// large backlog that is being copied to the ImmutableDB would be rewritten after
/// every 400 MiB of it, each time with all that is left. This way a rewrite leaves
/// at most half of the log, so all of them together write no more than its size. Only
/// the first rewrite after a start, when no floor is known, can leave more.
const WAL_COMPACTION_SLACK_BYTES: u64 = 400 * 1024 * 1024; // 400 MiB

/// Manages the write-ahead log file for crash recovery.
struct WalWriter {
    /// Written without a buffer: one that still holds a refused entry would write
    /// it when it is dropped.
    file: File,
    path: PathBuf,
    /// The size of the file up to the end of its last whole entry.
    len: u64,
    /// A part of an entry is left after `len`, because it could not be cut off.
    torn: bool,
    /// When `true` (default), every `append()` calls `sync_data()` so each
    /// block is durable before the call returns.  When `false`, the buffered
    /// bytes are still flushed to the OS but `sync_data()` is skipped — used
    /// during catch-up sync where blocks below the volatile k-window are
    /// re-fetchable from peers if the node crashes.  Pair with a periodic
    /// `sync_data()` (every few seconds) to bound the loss window.
    sync_per_write: bool,
    /// While `true`, `rewrite` and `truncate` refuse. Set when blocks were
    /// removed from the volatile store because they were copied to the
    /// ImmutableDB: the WAL still holds them, and a rewrite would drop the only
    /// durable copy before the ImmutableDB has synced them. Cleared by
    /// the ImmutableDB sync in `refuse_while_flush_unsynced`.
    durability_hold: bool,
}

/// How a [`VolatileDB`] makes the blocks flushed out of it durable in the
/// ImmutableDB before its WAL drops them.
///
/// Required at construction, so no code path can forget it: the WAL entry of a
/// flushed block is the only durable copy until the ImmutableDB has synced it
/// (it holds appended blocks in a write buffer).
#[derive(Clone)]
pub enum Durability {
    /// There is no ImmutableDB to sync (tools, read-only opens, recovery
    /// paths). Any rewrite that would drop a block marked as flushed REFUSES,
    /// because it cannot be made durable.
    NoImmutableStore,
    /// Sync this ImmutableDB before any rewrite drops flushed blocks.
    Store(crate::immutable_db::DurabilityHandle),
}

/// The error a held WAL returns instead of rewriting or truncating.
fn durability_hold_error() -> io::Error {
    io::Error::other(
        "WAL rewrite refused: blocks flushed to the ImmutableDB are not yet durable there",
    )
}

impl WalWriter {
    /// Open or create a WAL file at the given path in append mode.
    fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(WalWriter {
            len: file.metadata()?.len(),
            torn: false,
            file,
            path: path.to_path_buf(),
            sync_per_write: true,
            durability_hold: false,
        })
    }

    /// Force an `fsync` of the WAL file regardless of `sync_per_write`.
    ///
    /// Used by the periodic background sync task to bound the loss window
    /// when `sync_per_write` is `false`, and on transitions back to at-tip
    /// operation to make all buffered blocks durable before the WAL switches
    /// back to per-write fsync.
    fn force_sync(&mut self) -> io::Result<()> {
        #[cfg(test)]
        fault::point(fault::Step::Sync)?;
        self.file.sync_data()
    }

    /// Append a WAL entry and sync to disk.
    ///
    /// Writes the 88-byte header followed by the block CBOR and a 4-byte
    /// CRC32 trailer, then issues a `sync_data()` to guarantee the entry is
    /// durable before the caller proceeds.
    ///
    /// When it fails, what was written of the entry is cut off again: replay
    /// stops at a broken entry. Cutting needs no space, so it works on a full
    /// disk.
    ///
    /// The CRC32 covers the entire entry (header + CBOR) and is used during
    /// replay to detect partial or corrupted writes that passed the magic
    /// and length checks but have damaged payload data.
    fn append(
        &mut self,
        slot: u64,
        block_no: u64,
        hash: &Hash32,
        prev_hash: &Hash32,
        cbor: &[u8],
    ) -> io::Result<()> {
        let mut entry = Vec::with_capacity(WAL_HEADER_SIZE + cbor.len() + WAL_CRC_SIZE);
        write_entry(&mut entry, slot, block_no, hash, prev_hash, cbor)?;
        if let Err(e) = self.write_durably(&entry) {
            if let Err(cut) = self.cut_to_last_entry() {
                warn!(error = %cut, "WAL: the unfinished entry cannot be cut off");
                self.torn = true;
            }
            return Err(e);
        }
        self.len += entry.len() as u64;
        Ok(())
    }

    fn write_durably(&mut self, entry: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if let Err(e) = fault::point(fault::Step::Append) {
            self.file.write_all(&entry[..entry.len() / 2])?;
            return Err(e);
        }
        self.file.write_all(entry)?;
        #[cfg(test)]
        fault::point(fault::Step::AppendSync)?;
        if self.sync_per_write {
            self.file.sync_data()?;
        }
        Ok(())
    }

    fn cut_to_last_entry(&self) -> io::Result<()> {
        #[cfg(test)]
        fault::point(fault::Step::Cut)?;
        self.file.set_len(self.len)
    }

    /// Truncate the WAL file to zero bytes.
    fn truncate(&mut self) -> io::Result<()> {
        if self.durability_hold {
            return Err(durability_hold_error());
        }
        #[cfg(test)]
        fault::point(fault::Step::Truncate)?;
        // Re-open the file in truncate mode
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        file.sync_data()?;
        // Re-open in append mode
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.file = file;
        self.len = 0;
        Ok(())
    }

    /// Rewrite the WAL with only the given blocks (used after flush or rollback).
    ///
    /// Writes to a temporary file and renames atomically so that a crash
    /// during rewrite cannot leave the WAL in a partially-written state.
    fn rewrite(&mut self, blocks: &HashMap<Hash32, VolatileBlock>) -> io::Result<()> {
        if self.durability_hold {
            return Err(durability_hold_error());
        }
        #[cfg(test)]
        crate::immutable_db::test_events::record("wal_rewrite");
        // Write to a temp file, then rename for atomicity
        let tmp_path = self.path.with_extension("tmp");
        {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::new(file);
            #[cfg(test)]
            fault::point(fault::Step::Rewrite)?;
            for (hash, b) in blocks {
                write_entry(&mut writer, b.slot, b.block_no, hash, &b.prev_hash, &b.cbor)?;
            }
            writer.flush()?;
            writer.get_ref().sync_data()?;
        }
        fs::rename(&tmp_path, &self.path)?;
        // Re-open in append mode first: whatever fails next, appends must not go to
        // the replaced file.
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.len = file.metadata()?.len();
        self.file = file;
        // Fsync the parent directory to ensure the rename is durable.
        // Without this, a crash could leave the directory entry pointing
        // at the old file.
        if let Some(parent) = self.path.parent() {
            crate::immutable_db::sync_dir(parent)?;
        }
        Ok(())
    }
}

/// Write one WAL entry: the header, the block and the CRC32 of both.
fn write_entry(
    out: &mut impl Write,
    slot: u64,
    block_no: u64,
    hash: &Hash32,
    prev_hash: &Hash32,
    cbor: &[u8],
) -> io::Result<()> {
    // Cardano blocks are well under 4 GiB, but guard against accidental
    // silent truncation if the invariant is ever violated.
    let cbor_len = u32::try_from(cbor.len()).map_err(|_| {
        io::Error::other(format!(
            "WAL entry too large: {} bytes exceeds u32::MAX",
            cbor.len()
        ))
    })?;
    let mut header = [0u8; WAL_HEADER_SIZE];
    header[0..4].copy_from_slice(&WAL_MAGIC);
    header[4..12].copy_from_slice(&slot.to_be_bytes());
    header[12..20].copy_from_slice(&block_no.to_be_bytes());
    header[20..52].copy_from_slice(hash.as_bytes());
    header[52..84].copy_from_slice(prev_hash.as_bytes());
    header[84..88].copy_from_slice(&cbor_len.to_be_bytes());

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&header);
    hasher.update(cbor);

    out.write_all(&header)?;
    out.write_all(cbor)?;
    out.write_all(&hasher.finalize().to_be_bytes())
}

/// Parsed WAL entry for replay.
struct WalEntry {
    slot: u64,
    block_no: u64,
    hash: Hash32,
    /// The hash of the parent block. Set to `Hash32::ZERO` when recovered
    /// from a legacy 56-byte WAL entry that predates this field — in which case
    /// `prev_hash_known` is false and the value means "unknown", NOT genesis.
    prev_hash: Hash32,
    /// Whether `prev_hash` is the block's real parent.
    ///
    /// False only for legacy 56-byte WAL entries, which carried no parent field.
    /// This distinction is load-bearing: `Hash32::ZERO` is ALSO dugite's canonical
    /// Origin parent, so without it "recovered from a legacy entry" and "roots at
    /// genesis" are indistinguishable — see `switch_chain`'s genesis arm.
    prev_hash_known: bool,
    cbor: Vec<u8>,
}

/// Detect whether a WAL file uses the legacy 56-byte header format.
///
/// Strategy: scan forward from the start treating the data as 56-byte
/// headers. If, after consuming `WAL_HEADER_SIZE_LEGACY` bytes plus the
/// CBOR payload, we land on another `TWAL` magic (or EOF), the file is
/// legacy. If the scan fails to align (i.e. the implied cbor_len for a
/// 56-byte header would produce a position that does NOT start with `TWAL`
/// and is not EOF), we conclude the file is the new 88-byte format.
///
/// An empty file returns `false` (new format, no-op either way).
fn detect_legacy_format(data: &[u8]) -> bool {
    if data.len() < WAL_HEADER_SIZE_LEGACY {
        // Too short to contain even one legacy entry; treat as new.
        return false;
    }

    // The first 4 bytes must be TWAL for either format.
    if data[..4] != WAL_MAGIC {
        return false;
    }

    // Read cbor_len from the legacy header position (offset 52).
    let cbor_len = u32::from_be_bytes(data[52..56].try_into().unwrap()) as usize;

    // Where would the next entry begin under the 56-byte assumption?
    let next_pos = WAL_HEADER_SIZE_LEGACY + cbor_len;

    if next_pos > data.len() {
        // Not enough data — could be a truncated write in either format.
        // Default to new format; the truncated header will be discarded by
        // the normal replay loop regardless.
        return false;
    }

    if next_pos == data.len() {
        // Exactly one entry that consumes the entire file — ambiguous.
        // Check whether the u32 at offset 84 (new-format cbor_len) would
        // also land at EOF. If both land at EOF the entry is ambiguous but
        // since the file is too short to confirm a 88-byte header we
        // conservatively return false (new format).
        if data.len() < WAL_HEADER_SIZE {
            return true; // Can't fit 88-byte header; must be legacy.
        }
        return false;
    }

    // There is data beyond the first entry. Under legacy assumption the next
    // entry must begin with TWAL.
    if next_pos + 4 <= data.len() && data[next_pos..next_pos + 4] == WAL_MAGIC {
        return true;
    }

    // The next position does not start with TWAL under the legacy assumption.
    // Check if it does under the new-format assumption (v2 or v3).
    if data.len() >= WAL_HEADER_SIZE {
        let new_cbor_len = u32::from_be_bytes(data[84..88].try_into().unwrap()) as usize;
        // v2: header + cbor (no CRC)
        let new_next_v2 = WAL_HEADER_SIZE + new_cbor_len;
        if new_next_v2 <= data.len()
            && (new_next_v2 == data.len()
                || (new_next_v2 + 4 <= data.len()
                    && data[new_next_v2..new_next_v2 + 4] == WAL_MAGIC))
        {
            return false; // v2 format aligns correctly.
        }
        // v3: header + cbor + CRC trailer
        let new_next_v3 = WAL_HEADER_SIZE + new_cbor_len + WAL_CRC_SIZE;
        if new_next_v3 <= data.len()
            && (new_next_v3 == data.len()
                || (new_next_v3 + 4 <= data.len()
                    && data[new_next_v3..new_next_v3 + 4] == WAL_MAGIC))
        {
            return false; // v3 format aligns correctly.
        }
    }

    // Neither format aligns cleanly on the first entry. Fall back to
    // checking the magic at offset 56: if it looks like the old
    // cbor_len field was zero the entry ends at byte 56 exactly, and
    // byte 56 starts with TWAL → legacy.
    false
}

/// Detect whether a WAL file uses the v3 format (with CRC32 trailers).
///
/// Strategy: parse the first entry using 88-byte headers, then check if
/// the 4 bytes after the CBOR contain a valid CRC32 of (header + cbor).
/// Legacy (56-byte) files are never v3.
fn detect_crc_format(data: &[u8]) -> bool {
    if data.len() < WAL_HEADER_SIZE {
        return false;
    }
    if data[..4] != WAL_MAGIC {
        return false;
    }
    let cbor_len = u32::from_be_bytes(data[84..88].try_into().unwrap()) as usize;
    let cbor_end = WAL_HEADER_SIZE + cbor_len;
    if cbor_end + WAL_CRC_SIZE > data.len() {
        return false;
    }
    let stored_crc =
        u32::from_be_bytes(data[cbor_end..cbor_end + WAL_CRC_SIZE].try_into().unwrap());
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&data[..cbor_end]);
    if stored_crc == hasher.finalize() {
        return true;
    }
    // A damaged first entry must not switch the check off for the whole file: it
    // has a trailer if the next entry, or the end, comes after one.
    let rest = &data[cbor_end..];
    !rest.starts_with(&WAL_MAGIC)
        && (rest.len() == WAL_CRC_SIZE || rest[WAL_CRC_SIZE..].starts_with(&WAL_MAGIC))
}

/// Where the log stops being readable.
#[derive(Debug, PartialEq, Eq)]
struct WalDamage {
    pos: usize,
    reason: &'static str,
    /// Blocks that are lost with it: the damaged entry and those after it.
    blocks: usize,
    /// Only the last entry is cut off, as a kill during the write leaves it.
    unfinished_write: bool,
}

impl WalDamage {
    fn new(data: &[u8], pos: usize, reason: &'static str, cut_off: bool) -> Self {
        let after = data[pos..]
            .windows(WAL_MAGIC.len())
            .skip(1)
            .filter(|w| **w == WAL_MAGIC)
            .count();
        Self {
            pos,
            reason,
            blocks: after + 1,
            unfinished_write: cut_off && after == 0,
        }
    }
}

/// Replay WAL entries from the given file path.
///
/// Validates magic bytes for each entry and stops on corrupted/truncated
/// data. Automatically detects legacy 56-byte format and v3 CRC format,
/// logging a one-time warning when upgrading from legacy.
fn replay_wal(path: &Path) -> io::Result<(Vec<WalEntry>, Option<WalDamage>)> {
    let mut entries = Vec::new();

    let data = match fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((entries, None)),
        Err(e) => return Err(e),
    };

    if data.is_empty() {
        return Ok((entries, None));
    }

    let legacy = detect_legacy_format(&data);
    if legacy {
        warn!(
            "WAL: detected legacy 56-byte format (pre-prev_hash). \
             Entries will be recovered with prev_hash=ZERO. \
             The WAL will be upgraded to 88-byte format on the next rewrite."
        );
    }

    // Detect v3 CRC format (only applicable to non-legacy files).
    let has_crc = !legacy && detect_crc_format(&data);

    let header_size = if legacy {
        WAL_HEADER_SIZE_LEGACY
    } else {
        WAL_HEADER_SIZE
    };

    let mut pos = 0;
    let mut damage = None;
    while pos < data.len() {
        // Check if we have enough bytes for the header
        if pos + header_size > data.len() {
            // Bytes that are not the start of an entry are no unfinished write.
            let n = (data.len() - pos).min(WAL_MAGIC.len());
            let begun = data[pos..pos + n] == WAL_MAGIC[..n];
            damage = Some(WalDamage::new(&data, pos, "its header is cut off", begun));
            break;
        }

        // Validate magic
        if data[pos..pos + 4] != WAL_MAGIC {
            damage = Some(WalDamage::new(
                &data,
                pos,
                "it does not start as one",
                false,
            ));
            break;
        }

        let slot = u64::from_be_bytes(data[pos + 4..pos + 12].try_into().unwrap());
        let block_no = u64::from_be_bytes(data[pos + 12..pos + 20].try_into().unwrap());
        let mut hash_bytes = [0u8; 32];
        hash_bytes.copy_from_slice(&data[pos + 20..pos + 52]);

        let (prev_hash, cbor_len) = if legacy {
            // Legacy layout: cbor_len at offset 52, no prev_hash field. ZERO here is a
            // PLACEHOLDER for an unknown parent, not a claim of genesis-rootedness.
            let cl = u32::from_be_bytes(data[pos + 52..pos + 56].try_into().unwrap()) as usize;
            (Hash32::ZERO, cl)
        } else {
            // New layout: prev_hash at offset 52, cbor_len at offset 84.
            let mut prev_bytes = [0u8; 32];
            prev_bytes.copy_from_slice(&data[pos + 52..pos + 84]);
            let cl = u32::from_be_bytes(data[pos + 84..pos + 88].try_into().unwrap()) as usize;
            (Hash32::from_bytes(prev_bytes), cl)
        };

        let cbor_start = pos + header_size;
        let cbor_end = cbor_start + cbor_len;

        // Check if we have enough bytes for the CBOR data
        if cbor_end > data.len() {
            damage = Some(WalDamage::new(&data, pos, "its block is cut off", true));
            break;
        }

        // For v3 (CRC) format, validate the trailing CRC32 checksum.
        if has_crc {
            if cbor_end + WAL_CRC_SIZE > data.len() {
                damage = Some(WalDamage::new(&data, pos, "its CRC32 is cut off", true));
                break;
            }
            let stored_crc =
                u32::from_be_bytes(data[cbor_end..cbor_end + WAL_CRC_SIZE].try_into().unwrap());
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(&data[pos..cbor_end]);
            let computed_crc = hasher.finalize();
            if stored_crc != computed_crc {
                damage = Some(WalDamage::new(&data, pos, "it fails its CRC32", false));
                break;
            }
            pos = cbor_end + WAL_CRC_SIZE;
        } else {
            pos = cbor_end;
        }

        crate::progress::mark();
        entries.push(WalEntry {
            slot,
            block_no,
            hash: Hash32::from_bytes(hash_bytes),
            prev_hash,
            prev_hash_known: !legacy,
            cbor: data[cbor_start..cbor_end].to_vec(),
        });
    }

    Ok((entries, damage))
}

/// The blocks [`VolatileDB::prune_unreachable_from`] found that do not descend
/// from the anchor (the immutable tip), split by their slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnreachablePrune {
    /// At or below the anchor's slot, REMOVED: already immutable, or forks that
    /// can never be adopted.
    pub at_or_below_anchor: usize,
    /// Above the anchor's slot, KEPT: not connected to the immutable tip, so no
    /// candidate for the selection.
    pub above_anchor: usize,
}

impl UnreachablePrune {
    /// How many blocks do not descend from the anchor.
    pub fn total(&self) -> usize {
        self.at_or_below_anchor + self.above_anchor
    }
}

/// The point every selected chain starts after: the ImmutableDB's tip, or genesis
/// while that is empty. Only blocks that descend from it are candidates
/// (`initialChainSelection`: `Paths.maximalCandidates succsOf limit
/// (AF.anchorToPoint i)` with `i` from `ImmutableDB.getTipAnchor`, `ChainSel.hs`
/// L155-160, L206 in ouroboros-consensus 5.5.0.0). Any other block stays stored
/// until it is garbage-collected by slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionAnchor {
    /// Not known: a chain may start at any block whose parent is not stored. While
    /// the log is replayed, and in a VolatileDB without a ChainDB.
    AnyRoot,
    Genesis,
    ImmutableTip(Hash32),
}

/// A block stored in the volatile DB.
#[derive(Debug, Clone)]
pub struct VolatileBlock {
    pub slot: u64,
    pub block_no: u64,
    pub prev_hash: Hash32,
    pub cbor: Vec<u8>,
    pub(crate) leios: InHeader,
}

/// How long after a copy to the ImmutableDB the blocks before it are deleted:
/// Haskell's `gcDelay`.
const GC_DELAY: Duration = Duration::from_secs(60);
/// Copies within this time share one garbage collection: Haskell's `gcInterval`.
const GC_INTERVAL: Duration = Duration::from_secs(10);

/// Plan for switching from one chain to another in the VolatileDB.
///
/// Computed by `switch_chain()` — describes which blocks to roll back and
/// which to apply when atomically swapping the selected chain.
///
/// Matches the `ChainDiff` structure in Haskell `ouroboros-consensus`
/// (`Storage/ChainDB/Impl/Paths.hs`). The anchor in Haskell's `AnchoredFragment`
/// carries `(SlotNo, HeaderHash, BlockNo)` — we mirror that by carrying the
/// intersection slot alongside the hash, so the ledger rollback target is a
/// full `Point` without needing a second lookup.
#[derive(Debug, Clone)]
pub struct SwitchPlan {
    /// The common ancestor of the old and new chains.
    pub intersection: Hash32,
    /// Slot of the intersection block. Required so callers can construct a
    /// `Point::Specific(slot, hash)` for ledger rollback without a second
    /// lookup that could race with further chain mutations.
    pub intersection_slot: u64,
    /// Blocks to roll back from the old chain (most-recent first).
    pub rollback: Vec<Hash32>,
    /// Blocks to apply from the new chain (oldest first).
    pub apply: Vec<Hash32>,
}

/// In-memory store for recent (volatile) blocks.
///
/// Stores blocks from all forks — blocks are never deleted on rollback.
/// The `selected_chain` tracks which chain is currently active. Fork
/// switching updates `selected_chain` without removing the old chain's
/// blocks. Blocks of every fork are deleted by slot, once the ImmutableDB has
/// passed them (see [`Self::collect_garbage`]).
///
/// This matches Haskell cardano-node's VolatileDB architecture where
/// blocks from all forks coexist and chain selection is tracked separately.
pub struct VolatileDB {
    /// All blocks from all forks, indexed by hash.
    blocks: HashMap<Hash32, VolatileBlock>,
    /// Slot-based index for all blocks (all forks).
    slot_index: BTreeMap<u64, Vec<Hash32>>,
    /// Block-number index for the SELECTED chain only.
    block_no_index: BTreeMap<u64, Hash32>,
    /// Successor relationships for all blocks (all forks).
    ///
    /// Maps each block hash to the set of its immediate successors (children).
    /// Using HashSet rather than Vec prevents duplicate entries and provides
    /// O(1) membership tests needed for fork enumeration.
    successors: HashMap<Hash32, HashSet<Hash32>>,
    /// Leaf blocks: every block hash with no successors (children).
    ///
    /// Maintained incrementally on every insert/remove so `get_all_fork_tips`
    /// can enumerate competing-fork tips in O(leaves) — almost always O(1)
    /// during bulk sync (one leaf: the chain tip) — instead of scanning all
    /// volatile blocks and building a full `selected_chain` membership set on
    /// every block add.  A fork tip is exactly a leaf that is not the
    /// selected-chain tip (the selected tip is the only on-chain leaf).
    /// Invariant: `leaves == { h ∈ blocks : successors[h] is empty/absent }`,
    /// verified by `debug_assert` in `get_all_fork_tips` and a proptest.
    leaves: HashSet<Hash32>,
    /// Blocks whose recorded `prev_hash` is a PLACEHOLDER, not their real parent.
    ///
    /// Populated only by legacy 56-byte WAL entries, which predate the parent field
    /// and are recovered with `Hash32::ZERO`. That value is ALSO dugite's canonical
    /// Origin parent, so without this set "recovered from a legacy entry" and "roots
    /// at genesis" are the same bit pattern — and `switch_chain`'s genesis arm would
    /// authorise a full-volatile rollback for a fork that does not root at genesis.
    /// Empty on any database written by this version.
    unknown_prev: HashSet<Hash32>,
    /// Parent hashes, besides `Hash32::ZERO`, that mean "this block follows
    /// genesis": a Byron chain's first block (the epoch-0 EBB) carries the BYRON
    /// GENESIS HASH as its `prev_hash`. Haskell maps that to `GenesisHash`
    /// (`byronHeaderPrevHash`: `fromByronPrevHash`, `Byron/Ledger/Block.hs`
    /// L241-246, where the abstract header has no previous block); a Shelley-only
    /// chain's null prev hash reads as `ZERO`. Set once at open from the node's
    /// configuration; see [`Self::is_genesis_parent`].
    genesis_parents: Vec<Hash32>,
    /// Where a selection starts, see [`SelectionAnchor`].
    anchor: SelectionAnchor,
    /// Tip of the selected chain: (slot, hash, block_no).
    tip: Option<(u64, Hash32, u64)>,
    wal: Option<WalWriter>,
    /// WAL byte size immediately after the most recent `compact_wal()` — the
    /// irreducible serialized live-set size, below which compaction cannot
    /// shrink the WAL.  A new compaction is triggered only once the WAL grows
    /// past `wal_size_floor + WAL_COMPACTION_SLACK_BYTES`, so compaction can
    /// never run on every append even when the live set exceeds a fixed cap.
    /// 0 until the first compaction.
    wal_size_floor: u64,
    /// Reclaimable slack tolerated above `wal_size_floor` before an append
    /// compacts the WAL. [`WAL_COMPACTION_SLACK_BYTES`] unless a test lowers it.
    wal_compaction_slack: u64,
    /// How flushed blocks are made durable before the WAL drops them.
    durability: Durability,
    /// Currently-selected chain fragment, ordered oldest to newest. Blocks leave it at
    /// both ends: at the front when they are copied to the ImmutableDB.
    selected_chain: VecDeque<Hash32>,
    /// The chain that the ledger has validated, oldest first, see [`visible`]. Not saved.
    visible_chain: VecDeque<Hash32>,
    /// What the visible chain comes after: the ImmutableDB's tip, or the origin.
    visible_anchor: Point,
    /// Who follows the visible chain.
    followers: Followers,
    /// How often a removal has looked at every block of `selected_chain`.
    #[cfg(test)]
    chain_scans: usize,
    /// Garbage collections to come, oldest first: when each is due, and the slot
    /// of the ImmutableDB tip when it was scheduled.
    gc_schedule: VecDeque<(Instant, u64)>,
    /// What the chain order reads from each block, for the blocks stored through
    /// `add_block_with_view`. In memory only: after a restart a view is decoded
    /// again from the stored bytes, whose envelope holds the era.
    views: HashMap<Hash32, SelectView>,
    /// Whether anything may still be written; the ChainDB's own.
    stop: StopState,
}

impl VolatileDB {
    /// Create a new in-memory-only VolatileDB (no WAL, no crash recovery).
    pub fn new(durability: Durability) -> Self {
        VolatileDB {
            blocks: HashMap::new(),
            slot_index: BTreeMap::new(),
            block_no_index: BTreeMap::new(),
            successors: HashMap::new(),
            leaves: HashSet::new(),
            unknown_prev: HashSet::new(),
            genesis_parents: Vec::new(),
            anchor: SelectionAnchor::AnyRoot,
            tip: None,
            wal: None,
            wal_size_floor: 0,
            wal_compaction_slack: WAL_COMPACTION_SLACK_BYTES,
            durability,
            selected_chain: VecDeque::new(),
            visible_chain: VecDeque::new(),
            visible_anchor: Point::Origin,
            followers: Followers::default(),
            #[cfg(test)]
            chain_scans: 0,
            gc_schedule: VecDeque::new(),
            views: HashMap::new(),
            stop: StopState::new(),
        }
    }

    /// Open a VolatileDB with WAL-based crash recovery.
    ///
    /// Opens/creates the WAL file at `path/volatile-wal.bin` and replays
    /// any existing entries to rebuild the in-memory state. Legacy 56-byte
    /// WAL files are automatically detected and replayed with
    /// `prev_hash = Hash32::ZERO`; the successors map will be repopulated
    /// correctly as new blocks arrive.
    pub fn open(path: &Path, durability: Durability) -> io::Result<Self> {
        fs::create_dir_all(path)?;
        let wal_path = path.join(WAL_FILENAME);

        // Replay existing WAL entries
        let (entries, damage) = replay_wal(&wal_path)?;
        let replayed = entries.len();

        let mut db = VolatileDB {
            blocks: HashMap::new(),
            slot_index: BTreeMap::new(),
            block_no_index: BTreeMap::new(),
            successors: HashMap::new(),
            leaves: HashSet::new(),
            unknown_prev: HashSet::new(),
            genesis_parents: Vec::new(),
            anchor: SelectionAnchor::AnyRoot,
            tip: None,
            wal: None,
            wal_size_floor: 0,
            wal_compaction_slack: WAL_COMPACTION_SLACK_BYTES,
            durability,
            selected_chain: VecDeque::new(),
            visible_chain: VecDeque::new(),
            visible_anchor: Point::Origin,
            followers: Followers::default(),
            #[cfg(test)]
            chain_scans: 0,
            gc_schedule: VecDeque::new(),
            views: HashMap::new(),
            stop: StopState::new(),
        };

        // Rebuild in-memory state from WAL, using the recovered prev_hash.
        // For legacy entries prev_hash is Hash32::ZERO; the successors map
        // will still be consistent with itself (all point to ZERO parent)
        // and will be corrected over time as blocks are re-added via
        // normal sync after the first node startup post-upgrade.
        //
        // Those entries are ALSO recorded in `unknown_prev`, because ZERO is
        // indistinguishable from a genuine genesis parent and `switch_chain`'s
        // genesis arm must not treat "we do not know the parent" as "roots at
        // genesis".
        for entry in entries {
            if !entry.prev_hash_known {
                db.unknown_prev.insert(entry.hash);
            }
            // WAL replay: extension gating does not apply here —
            // `rebuild_selected_chain` below re-derives the selection, and
            // the genesis-mode startup k-cap is applied by the node after
            // open (Haskell `maximalCandidates` k-limit analogue).
            let _ = db.insert_block_internal(
                entry.hash,
                entry.slot,
                entry.block_no,
                entry.prev_hash,
                entry.cbor,
                true,
            );
        }

        // Rebuild selected chain from replayed blocks
        if !db.blocks.is_empty() {
            db.rebuild_selected_chain();
        }

        // Open WAL writer for new entries
        let mut wal = WalWriter::open(&wal_path)?;
        if let Some(damage) = damage {
            // Entries appended after the damage would never be read again. Haskell
            // truncates the file there too (`VolatileDB/Impl/State.hs`
            // `truncateError`).
            wal.rewrite(&db.blocks)?;
            if damage.unfinished_write {
                info!(
                    blocks_kept = db.blocks.len(),
                    "VolatileDB: removed the last block of the log, whose write was not finished"
                );
            } else {
                warn!(
                    blocks_removed = damage.blocks,
                    blocks_kept = db.blocks.len(),
                    at_byte = damage.pos,
                    reason = damage.reason,
                    "VolatileDB: an entry of the log is damaged. It and every block after it are \
                     removed. They are fetched from peers again, except a block forged here that \
                     no peer has"
                );
            }
        }
        db.wal = Some(wal);

        if replayed > 0 {
            debug!(
                replayed,
                selected_chain_len = db.selected_chain.len(),
                "VolatileDB: replayed WAL entries, rebuilt selected chain"
            );
        }

        Ok(db)
    }

    /// Control whether every WAL append issues an `fsync` (`sync_data`).
    ///
    /// When `true` (default), each block write is durable before the call
    /// returns — the safe behaviour for at-tip operation.  When `false`, the
    /// bytes are still flushed to the OS page cache but the per-block
    /// `sync_data()` is skipped — used during catch-up sync where blocks
    /// below the k-depth window are speculative and can be re-fetched from
    /// peers if the node crashes.  A separate periodic `sync_wal()` call
    /// must be used to bound the loss window in that mode.
    ///
    /// No-op when the WAL is not open (e.g. ephemeral in-memory VolatileDB).
    pub fn set_wal_sync_per_write(&mut self, sync: bool) {
        if let Some(ref mut wal) = self.wal {
            wal.sync_per_write = sync;
        }
    }

    /// Force an `fsync` of the WAL, flushing any blocks written since the
    /// last sync to disk.  Pair with `set_wal_sync_per_write(false)` to bound
    /// the loss window during catch-up sync.
    ///
    /// No-op when the WAL is not open.
    pub fn sync_wal(&mut self) -> io::Result<()> {
        self.write_log("synced", |wal, _| wal.force_sync())?;
        Ok(())
    }

    /// Stop writing when `stop` says so, and tell it when a write fails.
    pub(crate) fn share_stop(&mut self, stop: StopState) {
        self.stop = stop;
    }

    #[cfg(test)]
    pub(crate) fn stop_cause(&self) -> Option<StopCause> {
        self.stop.cause()
    }

    /// Every write of the log goes through here. The first one that fails is the
    /// last one that is tried.
    fn write_log(
        &mut self,
        operation: &'static str,
        write: impl FnOnce(&mut WalWriter, &HashMap<Hash32, VolatileBlock>) -> io::Result<()>,
    ) -> Result<(), StopCause> {
        self.stop.check()?;
        let written = self.wal.as_mut().map(|wal| write(wal, &self.blocks));
        match written {
            None | Some(Ok(())) => Ok(()),
            Some(Err(e)) => {
                if self.wal.as_ref().is_some_and(|wal| wal.torn) {
                    self.stop.require_recovery();
                }
                Err(self.note_failure(operation, &e, e.to_string()))
            }
        }
    }

    fn note_failure(
        &self,
        operation: &'static str,
        error: &io::Error,
        reason: String,
    ) -> StopCause {
        self.stop.set(StopCause::WriteFailed(WriteFailure {
            database: WriteFailure::VOLATILE_DB,
            operation,
            path: self
                .wal
                .as_ref()
                .map(|w| w.path.clone())
                .unwrap_or_default(),
            reason,
            kind: error.kind(),
            os_error: error.raw_os_error(),
        }))
    }

    /// Write the log again with the stored blocks only. The caller may ignore the
    /// error: it is noted, and the node stops for it. The blocks that were to
    /// leave the log are then read again at the next start, as after a kill.
    fn rewrite_log(&mut self) -> Result<(), StopCause> {
        if self.wal.is_none() {
            return Ok(());
        }
        self.write_log("rewritten", |wal, blocks| wal.rewrite(blocks))
    }

    /// G4: proactively compact the WAL once it has accumulated more than
    /// WAL_COMPACTION_SLACK_BYTES of reclaimable garbage ABOVE the live-set
    /// floor (the WAL size recorded at the last compaction, or the live set at
    /// the last GC if that is smaller), and more than that floor. This rewrites
    /// the WAL to contain only the current in-memory blocks, dropping
    /// finalized entries that survived after flush_to_immutable. Triggering
    /// on slack-above-floor (rather than an absolute cap the live set can
    /// itself exceed) bounds compaction to O(1) amortised — see the
    /// `WAL_COMPACTION_SLACK_BYTES` doc for the per-block-recompaction
    /// collapse this avoids. Routine maintenance — logged at `debug!`.
    fn maybe_compact_wal(&mut self) {
        if let Some(ref wal) = self.wal {
            let slack = self.wal_compaction_slack.max(self.wal_size_floor);
            let threshold = self.wal_size_floor.saturating_add(slack);
            if wal.len > threshold {
                debug!(
                    wal_bytes = wal.len,
                    floor_bytes = self.wal_size_floor,
                    slack_bytes = slack,
                    "WAL reclaimable-slack exceeded — compacting before next append"
                );
                self.compact_wal();
            }
        }
    }

    /// Make every scheduled GC due, so a test can run it without waiting.
    #[doc(hidden)]
    pub fn expire_gc_schedule_for_test(&mut self) {
        let now = Instant::now();
        for (due, _) in &mut self.gc_schedule {
            *due = now;
        }
    }

    /// Lower the slack that triggers WAL compaction on append, so a test can
    /// cross it with a few blocks instead of 400 MiB.
    #[doc(hidden)]
    pub fn set_wal_compaction_slack(&mut self, bytes: u64) {
        self.wal_compaction_slack = bytes;
    }

    /// Whether blocks removed by [`remove_flushed_blocks`] are still waiting for
    /// the ImmutableDB to make them durable. While true the WAL is the only
    /// durable copy of them and is not rewritten or truncated.
    fn flushed_pending_durability(&self) -> bool {
        self.wal.as_ref().is_some_and(|w| w.durability_hold)
    }

    /// The chokepoint every WAL rewrite or truncate goes through, BEFORE it
    /// touches memory or the WAL: when blocks were flushed to the ImmutableDB
    /// since the last sync, make them durable there first (the WAL entry is
    /// their only durable copy until then). Returns `true` when the operation
    /// must NOT run: the sync failed, or there is no ImmutableDB to sync. Also
    /// after a [`StopCause`]; a sync that fails is one itself.
    /// Refusing before the operation mutates anything keeps memory and the WAL
    /// from diverging (a removed block would otherwise reappear after a
    /// restart).
    ///
    /// The sync only runs when a rewrite actually happens and flushed blocks are
    /// pending, so the hot flush path pays no fsync. The pending flag
    /// (`WalWriter::durability_hold`) is what tells "nothing flushed since the
    /// last sync" from "not synced yet"; [`WalWriter`] also refuses on it, so an
    /// operation added without calling this is refused rather than lossy.
    fn refuse_while_flush_unsynced(&mut self, operation: &str) -> bool {
        if self.stop.check().is_err() {
            return true;
        }
        if !self.flushed_pending_durability() {
            return false;
        }
        let synced = match &self.durability {
            Durability::Store(handle) => handle.make_durable(),
            Durability::NoImmutableStore => Err(io::Error::other(
                "no ImmutableDB to make the flushed blocks durable in",
            )),
        };
        match synced {
            Ok(()) => {
                if let Some(ref mut wal) = self.wal {
                    wal.durability_hold = false;
                }
                false
            }
            Err(e) => {
                warn!(
                    operation,
                    error = %e,
                    "Refused: blocks copied to the ImmutableDB are not durable there"
                );
                if matches!(self.durability, Durability::Store(_)) {
                    let reason =
                        format!("the blocks copied to the ImmutableDB cannot be synced: {e}");
                    self.note_failure("rewritten", &e, reason);
                }
                true
            }
        }
    }

    /// Make the blocks durable that were copied to the ImmutableDB. Whether they are now.
    pub(crate) fn sync_flushed(&mut self, before: &str) -> bool {
        !self.refuse_while_flush_unsynced(before)
    }

    /// Store a block. It is appended to the log first, with its parent, so that
    /// the successors can be rebuilt after a crash, and only then added to the
    /// in-memory state: a block that is not in the log is not stored.
    ///
    /// `view` is what chain selection reads from the block (issue #497).
    ///
    /// `allow_extend = false` stores the block without advancing
    /// `selected_chain`, even when it links to the tip: the Limit on Eagerness
    /// defers adoption, and the block re-enters selection as a fork tip when the
    /// LoE moves.
    ///
    /// Returns `true` iff the block extended `selected_chain`. An error says
    /// nothing about the block; see [`StopCause`].
    #[allow(clippy::too_many_arguments)]
    pub fn store_block(
        &mut self,
        hash: Hash32,
        slot: u64,
        block_no: u64,
        prev_hash: Hash32,
        cbor: Vec<u8>,
        view: Option<SelectView>,
        allow_extend: bool,
    ) -> Result<bool, StopCause> {
        // Bounds the log a peer can make grow with a chain that stays just below
        // the k-depth flush threshold.
        self.maybe_compact_wal();
        self.write_log("appended to", |wal, _| {
            wal.append(slot, block_no, &hash, &prev_hash, &cbor)
        })?;
        if let Some(view) = view {
            self.views.insert(hash, view);
        }
        Ok(self.insert_block_internal(hash, slot, block_no, prev_hash, cbor, allow_extend))
    }

    /// [`Self::store_block`] for tests: panics when the log cannot be written.
    #[doc(hidden)]
    pub fn add_block(
        &mut self,
        hash: Hash32,
        slot: u64,
        block_no: u64,
        prev_hash: Hash32,
        cbor: Vec<u8>,
    ) -> bool {
        self.store_block(hash, slot, block_no, prev_hash, cbor, None, true)
            .expect("write the VolatileDB log")
    }

    /// [`Self::add_block`] that extends the selected chain only if `allow_extend`.
    #[cfg(test)]
    pub(crate) fn add_block_gated(
        &mut self,
        hash: Hash32,
        slot: u64,
        block_no: u64,
        prev_hash: Hash32,
        cbor: Vec<u8>,
        allow_extend: bool,
    ) -> bool {
        self.store_block(hash, slot, block_no, prev_hash, cbor, None, allow_extend)
            .expect("write the VolatileDB log")
    }

    /// [`Self::add_block`] with a [`SelectView`].
    #[doc(hidden)]
    pub fn add_block_with_view(
        &mut self,
        hash: Hash32,
        slot: u64,
        block_no: u64,
        prev_hash: Hash32,
        cbor: Vec<u8>,
        view: SelectView,
    ) -> bool {
        self.store_block(hash, slot, block_no, prev_hash, cbor, Some(view), true)
            .expect("write the VolatileDB log")
    }

    /// What the chain order reads from a stored block: the view kept when it was
    /// stored, else (after a restart) decoded from its bytes now and kept. Only
    /// tips of equal length are ever asked for, so opening a full volatile window
    /// decodes none of the blocks below them.
    ///
    /// `None` if the block is not stored here or its bytes do not decode. The
    /// second is logged, because the caller then cannot break a tie by the rules.
    pub fn view_of(&mut self, hash: &Hash32) -> Option<SelectView> {
        let view = self.read_view_of(hash)?;
        if !self.views.contains_key(hash) {
            self.views.insert(*hash, view.clone());
        }
        Some(view)
    }

    /// [`Self::view_of`] for a caller with shared access: a view that it had to
    /// decode is not kept.
    pub fn read_view_of(&self, hash: &Hash32) -> Option<SelectView> {
        if let Some(view) = self.views.get(hash) {
            return Some(view.clone());
        }
        let block = self.blocks.get(hash)?;
        match dugite_serialization::decode_block_minimal(&block.cbor) {
            Ok(decoded) => Some(SelectView::of_block(&decoded)),
            Err(e) => {
                warn!(
                    hash = %hash.to_hex(),
                    slot = block.slot,
                    block_no = block.block_no,
                    error = %e,
                    "VolatileDB: a stored block does not decode; it cannot win against \
                     a chain of the same length"
                );
                None
            }
        }
    }

    /// Internal block insertion (no WAL write).
    ///
    /// Stores the block in all indexes. If it extends the selected chain
    /// (prev_hash matches selected chain tip), also updates `selected_chain`,
    /// `block_no_index`, and `tip`. Otherwise stored as a fork block.
    ///
    /// Returns `true` iff the block extended `selected_chain`.
    fn insert_block_internal(
        &mut self,
        hash: Hash32,
        slot: u64,
        block_no: u64,
        prev_hash: Hash32,
        cbor: Vec<u8>,
        allow_extend: bool,
    ) -> bool {
        // Track successor relationship (all forks)
        self.successors.entry(prev_hash).or_default().insert(hash);
        // Slot index (all forks)
        self.slot_index.entry(slot).or_default().push(hash);

        // Store the block
        self.blocks.insert(
            hash,
            VolatileBlock {
                slot,
                block_no,
                prev_hash,
                // One that does not decode is never applied.
                leios: InHeader::of(&cbor).unwrap_or_default(),
                cbor,
            },
        );

        // Leaf-set maintenance (see `leaves` field): `prev_hash` just gained a
        // child so it is no longer a leaf, and the new block is a leaf unless a
        // child of it was already inserted out-of-order.
        self.leaves.remove(&prev_hash);
        if self.successors.get(&hash).is_none_or(|s| s.is_empty()) {
            self.leaves.insert(hash);
        }

        // Extend selected chain if this block connects to it (and the
        // Limit on Eagerness permits — `allow_extend=false` defers adoption
        // while keeping the block stored; see `crate::loe_trim`).
        let extends = allow_extend
            && match self.selected_chain.back() {
                Some(tip_hash) => prev_hash == *tip_hash,
                None => true,
            };
        if extends {
            self.selected_chain.push_back(hash);
            self.block_no_index.insert(block_no, hash);
            self.tip = Some((slot, hash, block_no));
        }
        extends
    }

    /// Truncate `selected_chain` to at most `max_depth` blocks (drop the
    /// newest beyond it). The dropped blocks remain stored and re-enter
    /// selection as fork tips. Returns how many were dropped.
    pub fn truncate_selection_to_depth(&mut self, max_depth: u64) -> usize {
        let len = self.selected_chain.len() as u64;
        if len <= max_depth {
            return 0;
        }
        let keep = max_depth as usize;
        let dropped: Vec<Hash32> = self.selected_chain.split_off(keep).into();
        for h in &dropped {
            if let Some(b) = self.blocks.get(h) {
                self.block_no_index.remove(&b.block_no);
            }
        }
        // Refresh the tip from the new selection head.
        self.tip = self
            .selected_chain
            .back()
            .and_then(|h| self.blocks.get(h).map(|b| (b.slot, *h, b.block_no)));
        dropped.len()
    }

    /// Get a block by hash.
    pub fn get_block(&self, hash: &Hash32) -> Option<&VolatileBlock> {
        self.blocks.get(hash)
    }

    /// Get block CBOR by hash.
    pub fn get_block_cbor(&self, hash: &Hash32) -> Option<&[u8]> {
        self.blocks.get(hash).map(|b| b.cbor.as_slice())
    }

    /// Check if a block exists.
    pub fn has_block(&self, hash: &Hash32) -> bool {
        self.blocks.contains_key(hash)
    }

    /// Return the set of immediate successors for the given block hash.
    ///
    /// Returns `None` when the block has no known successors (i.e. it is a
    /// current tip on some fork).  Returns `Some(&set)` with all children
    /// when one or more successor blocks have been added to the store.
    ///
    /// O(1) — the successor map is maintained on every `add_block` / `remove_block`.
    pub fn get_successors(&self, hash: &Hash32) -> Option<&HashSet<Hash32>> {
        self.successors.get(hash)
    }

    /// Get the first block on the selected chain strictly after a given slot.
    ///
    /// Only blocks that belong to the current `selected_chain` are considered.
    /// This prevents returning the blocks of other forks, which are in `slot_index`
    /// too.
    pub fn get_next_block_after_slot(&self, after_slot: u64) -> Option<(u64, Hash32, &[u8])> {
        // Build a set of hashes on the selected chain for O(1) lookup.
        let on_chain: HashSet<&Hash32> = self.selected_chain.iter().collect();
        for (&slot, hashes) in self.slot_index.range((after_slot + 1)..) {
            for hash in hashes {
                if on_chain.contains(hash) {
                    if let Some(block) = self.blocks.get(hash) {
                        return Some((slot, *hash, &block.cbor));
                    }
                }
            }
        }
        None
    }

    /// Get the selected-chain successor of the block with the given hash.
    ///
    /// Point-aware counterpart of [`get_next_block_after_slot`]: a Byron EBB
    /// shares its absolute slot with the first main block of the epoch, so a
    /// slot cursor cannot step between them — the chain-order successor can.
    /// Returns `None` when the cursor is the selected-chain tip, is a fork
    /// block off the selected chain, or is unknown.
    ///
    /// O(n) in the selected-chain length, like
    /// [`is_on_selected_chain`](Self::is_on_selected_chain).
    pub fn get_next_block_after_point(&self, hash: &Hash32) -> Option<(u64, Hash32, &[u8])> {
        let pos = self.selected_chain.iter().position(|h| h == hash)?;
        let next_hash = self.selected_chain.get(pos + 1)?;
        let blk = self.blocks.get(next_hash)?;
        Some((blk.slot, *next_hash, &blk.cbor))
    }

    /// The oldest block of the selected chain. By the chain's order, not by slot:
    /// a Byron EBB comes before the main block that shares its slot.
    pub fn first_selected_block(&self) -> Option<(u64, Hash32, &[u8])> {
        let hash = self.selected_chain.front()?;
        let block = self.blocks.get(hash)?;
        Some((block.slot, *hash, &block.cbor))
    }

    /// Get the first block at or after a given slot (inclusive `>=`).
    ///
    /// Unlike [`get_next_block_after_slot`] which uses strict `>`, this method
    /// includes blocks at exactly `slot`.
    pub fn get_block_at_or_after_slot(&self, slot: u64) -> Option<(u64, Hash32, &[u8])> {
        let on_chain: HashSet<&Hash32> = self.selected_chain.iter().collect();
        for (&s, hashes) in self.slot_index.range(slot..) {
            for hash in hashes {
                if on_chain.contains(hash) {
                    if let Some(block) = self.blocks.get(hash) {
                        return Some((s, *hash, &block.cbor));
                    }
                }
            }
        }
        None
    }

    /// Get a block by block number.
    pub fn get_block_by_number(&self, block_no: u64) -> Option<(u64, Hash32, &[u8])> {
        let hash = self.block_no_index.get(&block_no)?;
        let block = self.blocks.get(hash)?;
        Some((block.slot, *hash, &block.cbor))
    }

    /// Update the `leaves` set after a block `removed` (whose parent is
    /// `removed_prev`) has been deleted from `blocks` and `successors`.
    ///
    /// MUST be called *after* the `successors` map has been updated to reflect
    /// the removal, so the parent's recomputed leaf status is correct.  The
    /// parent may have lost its last child and become a leaf again — but only
    /// counts as a leaf if it is still resident in the volatile store.
    fn note_leaf_removal(&mut self, removed: &Hash32, removed_prev: &Hash32) {
        self.leaves.remove(removed);
        if self.blocks.contains_key(removed_prev)
            && self
                .successors
                .get(removed_prev)
                .is_none_or(|s| s.is_empty())
        {
            self.leaves.insert(*removed_prev);
        }
    }

    /// Remove a specific block from all indexes.
    pub fn remove_block(&mut self, hash: &Hash32) {
        self.hide_blocks(&HashSet::from([*hash]));
        if let Some(block) = self.blocks.remove(hash) {
            if let Some(hashes) = self.slot_index.get_mut(&block.slot) {
                hashes.retain(|h| h != hash);
                if hashes.is_empty() {
                    self.slot_index.remove(&block.slot);
                }
            }
            if self.block_no_index.get(&block.block_no) == Some(hash) {
                self.block_no_index.remove(&block.block_no);
            }
            if let Some(succs) = self.successors.get_mut(&block.prev_hash) {
                succs.remove(hash);
                if succs.is_empty() {
                    self.successors.remove(&block.prev_hash);
                }
            }
            self.selected_chain.retain(|h| h != hash);
            self.views.remove(hash);
            self.note_leaf_removal(hash, &block.prev_hash);
        }
    }

    /// Remove the stored blocks at or below the immutable tip `anchor`, and count
    /// those above it that do not descend from it.
    ///
    /// * At or below the tip's slot a block is already in the ImmutableDB (the
    ///   copy defers WAL reclamation, so every restart replays the copied
    ///   blocks, the tip itself included) or belongs to a fork that can never be
    ///   adopted. Haskell deletes the same blocks by slot
    ///   (`VolatileDB.garbageCollect`).
    /// * Above it an unreachable block is KEPT, as in Haskell, where the initial
    ///   chain selection deletes nothing. It follows a block that is missing (a
    ///   crash lost it, or the end of the ImmutableDB was cut) and can be selected
    ///   once that arrives, or it is what [`Self::collect_garbage`] left of a fork.
    ///   [`Self::anchor_at`] keeps it out of the selection.
    ///
    /// `<=` rather than Haskell's `<`: the persisted copy of the anchor block
    /// itself is never reached by the forward walk (it starts at the anchor's
    /// successors), and it is already immutable. A Byron EBB precedes the
    /// main block that shares its slot, so the same-slot cases are safe in
    /// both directions: when the anchor is an EBB, its same-slot main-block
    /// child is reached by the walk and kept; when the anchor is a main
    /// block, its same-slot parent EBB is an ancestor, already immutable
    /// garbage.
    pub fn prune_unreachable_from(
        &mut self,
        anchor: &Hash32,
        anchor_slot: u64,
    ) -> UnreachablePrune {
        let reachable = self.descendants_of(&[*anchor]);
        let mut outcome = UnreachablePrune::default();
        let mut old = Vec::new();
        for (hash, block) in &self.blocks {
            if reachable.contains(hash) {
                continue;
            }
            if block.slot <= anchor_slot {
                outcome.at_or_below_anchor += 1;
                old.push(*hash);
            } else {
                outcome.above_anchor += 1;
            }
        }
        if !old.is_empty() {
            if let Err(e) = self.remove_blocks_by_hashes(&old) {
                warn!(error = %e, "VolatileDB: open-time prune refused");
            }
        }
        outcome
    }

    /// How many stored blocks above `anchor_slot` belong to a fork that branched
    /// off before the immutable tip `anchor`, so that no chain through them can
    /// be adopted again. [`Self::prune_unreachable_from`] keeps them like the
    /// blocks after a gap, but nothing is missing: they are what
    /// [`Self::collect_garbage`] leaves of a fork whose older blocks it deleted.
    ///
    /// A fork is told from a gap by its oldest stored block. A block after the
    /// anchor has a higher number, and the first one that is not a child of the
    /// anchor is at least two above it. One case is counted as a fork although it
    /// is a gap: the block after a lost Byron EBB that followed the anchor.
    /// Without `anchor_block_no` only the slot of the oldest block decides.
    pub fn count_dead_forks_above(
        &self,
        anchor: &Hash32,
        anchor_slot: u64,
        anchor_block_no: Option<u64>,
    ) -> usize {
        let oldest: Vec<Hash32> = self
            .blocks
            .iter()
            .filter(|(_, b)| b.prev_hash != *anchor && !self.blocks.contains_key(&b.prev_hash))
            .filter(|(_, b)| {
                b.slot <= anchor_slot
                    || anchor_block_no.is_some_and(|n| b.block_no <= n.saturating_add(1))
            })
            .map(|(h, _)| *h)
            .collect();
        let reachable = self.descendants_of(&[*anchor]);
        let mut fork = self.descendants_of(&oldest);
        fork.extend(oldest);
        fork.iter()
            .filter(|h| !reachable.contains(*h))
            .filter(|h| self.blocks.get(*h).is_some_and(|b| b.slot > anchor_slot))
            .count()
    }

    /// Every block that descends from one of `seeds` (the seeds excluded).
    fn descendants_of(&self, seeds: &[Hash32]) -> HashSet<Hash32> {
        let mut reachable: HashSet<Hash32> = HashSet::new();
        let mut queue: VecDeque<Hash32> = seeds.iter().copied().collect();
        while let Some(h) = queue.pop_front() {
            if let Some(succs) = self.successors.get(&h) {
                for s in succs {
                    if reachable.insert(*s) {
                        queue.push_back(*s);
                    }
                }
            }
        }
        reachable
    }

    /// Remove a specific set of blocks by hash.
    ///
    /// Only the named blocks are removed — blocks at the same slot but on
    /// different forks are left intact.  This is used by
    /// `ChainDB::flush_to_immutable` to remove only the canonical-chain
    /// blocks that were just flushed, without accidentally evicting competing
    /// fork blocks that still live in the VolatileDB.
    ///
    /// After removal the WAL is rewritten (if enabled) with the surviving
    /// entries.
    ///
    /// Use this for removals where the removed blocks are NOT guaranteed to be
    /// ancestors of the immutable tip (rollback, LoE trim, prune-unreachable):
    /// crash recovery cannot reconstruct the post-removal set by pruning, so
    /// the WAL must be made durable immediately.  For the hot volatile→immutable
    /// flush path use [`remove_flushed_blocks`], which defers the rewrite.
    ///
    /// Returns an error, with memory and the WAL untouched, when the WAL rewrite
    /// is refused (the flushed blocks cannot be made durable first). A caller
    /// that must stop a block being selected anyway removes it from memory with
    /// [`Self::remove_block`]. When the rewrite itself fails, the blocks are gone
    /// from memory and may come back at the next open.
    pub fn remove_blocks_by_hashes(&mut self, hashes: &[Hash32]) -> io::Result<()> {
        if self.refuse_while_flush_unsynced("remove_blocks_by_hashes") {
            return Err(io::Error::other(
                "WAL rewrite refused: flushed blocks are not durable in the ImmutableDB",
            ));
        }
        self.hide_blocks(&hashes.iter().copied().collect());
        self.remove_blocks_in_memory(hashes);

        // Rewrite WAL with remaining entries (upgrades legacy format)
        self.rewrite_log()?;
        Ok(())
    }

    /// Those of `hashes` that are stored, and every stored block after them.
    pub fn with_stored_descendants(&self, hashes: &[Hash32]) -> Vec<Hash32> {
        let mut all = self.descendants_of(hashes);
        all.extend(hashes.iter().copied());
        all.retain(|h| self.blocks.contains_key(h));
        all.into_iter().collect()
    }

    /// Flush-path block removal that DEFERS WAL reclamation to slack-gated
    /// compaction instead of rewriting the entire live set on every batch.
    ///
    /// The volatile→immutable flush calls this after every ~50-block batch.
    /// The previous behaviour re-serialised + fsynced the *entire* retain
    /// window (k blocks, hundreds of MiB at the largest blocks) under the ChainDB write
    /// lock on every batch — an O(retain-window) tax that dominated the
    /// main-thread profile during bulk sync (≈26 % of samples) and parked the
    /// block-fetch/serve readers across the fsync.
    ///
    /// Because the flushed blocks are at or below the immutable tip, they are
    /// **ancestors** of the anchor that `ChainDB::open` prunes from via
    /// [`prune_unreachable_from`].  Leaving their stale entries in the WAL is
    /// therefore byte-safe: a crash-recovery replay restores them, the
    /// open-time `prune_unreachable_from(immutable_tip)` walks *forward* from
    /// the anchor and drops every ancestor, reconstructing exactly the set the
    /// immediate rewrite would have produced.  (It is also strictly *more*
    /// durable: if the ImmutableDB chunk had not yet been fsynced at crash
    /// time, the still-present WAL entries are recovered and re-flushed rather
    /// than lost.)
    ///
    /// WAL growth is bounded by [`maybe_compact_wal`] — the same slack-gated,
    /// amortised-O(1) compaction the append path already uses — so the hot
    /// flush path becomes an O(batch) in-memory removal with no WAL I/O.
    ///
    /// This deferral is ONLY valid for ancestors-of-the-immutable-tip removals.
    /// Rollback / fork-prune removals must use [`remove_blocks_by_hashes`].
    pub fn remove_flushed_blocks(&mut self, hashes: &[Hash32]) {
        self.remove_blocks_in_memory(hashes);
        // The caller copied these to the ImmutableDB, but only into its chunk
        // write buffer. Hold WAL rewrites until it has synced them (the order
        // Haskell has: copy to the ImmutableDB, then garbage-collect).
        if !hashes.is_empty() {
            if let Some(ref mut wal) = self.wal {
                wal.durability_hold = true;
            }
        }
        // Bound WAL growth without rewriting every batch: compact only once the
        // accumulated garbage exceeds the slack window above the live-set floor.
        self.maybe_compact_wal();
    }

    /// Remove a set of blocks from the in-memory indices only (no WAL I/O).
    ///
    /// Shared by [`remove_blocks_by_hashes`] (durable) and
    /// [`remove_flushed_blocks`] (deferred); the two differ only in how they
    /// persist the survivors to the WAL.
    fn remove_blocks_in_memory(&mut self, hashes: &[Hash32]) {
        let hash_set: HashSet<&Hash32> = hashes.iter().collect();

        for hash in hashes {
            if let Some(block) = self.blocks.remove(hash) {
                // Remove from slot index
                if let Some(slot_hashes) = self.slot_index.get_mut(&block.slot) {
                    slot_hashes.retain(|h| h != hash);
                    if slot_hashes.is_empty() {
                        self.slot_index.remove(&block.slot);
                    }
                }
                // Remove from block-number index (only tracks selected chain)
                if self.block_no_index.get(&block.block_no) == Some(hash) {
                    self.block_no_index.remove(&block.block_no);
                }
                // Remove from successors map
                if let Some(succs) = self.successors.get_mut(&block.prev_hash) {
                    succs.remove(hash);
                    if succs.is_empty() {
                        self.successors.remove(&block.prev_hash);
                    }
                }
                self.views.remove(hash);
                self.note_leaf_removal(hash, &block.prev_hash);
            }
        }

        // Copied blocks are at the front of the selected chain, so the rest of it is not
        // looked at: that would cost the length of the chain for each batch.
        let mut left = hash_set.len();
        while self
            .selected_chain
            .front()
            .is_some_and(|h| hash_set.contains(h))
        {
            self.selected_chain.pop_front();
            left -= 1;
        }
        if left > 0 {
            #[cfg(test)]
            {
                self.chain_scans += 1;
            }
            self.selected_chain.retain(|h| !hash_set.contains(h));
        }
    }

    /// Remove all blocks at or below a given slot.
    /// Returns the hashes of removed blocks.
    ///
    /// If WAL is enabled, rewrites the WAL with only the remaining entries.
    /// The rewritten WAL uses the current 88-byte format, so this operation
    /// also upgrades any legacy 56-byte WAL to the new format.
    pub fn remove_blocks_up_to_slot(&mut self, slot: u64) -> Vec<Hash32> {
        if self.refuse_while_flush_unsynced("remove_blocks_up_to_slot") {
            return Vec::new();
        }
        let slots_to_remove: Vec<u64> = self.slot_index.range(..=slot).map(|(&s, _)| s).collect();

        let mut removed_set = HashSet::new();
        let mut removed = Vec::new();
        for s in slots_to_remove {
            if let Some(hashes) = self.slot_index.remove(&s) {
                for hash in hashes {
                    if let Some(block) = self.blocks.remove(&hash) {
                        if self.block_no_index.get(&block.block_no) == Some(&hash) {
                            self.block_no_index.remove(&block.block_no);
                        }
                        if let Some(succs) = self.successors.get_mut(&block.prev_hash) {
                            succs.remove(&hash);
                            if succs.is_empty() {
                                self.successors.remove(&block.prev_hash);
                            }
                        }
                        self.note_leaf_removal(&hash, &block.prev_hash);
                    }
                    self.views.remove(&hash);
                    removed_set.insert(hash);
                    removed.push(hash);
                }
            }
        }

        // Trim flushed blocks from selected_chain front
        self.selected_chain.retain(|h| !removed_set.contains(h));
        self.hide_blocks(&removed_set);

        // Rewrite WAL with remaining entries
        let _ = self.rewrite_log();

        removed
    }

    /// Non-destructive rollback: truncate the selected chain to a given point.
    ///
    /// Blocks from the old chain suffix remain in VolatileDB, where they can be
    /// selected again. This matches Haskell cardano-node behavior.
    ///
    /// Returns hashes removed from the selected chain (most recent first).
    pub fn rollback_to_point(
        &mut self,
        target_slot: u64,
        target_hash: Option<&Hash32>,
    ) -> Vec<Hash32> {
        // The point just below the selected chain leaves nothing of it, and so does the
        // origin (slot 0 without a hash). The slot does not say so: a Byron boundary
        // block shares it with the first block after it, and a block can be in slot 0.
        let first = self.selected_chain.front().and_then(|h| self.blocks.get(h));
        let below_all = match target_hash {
            Some(target) => first.is_some_and(|block| block.prev_hash == *target),
            None => target_slot == 0,
        };
        // Find the cut point in selected_chain
        let cut_point = (!below_all)
            .then(|| {
                self.selected_chain
                    .iter()
                    .position(|h| {
                        if let Some(block) = self.blocks.get(h) {
                            if block.slot == target_slot {
                                return target_hash.is_none_or(|th| h == th);
                            }
                        }
                        false
                    })
                    .or_else(|| {
                        // Fallback: last block at or before target_slot
                        self.selected_chain.iter().rposition(|h| {
                            self.blocks.get(h).is_some_and(|b| b.slot <= target_slot)
                        })
                    })
            })
            .flatten();

        let rolled_back = match cut_point {
            Some(idx) => {
                let suffix: Vec<Hash32> = self.selected_chain.drain((idx + 1)..).rev().collect();
                for h in &suffix {
                    if let Some(block) = self.blocks.get(h) {
                        if self.block_no_index.get(&block.block_no) == Some(h) {
                            self.block_no_index.remove(&block.block_no);
                        }
                    }
                }
                if let Some(tip_hash) = self.selected_chain.back() {
                    if let Some(block) = self.blocks.get(tip_hash) {
                        self.tip = Some((block.slot, *tip_hash, block.block_no));
                    }
                } else {
                    self.tip = None;
                }
                suffix
            }
            None => {
                let all: Vec<Hash32> = self.selected_chain.drain(..).rev().collect();
                for h in &all {
                    if let Some(block) = self.blocks.get(h) {
                        if self.block_no_index.get(&block.block_no) == Some(h) {
                            self.block_no_index.remove(&block.block_no);
                        }
                    }
                }
                self.tip = None;
                all
            }
        };

        if !rolled_back.is_empty() {
            debug!(
                rolled_back = rolled_back.len(),
                remaining = self.selected_chain.len(),
                total_blocks = self.blocks.len(),
                "VolatileDB: non-destructive rollback (fork blocks retained)"
            );
        }

        rolled_back
    }

    /// Destructive rollback: remove all blocks after a given point entirely.
    /// Used only for catastrophic scenarios (all peers Origin, deep divergence).
    pub fn rollback_and_prune(
        &mut self,
        target_slot: u64,
        target_hash: Option<&Hash32>,
    ) -> Vec<Hash32> {
        if self.refuse_while_flush_unsynced("rollback_and_prune") {
            return Vec::new();
        }
        let mut removed = Vec::new();
        let slots_to_remove: Vec<u64> = self
            .slot_index
            .range((target_slot + 1)..)
            .map(|(&s, _)| s)
            .collect();
        let mut at_target: Vec<Hash32> = Vec::new();
        if let Some(target_h) = target_hash {
            if let Some(hashes) = self.slot_index.get(&target_slot) {
                for h in hashes {
                    if h != target_h {
                        at_target.push(*h);
                    }
                }
            }
        }
        for s in slots_to_remove.into_iter().rev() {
            if let Some(hashes) = self.slot_index.remove(&s) {
                for hash in hashes {
                    if let Some(block) = self.blocks.remove(&hash) {
                        if self.block_no_index.get(&block.block_no) == Some(&hash) {
                            self.block_no_index.remove(&block.block_no);
                        }
                        if let Some(succs) = self.successors.get_mut(&block.prev_hash) {
                            succs.remove(&hash);
                            if succs.is_empty() {
                                self.successors.remove(&block.prev_hash);
                            }
                        }
                        self.note_leaf_removal(&hash, &block.prev_hash);
                    }
                    self.views.remove(&hash);
                    removed.push(hash);
                }
            }
        }
        for hash in at_target {
            self.remove_block(&hash);
            removed.push(hash);
        }
        self.hide_blocks(&removed.iter().copied().collect());
        self.rebuild_selected_chain();
        let _ = self.rewrite_log();
        removed
    }

    /// Clear all blocks.
    ///
    /// If WAL is enabled, truncates the WAL file to zero.
    pub fn clear(&mut self) {
        if self.refuse_while_flush_unsynced("clear") {
            return;
        }
        self.cut_visible_to(0);
        self.followers.wake();
        self.blocks.clear();
        self.slot_index.clear();
        self.block_no_index.clear();
        self.successors.clear();
        self.leaves.clear();
        self.selected_chain.clear();
        self.gc_schedule.clear();
        self.views.clear();
        self.tip = None;
        self.wal_size_floor = 0;

        // Noted when it fails, like a rewrite.
        let _ = self.write_log("emptied", |wal, _| wal.truncate());
    }

    /// Get the current tip.
    pub fn get_tip(&self) -> Option<(u64, Hash32, u64)> {
        self.tip
    }

    /// Number of blocks stored (including those of other forks).
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Number of blocks on the active selected chain.
    ///
    /// Unlike `len()`, this excludes the blocks of other forks. Use this to check
    /// whether the canonical chain window is empty after a rollback.
    pub fn selected_chain_len(&self) -> usize {
        self.selected_chain.len()
    }

    /// The block `back` blocks before the newest one of the selected chain, as
    /// `(hash, slot, prev_hash)`. Reads one entry.
    pub fn selected_chain_nth_back(&self, back: usize) -> Option<(Hash32, u64, Hash32)> {
        let i = self.selected_chain.len().checked_sub(back + 1)?;
        let hash = self.selected_chain.get(i)?;
        let block = self.blocks.get(hash)?;
        Some((*hash, block.slot, block.prev_hash))
    }

    /// Return `true` iff `hash` appears on the current `selected_chain`.
    ///
    /// Fork blocks present in `self.blocks` but displaced from the chain
    /// by a rollback return `false`.  Used by the ChainSync server to
    /// detect a stale follower cursor after a fork switch.
    ///
    /// O(n) in the length of the volatile chain (≤ k).
    pub fn is_on_selected_chain(&self, hash: &Hash32) -> bool {
        self.selected_chain.iter().any(|h| h == hash)
    }

    /// The newest `max` blocks of the selected chain, newest first, as
    /// `(hash, slot, prev_hash)`, plus whether the walk reached the oldest
    /// selected block (`true`) rather than stopping at `max`.
    ///
    /// Reads only the in-memory metadata (no block bytes are copied). The walk
    /// stops early at a selected hash whose block is missing, and reports that
    /// as reaching the end: the fragment is anchored below that point.
    pub fn selected_chain_newest_first(&self, max: usize) -> (Vec<(Hash32, u64, Hash32)>, bool) {
        let mut out = Vec::with_capacity(max.min(self.selected_chain.len()));
        for hash in self.selected_chain.iter().rev() {
            if out.len() >= max {
                return (out, false);
            }
            match self.blocks.get(hash) {
                Some(blk) => out.push((*hash, blk.slot, blk.prev_hash)),
                None => return (out, true),
            }
        }
        (out, true)
    }

    /// Walk backwards via `prev_hash` from `start_hash` looking for the first
    /// block whose hash appears on `selected_chain`.  Returns
    /// `Some((slot, hash, block_no))` for the first hit, or `None` if no
    /// volatile ancestor lies on the selected chain (caller should consult
    /// the immutable layer).
    ///
    /// Walks only blocks present in `self.blocks` — i.e. it cannot cross
    /// the volatile/immutable boundary.  The cycle guard mirrors
    /// `walk_chain_back`.
    pub fn find_selected_chain_ancestor(&self, start_hash: &Hash32) -> Option<(u64, Hash32, u64)> {
        let selected_set: HashSet<&Hash32> = self.selected_chain.iter().collect();
        let mut visited = HashSet::new();
        let mut current = *start_hash;
        loop {
            if !visited.insert(current) {
                return None;
            }
            if selected_set.contains(&current) {
                let block = self.blocks.get(&current)?;
                return Some((block.slot, current, block.block_no));
            }
            let block = self.blocks.get(&current)?;
            current = block.prev_hash;
        }
    }

    /// Compact the WAL by rewriting it with only the current volatile blocks.
    ///
    /// The WAL is an append-only log — every block ever added is present until
    /// the file is rewritten.  After `flush_to_immutable` moves finalized blocks
    /// out of the VolatileDB, those entries remain in the WAL until a rewrite.
    ///
    /// `compact_wal()` triggers that rewrite explicitly, shrinking the WAL to
    /// contain only the blocks that are still in the in-memory store.  This is
    /// a no-op when no WAL is configured.
    ///
    /// Calling this after each `flush_to_immutable` keeps crash-recovery time
    /// proportional to the volatile window size rather than the full sync history.
    pub fn compact_wal(&mut self) {
        if self.refuse_while_flush_unsynced("compact_wal") {
            return;
        }
        if self.rewrite_log().is_ok() {
            if let Some(ref wal) = self.wal {
                debug!(blocks = self.blocks.len(), "WAL: compacted");
                // The size after a compaction is the irreducible live-set floor:
                // the next one only fires after another slack of appends.
                self.wal_size_floor = wal.len;
            }
        }
    }

    /// Return `(hash, slot, block_no, prev_hash)` tuples for every block on the
    /// current selected chain, ordered oldest → newest.
    ///
    /// Used by `ChainDB::get_volatile_chain_headers` to build the initial
    /// `ChainFragment` at node startup without decoding any CBOR.
    pub fn selected_chain_entries(&self) -> Vec<(Hash32, u64, u64, Hash32)> {
        self.selected_chain
            .iter()
            .filter_map(|hash| {
                self.blocks
                    .get(hash)
                    .map(|blk| (*hash, blk.slot, blk.block_no, blk.prev_hash))
            })
            .collect()
    }

    /// The blocks of the selected chain, oldest first, without collecting them.
    /// `None` for one that is not stored.
    pub(crate) fn selected_blocks(
        &self,
    ) -> impl Iterator<Item = (&Hash32, Option<&VolatileBlock>)> {
        self.selected_chain
            .iter()
            .map(|hash| (hash, self.blocks.get(hash)))
    }

    /// Every stored block, in no order.
    pub(crate) fn blocks(&self) -> impl Iterator<Item = (&Hash32, &VolatileBlock)> {
        self.blocks.iter()
    }

    /// Lose a block of the selected chain without taking it off the chain.
    #[cfg(test)]
    pub(crate) fn lose_block_for_test(&mut self, hash: &Hash32) {
        self.blocks.remove(hash);
    }

    /// Get blocks in slot range [from, to] inclusive.
    pub fn get_blocks_in_slot_range(&self, from_slot: u64, to_slot: u64) -> Vec<(Hash32, &[u8])> {
        let mut result = Vec::new();
        for (&slot, hashes) in self.slot_index.range(from_slot..=to_slot) {
            let _ = slot;
            for hash in hashes {
                if let Some(block) = self.blocks.get(hash) {
                    result.push((*hash, block.cbor.as_slice()));
                }
            }
        }
        result
    }

    /// Recompute tip from the selected chain.
    fn recompute_tip(&mut self) {
        self.tip = self
            .selected_chain
            .back()
            .and_then(|h| self.blocks.get(h).map(|b| (b.slot, *h, b.block_no)));
    }

    /// Walk backwards from `tip_hash` through `prev_hash` links.
    /// Returns oldest-to-newest order.
    ///
    /// Includes cycle detection: if a block's `prev_hash` points to a block
    /// already in the walk (including itself), the walk stops.  This guards
    /// against degenerate cases such as `hash == prev_hash`.  In a valid
    /// Cardano chain, cycles cannot occur because block hashes are a
    /// cryptographic commitment to the block body including prev_hash.
    /// Whether the volatile chain ending at `tip_hash` contains any block in
    /// `invalid` (walking back through VolatileDB until the chain leaves the
    /// volatile window). Used by chain selection to refuse adopting a candidate
    /// whose ancestry includes a known-invalid block (Haskell
    /// `truncateRejectedBlocks`). The check short-circuits on the first match
    /// and only the volatile portion of the chain is walked.
    pub fn candidate_contains_invalid(&self, tip_hash: &Hash32, invalid: &HashSet<Hash32>) -> bool {
        if invalid.is_empty() {
            return false;
        }
        self.walk_chain_back(tip_hash)
            .iter()
            .any(|h| invalid.contains(h))
    }

    /// Haskell `truncateRejectedBlocks` for one candidate: the newest block
    /// of the chain ending at `tip_hash` below which (inclusive) no block is
    /// known-invalid. `Some(tip_hash)` when the chain holds no invalid block;
    /// the parent of its OLDEST invalid block otherwise
    /// (`Diff.takeWhileOldest (not . isRejected)`); `None` when that parent
    /// is not stored here (the truncated candidate is empty).
    pub fn valid_prefix_tip(&self, tip_hash: &Hash32, invalid: &HashSet<Hash32>) -> Option<Hash32> {
        if invalid.is_empty() {
            return Some(*tip_hash);
        }
        // Oldest first.
        let chain = self.walk_chain_back(tip_hash);
        match chain.iter().position(|h| invalid.contains(h)) {
            None => Some(*tip_hash),
            Some(0) => None,
            Some(oldest_invalid) => Some(chain[oldest_invalid - 1]),
        }
    }

    pub fn walk_chain_back(&self, tip_hash: &Hash32) -> Vec<Hash32> {
        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        let mut current = *tip_hash;
        while let Some(block) = self.blocks.get(&current) {
            if !visited.insert(current) {
                // Already visited this hash — cycle detected. Stop walking.
                break;
            }
            chain.push(current);
            if self.blocks.contains_key(&block.prev_hash) {
                current = block.prev_hash;
            } else {
                break;
            }
        }
        chain.reverse();
        chain
    }

    /// Find all leaf tips: blocks with no successors.
    pub fn get_leaf_tips(&self) -> Vec<(Hash32, u64, u64)> {
        self.blocks
            .iter()
            .filter(|(hash, _)| {
                self.successors
                    .get(*hash)
                    .is_none_or(|succs| succs.is_empty())
            })
            .map(|(hash, block)| (*hash, block.slot, block.block_no))
            .collect()
    }

    /// Find all competing fork tips: leaf blocks that are NOT on the
    /// currently-selected chain.
    ///
    /// This is the Rust equivalent of Haskell's `maximalCandidates` —
    /// it returns every chain-tip in the VolatileDB that could potentially
    /// be preferred over the current selection.
    ///
    /// A block is a "fork tip" when:
    ///   1. It has no successors (it is a leaf in the block DAG), AND
    ///   2. Its hash does not appear in `selected_chain` (it is not the
    ///      current tip, nor an ancestor of it on the selected chain).
    ///
    /// The selected-chain tip itself is excluded because chain selection
    /// only needs to consider *alternatives* to the current selection.
    ///
    /// Returns `(hash, block_no, slot)` tuples, one per competing tip.
    /// The list may be empty when there are no forks.
    pub fn get_all_fork_tips(&self) -> Vec<(Hash32, BlockNo, SlotNo)> {
        // A fork tip is a leaf (no successors) that is NOT the current
        // selected-chain tip.  The selected tip is the only leaf that lies on
        // the selected chain (every earlier selected block has a successor —
        // the next selected block), so excluding it from the maintained
        // `leaves` set yields exactly the competing-fork tips.  This is
        // O(leaves) — almost always O(1) during bulk sync — instead of the old
        // O(volatile) scan + O(selected_chain) membership-set build that ran on
        // every block add.
        let selected_tip = self.selected_chain.back();
        let result: Vec<(Hash32, BlockNo, SlotNo)> = self
            .leaves
            .iter()
            .filter(|h| Some(*h) != selected_tip)
            .filter_map(|h| {
                self.blocks
                    .get(h)
                    .map(|b| (*h, BlockNo(b.block_no), SlotNo(b.slot)))
            })
            .collect();

        // Invariant guard (debug/test only): the incrementally-maintained
        // `leaves` set must always equal the brute-force {blocks with no
        // successors}, and the fork-tip result must match the old scan.
        debug_assert!(
            {
                let brute: std::collections::HashSet<Hash32> = self
                    .blocks
                    .keys()
                    .filter(|h| self.successors.get(*h).is_none_or(|s| s.is_empty()))
                    .copied()
                    .collect();
                brute == self.leaves
            },
            "leaves set diverged from brute-force leaf computation"
        );

        result
    }

    /// The tips of the maximal chains that contain the stored block `from`
    /// (Haskell `extendWithSuccessors` / `maximalCandidates`, `Impl/Paths.hs`
    /// L85-140): every path through its stored successors, followed until a
    /// block has none. `from` itself when it has none. Successors in `skip`
    /// (the known-invalid blocks) are not followed (`ignoreInvalidSuc`,
    /// `Impl/ChainSel.hs` L1411-1420).
    pub fn maximal_candidates(&self, from: &Hash32, skip: Option<&HashSet<Hash32>>) -> Vec<Hash32> {
        let mut tips = Vec::new();
        let mut seen: HashSet<Hash32> = HashSet::from([*from]);
        let mut stack = vec![*from];
        while let Some(cur) = stack.pop() {
            let mut leaf = true;
            for next in self.successors.get(&cur).into_iter().flatten() {
                if !self.blocks.contains_key(next) || skip.is_some_and(|s| s.contains(next)) {
                    continue;
                }
                // Each block has one parent, so only a cycle repeats one.
                if seen.insert(*next) {
                    leaf = false;
                    stack.push(*next);
                }
            }
            if leaf {
                tips.push(cur);
            }
        }
        tips
    }

    /// Whether the stored block `hash` follows the end of the selected chain:
    /// its tip, or, with nothing selected, `immutable_tip`, or genesis when the
    /// ImmutableDB is empty too (`castHash (AF.headHash curChain) == prevHash`,
    /// `Impl/ChainSel.hs` L742-744).
    pub fn fits_on_selection(&self, hash: &Hash32, immutable_tip: Option<&Hash32>) -> bool {
        let Some(prev) = self.blocks.get(hash).map(|b| b.prev_hash) else {
            return false;
        };
        match (self.selected_chain.back(), immutable_tip) {
            (Some(tip), _) => prev == *tip,
            (None, Some(imm)) => prev == *imm,
            (None, None) => self.is_genesis_parent(hash, &prev),
        }
    }

    /// Whether a block of `invalid` lies between the stored block `hash` and
    /// the selected chain, `hash` itself aside: such a block is not reachable
    /// (`isReachable` over `ignoreInvalid`, `Impl/ChainSel.hs` L728, L758).
    pub fn has_invalid_ancestor_off_selection(
        &self,
        hash: &Hash32,
        invalid: &HashSet<Hash32>,
    ) -> bool {
        // Asked for every added block while there is an invalid one, so without a
        // set of the whole selection. The index holds one block per number, and a
        // Byron epoch boundary block shares its number with the block before it:
        // where it hides that one, the walk goes on to the next selected block,
        // past selected blocks only, which are not invalid.
        let selected = |h: &Hash32| {
            self.blocks
                .get(h)
                .is_some_and(|b| self.block_no_index.get(&b.block_no) == Some(h))
        };
        let mut seen: HashSet<Hash32> = HashSet::from([*hash]);
        let mut cur = *hash;
        while let Some(prev) = self.blocks.get(&cur).map(|b| b.prev_hash) {
            if selected(&prev) || !seen.insert(prev) {
                return false;
            }
            if invalid.contains(&prev) {
                return true;
            }
            cur = prev;
        }
        false
    }

    /// Whether the stored chain ending at `tip` contains `block`.
    pub fn chain_contains(&self, tip: &Hash32, block: &Hash32) -> bool {
        let Some(floor) = self.blocks.get(block).map(|b| b.block_no) else {
            return false;
        };
        let mut seen: HashSet<Hash32> = HashSet::new();
        let mut cur = *tip;
        while let Some(b) = self.blocks.get(&cur) {
            if cur == *block {
                return true;
            }
            if b.block_no < floor || !seen.insert(cur) {
                return false;
            }
            cur = b.prev_hash;
        }
        false
    }

    /// Select the stored block `hash`, which follows the end of the selected
    /// chain ([`Self::fits_on_selection`]).
    pub fn extend_selection_with(&mut self, hash: &Hash32) {
        let Some((slot, block_no)) = self.blocks.get(hash).map(|b| (b.slot, b.block_no)) else {
            return;
        };
        self.selected_chain.push_back(*hash);
        self.block_no_index.insert(block_no, *hash);
        self.tip = Some((slot, *hash, block_no));
    }

    /// Switch the selected chain to end at `new_tip_hash`.
    /// Returns a `SwitchPlan` with blocks to rollback/apply.
    ///
    /// Haskell invariant (from `ouroboros-consensus` `ChainSel.hs` and
    /// `Paths.hs::isReachable`): a fork is "reachable" when its ancestry
    /// intersects either the current selected chain OR the current chain's
    /// anchor (== immutable tip).  The `AF.Empty anchor` match in
    /// `isReachable::go` handles the second case: when the walk through
    /// VolatileDB reaches a block whose `prev_hash` is not in the VolatileDB
    /// and that `prev_hash` matches the immutable-tip hash, the fork shares
    /// the immutable tip as a common ancestor and a full-volatile rollback
    /// (of up to `k` blocks) is allowed.
    ///
    /// `immutable_anchor` = `(hash, slot)` of the current ImmutableDB tip, or
    /// `None` if the ImmutableDB is empty.  When `None`, only VolatileDB
    /// intersections count.
    /// `max_rollback` = the Ouroboros security parameter `k`.  A fork that
    /// would require rolling back MORE than `k` blocks is refused
    /// (`StoreButDontChange`).  This is the dugite analogue of Haskell's
    /// k-capped `getCurrentChain`: in ouroboros-consensus the candidate
    /// fragment is anchored at the immutable tip (== selected tip − k), so
    /// `isReachable` can never return a `ChainDiff` whose `rollback` exceeds
    /// `k`, and `LedgerDB.validateFork` treats a deeper rollback as
    /// architecturally impossible (`error "rolling back past the immutable
    /// tip"`).  Because dugite intentionally retains MORE than `k` blocks
    /// resident in the VolatileDB (for serving + to keep the immutable tip
    /// trailing the connection-storm settling point), the immutable-anchor
    /// reachability check alone is NOT a `k` bound — without this explicit cap
    /// chain selection could adopt a fork intersecting up to `retain_blocks`
    /// (10 000) back, which the `k`-deep `LedgerSeq` then cannot roll back to,
    /// forcing a catastrophic snapshot+genesis-replay (observed: a 10 629-block
    /// rollback → ledger reset to genesis → unrecoverable stall).
    /// `allow_genesis_anchor` (#1057) — may a fork rooted at GENESIS be treated as
    /// reachable? The caller passes "the ledger CAN BE ROLLED BACK to Origin",
    /// because this function's output is executed by the ledger and a genesis-rooted
    /// plan is only executable when that rollback is legal. See the arm inside for
    /// why it is a hard precondition rather than a preference.
    pub fn switch_chain(
        &mut self,
        new_tip_hash: &Hash32,
        immutable_anchor: Option<(Hash32, u64)>,
        max_rollback: u64,
        allow_genesis_anchor: bool,
    ) -> Option<SwitchPlan> {
        let new_chain = self.walk_chain_back(new_tip_hash);
        if new_chain.is_empty() {
            return None;
        }
        let new_chain_set: HashSet<&Hash32> = new_chain.iter().collect();
        let intersection_idx = self
            .selected_chain
            .iter()
            .rposition(|h| new_chain_set.contains(h));

        let (intersection, intersection_slot, rollback, apply) = match intersection_idx {
            Some(idx) => {
                let intersection_hash = self.selected_chain[idx];
                // The intersection is by construction in `selected_chain`, and
                // every block on the selected chain must be in `self.blocks`.
                // If the slot lookup fails the VolatileDB is internally
                // inconsistent — refuse the switch rather than fabricate a slot.
                let Some(intersection_slot) = self.blocks.get(&intersection_hash).map(|b| b.slot)
                else {
                    warn!(
                        hash = %intersection_hash,
                        "VolatileDB: intersection block present in selected_chain but \
                         missing from blocks map — refusing switch (store but don't change)"
                    );
                    return None;
                };
                let rollback: Vec<Hash32> = self
                    .selected_chain
                    .range((idx + 1)..)
                    .rev()
                    .copied()
                    .collect();
                let intersection_pos_in_new =
                    new_chain.iter().position(|h| *h == intersection_hash);
                let apply: Vec<Hash32> = match intersection_pos_in_new {
                    Some(pos) => new_chain[(pos + 1)..].to_vec(),
                    None => new_chain.clone(),
                };
                (intersection_hash, intersection_slot, rollback, apply)
            }
            None => {
                // No volatile block of the new chain appears in our selected
                // chain.  Per Haskell `isReachable` (`Paths.hs`), the fork
                // may still be reachable if its ancestry terminates at the
                // *immutable tip* — i.e., the oldest volatile block on the
                // fork has a `prev_hash` equal to the immutable-tip hash.
                // This is the `AF.Empty anchor` match in Haskell: the
                // volatile fragment is fully consumed and the reverse walk's
                // stopping hash matches the anchor (immutable tip).  In that
                // case, the common ancestor IS the immutable tip, rollback
                // is the entire selected_chain (≤ k by construction), and
                // apply is the entire new_chain.
                let new_root_prev = new_chain
                    .first()
                    .and_then(|h| self.blocks.get(h))
                    .map(|b| b.prev_hash);
                // #1057 half A: a fork rooted at GENESIS is reachable when the
                // ledger is at Origin.
                //
                // `Hash32::ZERO` is dugite's canonical Origin parent (the encoder
                // maps it to CBOR `null` == Haskell `PrevHash = GenesisHash`).
                // Upstream needs no arm here at all: `AnchorGenesis` is a
                // first-class constructor of `Anchor blk` and `Paths.hs::isReachable`
                // matches it directly. dugite models the anchor as
                // `Option<(Hash32, u64)>`, so with nothing flushed the anchor is
                // `None` and a genesis-rooted fork looked unreachable — which is
                // half of why a node with any block of its own never rejoined a
                // chain diverging at genesis.
                //
                // `allow_genesis_anchor` is NOT optional politeness. Emitting this
                // plan when the ledger is NOT at Origin asks chain selection to roll
                // the ledger back to Origin, and that aborts ("Rollback target
                // outside LedgerSeq volatile window AND no canonical snapshot
                // available"), moving the wedge from BlockFetch to the ledger. That
                // was implemented, measured live at block 4 against a network at 84,
                // and REVERTED. Unit tests on this function all passed while it was
                // wrong, because nothing drove the plan through the ledger.
                // This arm yields the (intersection, slot, rollback, apply) TUPLE
                // rather than returning a `SwitchPlan` directly. Returning early
                // here skipped everything after the match — the Ouroboros
                // k-finality `max_rollback` cap and the `selected_chain` rewrite — so
                // the plan was handed out while the VolatileDB still pointed at the old tip, and a rollback deeper
                // than k would have bypassed its own guard. Caught by
                // `test_switch_chain_genesis_anchor_requires_ledger_at_origin`
                // asserting the resulting tip, not just the returned plan.
                //
                // The k cap applying here is correct, not incidental: a rollback
                // deeper than k is protocol-impossible, and it matches ChainSync's
                // own "local chain is within k blocks of genesis" condition for
                // accepting the Origin intersection in the first place.
                // `unknown_prev` guard: `Hash32::ZERO` is overloaded inside this very
                // module — a legacy 56-byte WAL entry is recovered with ZERO as a
                // stand-in for a parent it never stored. Without this check, a
                // pre-upgrade WAL plus an empty ImmutableDB plus an anchor at Origin
                // (all three co-occur on a young upgraded node, and the last two are
                // exactly the regime this arm exists to serve) would let the backward
                // walk stop at a legacy entry and be read as "roots at genesis",
                // authorising a full-volatile rollback for a fork that does not.
                let root_prev_is_known_genesis = new_chain
                    .first()
                    .zip(new_root_prev)
                    .is_some_and(|(root, prev)| self.is_genesis_parent(root, &prev));
                // Only while the ImmutableDB is empty: afterwards the current
                // chain is anchored at its tip, and no fork from genesis is
                // reachable, whatever the ledger could do.
                if allow_genesis_anchor && immutable_anchor.is_none() && root_prev_is_known_genesis
                {
                    let rollback: Vec<Hash32> = self.selected_chain.iter().rev().copied().collect();
                    let apply: Vec<Hash32> = new_chain.clone();
                    debug!(
                        new_tip = %new_tip_hash,
                        rollback_count = rollback.len(),
                        apply_count = apply.len(),
                        "VolatileDB: fork anchors at GENESIS and the ledger is at \
                         Origin — switching via full-volatile rollback (#1057)"
                    );
                    (Hash32::ZERO, 0, rollback, apply)
                } else {
                    match (immutable_anchor, new_root_prev) {
                        (Some((anchor_hash, anchor_slot)), Some(prev)) if anchor_hash == prev => {
                            let rollback: Vec<Hash32> =
                                self.selected_chain.iter().rev().copied().collect();
                            let apply: Vec<Hash32> = new_chain.clone();
                            debug!(
                                new_tip = %new_tip_hash,
                                anchor = %anchor_hash,
                                anchor_slot,
                                rollback_count = rollback.len(),
                                apply_count = apply.len(),
                                "VolatileDB: fork anchors at immutable tip — \
                                 switching via full-volatile rollback"
                            );
                            (anchor_hash, anchor_slot, rollback, apply)
                        }
                        _ => {
                            // Truly unreachable: the fork's ancestry does not connect
                            // to our current volatile chain or its anchor.  Leave
                            // `selected_chain` untouched; the block stays in
                            // VolatileDB inert.
                            //
                            // Diagnostic instrumentation (Bug J, 2026-05-16): log the
                            // full shape of both chains and the anchor.  This lets us
                            // distinguish the three plausible failure modes:
                            //   1. walk_chain_back stopped at a too-shallow block
                            //      (its first prev_hash is some peer block already
                            //      flushed to immutable, not the immutable tip).
                            //   2. selected_chain is shorter than expected because
                            //      our own forges drifted past the volatile window.
                            //   3. immutable_anchor is None when it shouldn't be
                            //      (e.g., we never flushed but should have).
                            warn!(
                                new_tip = %new_tip_hash,
                                new_tip_slot = self.blocks.get(new_tip_hash).map(|b| b.slot).unwrap_or(0),
                                new_tip_block_no = self.blocks.get(new_tip_hash).map(|b| b.block_no).unwrap_or(0),
                                new_chain_len = new_chain.len(),
                                new_chain_first = ?new_chain.first().map(|h| h.to_hex()),
                                new_chain_first_slot = ?new_chain.first().and_then(|h| self.blocks.get(h)).map(|b| b.slot),
                                new_chain_first_block_no = ?new_chain.first().and_then(|h| self.blocks.get(h)).map(|b| b.block_no),
                                new_root_prev = ?new_root_prev.map(|h| h.to_hex()),
                                selected_len = self.selected_chain.len(),
                                selected_first = ?self.selected_chain.front().map(|h| h.to_hex()),
                                selected_first_slot = ?self.selected_chain.front().and_then(|h| self.blocks.get(h)).map(|b| b.slot),
                                selected_first_block_no = ?self.selected_chain.front().and_then(|h| self.blocks.get(h)).map(|b| b.block_no),
                                selected_last = ?self.selected_chain.back().map(|h| h.to_hex()),
                                selected_last_slot = ?self.selected_chain.back().and_then(|h| self.blocks.get(h)).map(|b| b.slot),
                                selected_last_block_no = ?self.selected_chain.back().and_then(|h| self.blocks.get(h)).map(|b| b.block_no),
                                immutable_anchor_hash = ?immutable_anchor.map(|(h, _)| h.to_hex()),
                                immutable_anchor_slot = ?immutable_anchor.map(|(_, s)| s),
                                // #1057: the two facts that decide whether the
                                // genesis arm above could have fired. Without them
                                // this line cannot distinguish "the root is not
                                // genesis" from "the root IS genesis but the ledger
                                // could not roll back to it", and three live runs
                                // were spent guessing between exactly those.
                                root_is_genesis = root_prev_is_known_genesis,
                                allow_genesis_anchor,
                                "VolatileDB: fork unreachable — no common anchor (Haskell: isReachable = Nothing)"
                            );
                            return None;
                        }
                    }
                }
            }
        };

        // Ouroboros k-finality: never adopt a fork requiring a rollback deeper
        // than `k`.  Checked BEFORE any mutation of `selected_chain`,
        // so a refused switch is a true no-op (StoreButDontChange).
        // See the doc comment on this fn for why this explicit cap is required
        // in dugite (VolatileDB retains > k blocks, unlike Haskell's k-capped
        // getCurrentChain).
        if rollback.len() as u64 > max_rollback {
            warn!(
                rollback_depth = rollback.len(),
                max_rollback,
                intersection_slot,
                new_tip = %new_tip_hash,
                new_tip_slot = self.blocks.get(new_tip_hash).map(|b| b.slot).unwrap_or(0),
                "VolatileDB: fork requires rollback beyond k — refusing switch \
                 (Ouroboros k-finality; Haskell treats deeper rollback as impossible)"
            );
            return None;
        }

        // The blocks rolled back stay stored until the ImmutableDB has passed
        // their slot ([`Self::collect_garbage`]). They are valid, and the next
        // block on them brings them back: only a candidate that contains the added
        // block is looked at, and it needs every block down to the selection.

        if let Some(idx) = intersection_idx {
            self.selected_chain.truncate(idx + 1);
        } else {
            self.selected_chain.clear();
        }
        self.selected_chain.extend(&apply);

        self.block_no_index.clear();
        for h in &self.selected_chain {
            if let Some(block) = self.blocks.get(h) {
                self.block_no_index.insert(block.block_no, *h);
            }
        }
        self.recompute_tip();

        info!(
            rollback_count = rollback.len(),
            apply_count = apply.len(),
            selected_len = self.selected_chain.len(),
            "VolatileDB: chain switch"
        );

        Some(SwitchPlan {
            intersection,
            intersection_slot,
            rollback,
            apply,
        })
    }

    /// Whether the chain ending in `cand` ranks above the one ending in `best`,
    /// for two tips of the same block number. Recovery has no current chain, so
    /// this is the ranking of candidates, `compareAnchoredFragments`. A tip that
    /// does not decode ranks below one that does: it could not be applied.
    fn ranks_above(&mut self, cand: &Hash32, best: &Hash32) -> bool {
        match (self.view_of(best), self.view_of(cand)) {
            (Some(best), Some(cand)) => best.compare(&cand) == std::cmp::Ordering::Less,
            (None, Some(_)) => true,
            (_, None) => false,
        }
    }

    /// Whether a block whose recorded parent is `prev` follows GENESIS: the one
    /// place that decides it, for restart selection and for `switch_chain`'s
    /// genesis anchor.
    ///
    /// True for a KNOWN parent that is `Hash32::ZERO` (a Shelley-only chain: the
    /// null previous hash) or one of the configured genesis parents (a Byron
    /// chain: the Byron genesis hash on the epoch-0 EBB). A legacy WAL entry
    /// carries `ZERO` only as a stand-in for a parent it never stored
    /// (`unknown_prev`), and is never a genesis root.
    pub fn is_genesis_parent(&self, block: &Hash32, prev: &Hash32) -> bool {
        !self.unknown_prev.contains(block)
            && (*prev == Hash32::ZERO || self.genesis_parents.contains(prev))
    }

    /// Declare the genesis parents of this chain (see [`Self::is_genesis_parent`])
    /// and whether the ImmutableDB is empty, which anchors selection at genesis.
    /// Re-selects, so the declaration takes effect on what is already stored.
    pub fn set_genesis_anchor(&mut self, genesis_parents: Vec<Hash32>, immutable_is_empty: bool) {
        self.genesis_parents = genesis_parents;
        self.anchor = if immutable_is_empty {
            SelectionAnchor::Genesis
        } else {
            SelectionAnchor::AnyRoot
        };
        if !self.blocks.is_empty() {
            self.rebuild_selected_chain();
        }
    }

    /// The configured genesis parents (see [`Self::is_genesis_parent`]), besides
    /// the Shelley null prev hash.
    pub fn genesis_parents(&self) -> &[Hash32] {
        &self.genesis_parents
    }

    /// The ImmutableDB's tip is `immutable_tip`, in `slot`: from now on a selection starts
    /// after it. What is selected already stays; see
    /// [`Self::reselect_selected_chain`].
    pub fn anchor_at(&mut self, slot: SlotNo, immutable_tip: Hash32) {
        self.anchor_visible_chain_at(&immutable_tip);
        self.visible_anchor = Point::Specific(slot, immutable_tip);
        self.anchor = SelectionAnchor::ImmutableTip(immutable_tip);
    }

    /// Whether stored blocks exist but none is a candidate root under the
    /// genesis anchor (a configuration that names no genesis parent for a chain
    /// that starts with one).
    pub fn genesis_anchor_has_no_root(&self) -> bool {
        self.anchor == SelectionAnchor::Genesis
            && !self.blocks.is_empty()
            && !self
                .blocks
                .iter()
                .any(|(h, b)| self.is_genesis_parent(h, &b.prev_hash))
    }

    /// Select again among the blocks now stored, from the current anchor.
    ///
    /// `VolatileDB::open` selects before `ChainDB::open` can say where a chain has
    /// to start ([`Self::anchor_at`]).
    pub fn reselect_selected_chain(&mut self) {
        self.rebuild_selected_chain();
    }

    /// [`Self::reselect_selected_chain`] among the chains without a block of `skip`
    /// (`ignoreInvalidSuc`, `ignoreParkedCertRBSuc`).
    pub(crate) fn reselect_without(&mut self, skip: &HashSet<Hash32>) {
        self.rebuild_selected_chain_without(skip);
    }

    /// The first block of the selected chain that is in `hashes`.
    pub(crate) fn first_selected_of(&self, hashes: &HashSet<Hash32>) -> Option<Hash32> {
        let mut selected = self.selected_chain.iter();
        selected.find(|hash| hashes.contains(*hash)).copied()
    }

    /// Re-select the chain exactly as Haskell's initial chain selection does
    /// (ouroboros-consensus 5.5.0.0, `Storage/ChainDB/Impl/ChainSel.hs`
    /// `initialChainSelection`, L130-181, `sortCandidates`, L1148, and
    /// `Paths.maximalCandidates`, `Paths.hs` L85-98).
    ///
    /// Candidates are the maximal paths from the successors of the anchor
    /// ([`SelectionAnchor`]), enumerated depth-first with each block's successors
    /// in `Set.toList` order, which is ascending hash. The candidates are then ordered by the
    /// unrestricted chain order (`compareAnchoredFragments`: block number, then
    /// [`Self::ranks_above`]) with a STABLE sort, best first, and the head
    /// wins. On a full tie the first enumerated candidate therefore wins. There
    /// is no arrival-order, depth or hash tiebreak beyond that enumeration.
    ///
    /// Scanning in enumeration order and replacing only for a strictly better
    /// candidate is the head of that stable sort wherever the order is
    /// transitive. It is not when a Byron tip is among candidates of one
    /// height: Byron has no preference against a later era, while two later
    /// tips are ordered by `comparePraos`. With three or more such candidates,
    /// which only a volatile window across the Byron-to-Shelley boundary can
    /// hold, the head of Haskell's `sortBy` can be another candidate than the
    /// one this scan keeps. Not reproduced here.
    fn rebuild_selected_chain(&mut self) {
        self.rebuild_selected_chain_without(&HashSet::new());
    }

    fn rebuild_selected_chain_without(&mut self, skip: &HashSet<Hash32>) {
        let mut roots: Vec<Hash32> = self
            .blocks
            .iter()
            .filter(|(h, b)| match &self.anchor {
                SelectionAnchor::ImmutableTip(tip) => b.prev_hash == *tip,
                SelectionAnchor::Genesis => self.is_genesis_parent(h, &b.prev_hash),
                SelectionAnchor::AnyRoot => !self.blocks.contains_key(&b.prev_hash),
            })
            .map(|(h, _)| *h)
            .filter(|h| !skip.contains(h))
            .collect();
        roots.sort();
        let mut best_chain: Vec<Hash32> = Vec::new();
        let mut best_block_no: u64 = 0;
        let mut best_tip_hash: Option<Hash32> = None;
        // Depth-first, children in ascending hash order. A hash is expanded once
        // per path (cycle guard); a block with no stored child ends a candidate.
        let mut stack: Vec<std::vec::IntoIter<Hash32>> = vec![roots.into_iter()];
        let mut path: Vec<Hash32> = Vec::new();
        while let Some(top) = stack.last_mut() {
            let Some(next) = top.next() else {
                stack.pop();
                path.pop();
                continue;
            };
            if path.contains(&next) {
                continue;
            }
            let mut children: Vec<Hash32> = self
                .successors
                .get(&next)
                .map(|s| {
                    s.iter()
                        .filter(|c| self.blocks.contains_key(*c) && !skip.contains(*c))
                        .copied()
                        .collect()
                })
                .unwrap_or_default();
            if children.is_empty() {
                // A leaf: `path` + `next` is a maximal candidate.
                let tip_block_no = self.blocks.get(&next).map_or(0, |b| b.block_no);
                let better = match best_tip_hash {
                    None => true,
                    Some(_) if tip_block_no > best_block_no => true,
                    Some(best) if tip_block_no == best_block_no => self.ranks_above(&next, &best),
                    Some(_) => false,
                };
                if better {
                    best_chain = self.walk_chain_back(&next);
                    best_block_no = tip_block_no;
                    best_tip_hash = Some(next);
                }
                continue;
            }
            children.sort();
            path.push(next);
            stack.push(children.into_iter());
        }
        self.selected_chain = best_chain.into();
        self.block_no_index.clear();
        for h in &self.selected_chain {
            if let Some(block) = self.blocks.get(h) {
                self.block_no_index.insert(block.block_no, *h);
            }
        }
        self.recompute_tip();
    }

    /// The ImmutableDB tip is now at `slot`: garbage-collect up to it after
    /// [`GC_DELAY`]. Calls within [`GC_INTERVAL`] share one collection.
    pub fn schedule_gc(&mut self, slot: u64) {
        self.schedule_gc_at(slot, Instant::now());
    }

    fn schedule_gc_at(&mut self, slot: u64, now: Instant) {
        match self.gc_schedule.back_mut() {
            Some((due, last)) if *due >= now + GC_DELAY => *last = slot.max(*last),
            _ => self
                .gc_schedule
                .push_back((now + GC_DELAY + GC_INTERVAL, slot)),
        }
    }

    /// Whether [`Self::collect_garbage`] has something to do.
    pub fn gc_is_due(&self) -> bool {
        self.gc_schedule
            .front()
            .is_some_and(|(due, _)| *due <= Instant::now())
    }

    /// Run the collections that are due: delete every block, of any fork, from
    /// before the slot the ImmutableDB tip had when they were scheduled. Returns
    /// the number of blocks deleted.
    ///
    /// This is `garbageCollectBlocks` (`ChainDB/Impl/Background.hs`) and
    /// `VolatileDB.garbageCollect` (`VolatileDB/API.hs`) in ouroboros-consensus
    /// 5.5.0.0. A fork is not deleted for having lost: it can win again until the
    /// ImmutableDB has passed it. "Before" and not "at", because a Byron EBB
    /// shares its slot with the block that follows it.
    ///
    /// # How many fork blocks can there be
    ///
    /// There is no limit by number or by size, here or in Haskell: a block stays
    /// until the ImmutableDB tip has passed its slot, however many there are. All of
    /// them are in memory, whole. What limits them is outside this type:
    ///
    /// * BlockFetch asks only for a chain that chain selection would prefer over ours
    ///   and that leaves it at most k blocks from its tip, so a fork block was on a
    ///   better chain than ours when it was asked for. A second block of the same
    ///   issuer for the same slot is no better than the first, unless its operational
    ///   certificate has a higher number.
    /// * A block at or below the block number of the ImmutableDB tip is not stored.
    /// * The tip moves with the copies to the ImmutableDB, which keep the newest
    ///   `DUGITE_VOLATILE_RETAIN` blocks of the selected chain back (10,000, or k if
    ///   that is more). A fork block is deleted 60 to 70 seconds after the copy that
    ///   passes it. While our chain does not grow, nothing is copied or deleted.
    ///
    /// Haskell deletes whole files of up to 1,000 blocks, and never the one it writes
    /// to (`garbageCollectImpl`, `VolatileDB/Impl.hs`). Here each block goes alone.
    ///
    /// The WAL keeps the entries until they take up the slack above the blocks
    /// that are left. If they are replayed first,
    /// [`Self::prune_unreachable_from`] drops them at open.
    pub fn collect_garbage(&mut self) -> usize {
        let now = Instant::now();
        let mut before = None;
        while let Some((due, slot)) = self.gc_schedule.front() {
            if *due > now {
                break;
            }
            before = before.max(Some(*slot));
            self.gc_schedule.pop_front();
        }
        let Some(before) = before else {
            return 0;
        };
        let mut old: Vec<Hash32> = self
            .slot_index
            .range(..before)
            .flat_map(|(_, hashes)| hashes.iter().copied())
            .collect();
        // Never what is served. A visible block descends from the ImmutableDB's tip, so its
        // slot is not before: this only matters if some other rule is broken.
        let is_old = |hash: &&Hash32| self.blocks.get(*hash).is_some_and(|b| b.slot < before);
        let served: HashSet<Hash32> = self.visible_blocks().take_while(is_old).copied().collect();
        if !served.is_empty() {
            let blocks = served.len();
            error!(
                blocks,
                before, "Visible chain: blocks of it were to be garbage-collected"
            );
            old.retain(|hash| !served.contains(hash));
        }
        if !old.is_empty() {
            self.remove_blocks_in_memory(&old);
            debug!(removed = old.len(), before, "VolatileDB: garbage collected");
        }
        // The last compaction wrote blocks that have been flushed or deleted since,
        // so its floor is too high by now.
        let entry = |b: &VolatileBlock| (WAL_HEADER_SIZE + b.cbor.len() + 4) as u64;
        let live = self.blocks.values().map(entry).sum();
        self.wal_size_floor = self.wal_size_floor.min(live);
        self.maybe_compact_wal();
        old.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(byte: u8) -> Hash32 {
        Hash32::from_bytes([byte; 32])
    }

    /// What a kill during a write leaves is told from damage, and the blocks that
    /// are lost are counted.
    #[test]
    fn the_damage_in_the_log_is_described() {
        let dir = tempfile::tempdir().unwrap();
        let hash = |n: u8| Hash32::from_bytes([n; 32]);
        let mut db = VolatileDB::open(dir.path(), Durability::NoImmutableStore).unwrap();
        for n in 1..=4u8 {
            db.add_block(hash(n), n.into(), n.into(), hash(n - 1), vec![n; 50]);
        }
        drop(db);
        let wal = dir.path().join(WAL_FILENAME);
        let whole = fs::read(&wal).unwrap();
        let entry = whole.len() / 4;
        let after = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut data = whole.clone();
            edit(&mut data);
            fs::write(&wal, data).unwrap();
            let (entries, damage) = replay_wal(&wal).unwrap();
            let damage = damage.map(|d| (d.blocks, d.unfinished_write));
            (entries.len(), damage)
        };
        assert_eq!(after(&|_| {}), (4, None));
        for cut in 1..entry {
            let left = whole.len() - cut;
            assert_eq!(after(&|d| d.truncate(left)), (3, Some((1, true))), "{cut}");
        }
        // The magic, the length, the block and the CRC32 of each entry.
        for n in 0..4 {
            for at in [0, 84, 100, entry - 1] {
                let found = after(&|d| d[n * entry + at] ^= 1);
                let unfinished = n == 3 && at == 84;
                if n > 0 || at > 84 {
                    assert_eq!(found, (n, Some((4 - n, unfinished))), "entry {n} byte {at}");
                }
            }
        }
        assert_eq!(after(&|d| d.extend([0; 40])), (4, Some((1, false))));
    }

    /// Damage in the log ends it there: what is written after the start must be
    /// readable at the next one, not hidden behind the damaged entry.
    #[test]
    fn blocks_written_after_a_damaged_entry_survive_the_next_start() {
        for torn in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let hash = |n: u8| Hash32::from_bytes([n; 32]);
            let open = || VolatileDB::open(dir.path(), Durability::NoImmutableStore).unwrap();
            let add = |db: &mut VolatileDB, n: u8| {
                db.add_block(hash(n), n.into(), n.into(), hash(n - 1), vec![n; 50]);
            };
            let mut db = open();
            (1..=3).for_each(|n| add(&mut db, n));
            drop(db);
            let wal = dir.path().join(WAL_FILENAME);
            let mut data = fs::read(&wal).unwrap();
            let third = data.len() / 3 * 2;
            if torn {
                data.truncate(third + 60);
            } else {
                data[third + 100] ^= 1;
            }
            fs::write(&wal, data).unwrap();

            let mut db = open();
            assert_eq!(db.len(), 2, "torn {torn}: up to the damage");
            add(&mut db, 3);
            add(&mut db, 4);
            drop(db);
            assert_eq!(open().len(), 4, "torn {torn}: every block is read again");
        }
    }

    #[test]
    fn prune_unreachable_keeps_what_follows_a_gap() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        let anchor = h(0xAA); // immutable tip (not in volatile)
                              // Connected chain: anchor <- b1 <- b2, plus fork f1 off anchor.
        db.add_block(h(1), 101, 11, anchor, b"b1".to_vec());
        db.add_block(h(2), 102, 12, h(1), b"b2".to_vec());
        db.add_block(h(9), 101, 11, anchor, b"f1".to_vec());
        // Gap: o1's parent (h(5)) was lost in the crash; o2 builds on o1.
        db.add_block(h(6), 110, 15, h(5), b"o1".to_vec());
        db.add_block(h(7), 111, 16, h(6), b"o2".to_vec());

        // Anchor (immutable tip) at slot 100: the gap suffix is above it.
        let pruned = db.prune_unreachable_from(&anchor, 100);
        assert_eq!(
            pruned,
            UnreachablePrune {
                at_or_below_anchor: 0,
                above_anchor: 2
            },
            "the two blocks after the gap are counted as disconnected"
        );
        assert_eq!(db.len(), 5, "and nothing is removed");
        assert!(db.get_block(&h(1)).is_some());
        assert!(db.get_block(&h(2)).is_some());
        assert!(db.get_block(&h(9)).is_some(), "connected fork survives");
        assert!(db.get_block(&h(6)).is_some());
        assert!(db.get_block(&h(7)).is_some());

        // The higher chain after the gap is no candidate from the anchor.
        db.anchor_at(SlotNo(0), anchor);
        db.reselect_selected_chain();
        assert_eq!(db.selected_chain, [h(1), h(2)]);
        // With nothing after the anchor, nothing is selected.
        db.anchor_at(SlotNo(0), h(0xBB));
        db.reselect_selected_chain();
        assert_eq!((db.selected_chain.len(), db.get_tip()), (0, None));
        assert_eq!(db.len(), 5);
    }

    /// A fully connected volatile chain is untouched.
    #[test]
    fn prune_unreachable_noop_when_fully_connected() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        let anchor = h(0xAA);
        db.add_block(h(1), 101, 11, anchor, b"b1".to_vec());
        db.add_block(h(2), 102, 12, h(1), b"b2".to_vec());
        assert_eq!(db.prune_unreachable_from(&anchor, 100).total(), 0);
        assert_eq!(db.len(), 2);
    }

    /// Everything unreachable (anchor unknown to the volatile set): all kept
    /// above the anchor's slot, all removed at or below it. ChainDB only invokes the prune when an immutable tip exists,
    /// so the fresh-node genesis case never reaches this path.
    #[test]
    fn prune_unreachable_of_a_fully_disconnected_set_goes_by_slot() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(6), 110, 15, h(5), b"o1".to_vec());
        db.add_block(h(7), 111, 16, h(6), b"o2".to_vec());
        assert_eq!(db.prune_unreachable_from(&h(0xAA), 100).above_anchor, 2);
        assert_eq!(db.len(), 2);
        let passed_one = db.prune_unreachable_from(&h(0xAA), 110);
        assert_eq!(passed_one.at_or_below_anchor, 1);
        assert!(!db.has_block(&h(6)) && db.has_block(&h(7)));
    }

    /// Same-slot Byron EBB cases at the `<=` boundary. An EBB precedes the
    /// main block that shares its slot. (i) Anchor is an EBB: its same-slot
    /// main-block child is reached by the walk, kept and not counted.
    /// (ii) Anchor is a main block: its stale same-slot parent EBB is pruned
    /// and counted as at-or-below garbage, not as disconnected.
    #[test]
    fn prune_unreachable_same_slot_ebb_both_directions() {
        // (i) The immutable tip is an EBB at slot 200.
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        let ebb = h(0xE0);
        db.add_block(ebb, 200, 20, h(0xD0), b"ebb".to_vec()); // replayed tip copy
        db.add_block(h(0xE1), 200, 20, ebb, b"main".to_vec()); // same-slot child
        db.add_block(h(0xE2), 201, 21, h(0xE1), b"next".to_vec());
        let pruned = db.prune_unreachable_from(&ebb, 200);
        assert_eq!(
            pruned,
            UnreachablePrune {
                at_or_below_anchor: 1,
                above_anchor: 0
            },
            "only the replayed EBB tip copy is garbage"
        );
        assert!(db.has_block(&h(0xE1)), "same-slot main child is kept");
        assert!(db.has_block(&h(0xE2)));
        assert!(!db.has_block(&ebb));

        // (ii) The immutable tip is the main block at slot 200; its parent
        // EBB at the same slot is a stale replayed ancestor.
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        let main = h(0xE1);
        db.add_block(ebb, 200, 20, h(0xD0), b"ebb".to_vec());
        db.add_block(main, 200, 20, ebb, b"main".to_vec()); // replayed tip copy
        db.add_block(h(0xE2), 201, 21, main, b"next".to_vec());
        let pruned = db.prune_unreachable_from(&main, 200);
        assert_eq!(
            pruned,
            UnreachablePrune {
                at_or_below_anchor: 2,
                above_anchor: 0
            },
            "the parent EBB and the tip copy are garbage, not disconnected"
        );
        assert!(!db.has_block(&ebb), "the stale parent EBB is pruned");
        assert!(db.has_block(&h(0xE2)), "the connected child is kept");
        assert_eq!(db.len(), 1);
    }

    /// The prune goes by slot against the anchor: stale copies of
    /// already-immutable blocks (the anchor block itself included) and dead
    /// forks below the anchor are removed; blocks ABOVE the anchor that fail to
    /// connect are reported as disconnected and kept, like every reachable one.
    #[test]
    fn prune_unreachable_splits_garbage_from_disconnected() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Immutable tip at slot 100.
        let anchor = h(0xAA);
        // Stale replayed ancestors: a1 <- anchor (the anchor itself is
        // replayed too).
        db.add_block(h(0xA1), 99, 9, h(0xA0), b"a1".to_vec());
        db.add_block(anchor, 100, 10, h(0xA1), b"anchor".to_vec());
        // A dead fork below the anchor.
        db.add_block(h(0xF1), 98, 9, h(0xA0), b"dead".to_vec());
        // Connected suffix.
        db.add_block(h(1), 101, 11, anchor, b"b1".to_vec());
        // Disconnected suffix above the anchor (parent h(5) missing).
        db.add_block(h(6), 110, 15, h(5), b"o1".to_vec());

        let pruned = db.prune_unreachable_from(&anchor, 100);
        assert_eq!(
            pruned,
            UnreachablePrune {
                at_or_below_anchor: 3,
                above_anchor: 1
            }
        );
        assert_eq!(db.len(), 2);
        assert!(db.has_block(&h(1)), "the connected block survives");
        assert!(db.has_block(&h(6)), "so does the disconnected one");
    }

    /// A Byron EBB and the first main block of an epoch share an absolute
    /// slot; the selected-chain successor lookup must step from the EBB to
    /// the same-slot main block, which the slot-keyed
    /// `get_next_block_after_slot` cannot express.
    #[test]
    fn get_next_block_after_point_steps_through_same_slot_pair() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // pred(slot 99, block 5) <- ebb(slot 100, block 5) <- main(slot 100, block 6)
        db.add_block(h(1), 99, 5, h(0), b"pred".to_vec());
        db.add_block(h(2), 100, 5, h(1), b"ebb_".to_vec());
        db.add_block(h(3), 100, 6, h(2), b"main".to_vec());

        let (s, hash, cbor) = db
            .get_next_block_after_point(&h(1))
            .expect("ebb after pred");
        assert_eq!((s, hash), (100, h(2)));
        assert_eq!(cbor, b"ebb_");

        let (s, hash, cbor) = db
            .get_next_block_after_point(&h(2))
            .expect("same-slot main after ebb");
        assert_eq!((s, hash), (100, h(3)));
        assert_eq!(cbor, b"main");

        // Tip has no successor; unknown cursor has no successor.
        assert!(db.get_next_block_after_point(&h(3)).is_none());
        assert!(db.get_next_block_after_point(&h(99)).is_none());
    }

    /// A fork block stored off the selected chain has no selected-chain
    /// successor.
    #[test]
    fn get_next_block_after_point_ignores_fork_cursor() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 10, 1, h(0), b"a".to_vec());
        db.add_block(h(2), 20, 2, h(1), b"b".to_vec());
        // Fork block at the same height, not extending the tip.
        db.add_block(h(9), 20, 2, h(1), b"fork".to_vec());
        assert!(db.get_next_block_after_point(&h(9)).is_none());
    }

    /// The incrementally-maintained `leaves` set must always equal the
    /// brute-force {blocks with no successors} across an arbitrary sequence of
    /// adds, single/batch/slot removals and clears.  A deterministic LCG drives
    /// the operation mix so failures are reproducible.  This guards every
    /// `note_leaf_removal` call site and the `insert_block_internal`
    /// maintenance; `get_all_fork_tips`'s own `debug_assert` additionally
    /// guards the live sync paths in every other test.
    #[test]
    fn leaves_set_matches_bruteforce_under_random_ops() {
        fn hn(n: u32) -> Hash32 {
            let mut b = [0u8; 32];
            b[0..4].copy_from_slice(&n.to_le_bytes());
            b[4] = 0xAB; // keep distinct from the all-zero genesis sentinel
            Hash32::from_bytes(b)
        }
        fn brute(db: &VolatileDB) -> std::collections::HashSet<Hash32> {
            db.blocks
                .keys()
                .filter(|hh| db.successors.get(*hh).is_none_or(|s| s.is_empty()))
                .copied()
                .collect()
        }
        let mut rng: u64 = 0x1234_5678_9abc_def0;
        let next = |rng: &mut u64| -> u32 {
            *rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (*rng >> 33) as u32
        };

        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        let mut counter: u32 = 1;

        for step in 0..6000u32 {
            let op = next(&mut rng) % 100;
            let span = counter.max(1);
            if op < 55 {
                // Parent selection stresses leaf maintenance three ways:
                //  - ZERO genesis sentinel (fresh root leaf),
                //  - an already-added hash (normal in-order extension),
                //  - a FUTURE, not-yet-added hash (out-of-order arrival: the
                //    child lands before its parent — common when a fork is
                //    streamed from a different peer; the parent, when later
                //    added, must NOT be counted as a leaf since it already has
                //    a successor).
                let roll = next(&mut rng) % 8;
                let prev = if roll == 0 {
                    Hash32::ZERO
                } else if roll == 1 {
                    hn(counter + 1 + next(&mut rng) % 64) // future parent
                } else {
                    hn(1 + next(&mut rng) % span)
                };
                let hash = hn(counter);
                let s = counter as u64;
                db.add_block(hash, s, s, prev, vec![]);
                counter += 1;
            } else if op < 75 {
                db.remove_block(&hn(1 + next(&mut rng) % span));
            } else if op < 88 {
                let k = 1 + next(&mut rng) % 6;
                let subset: Vec<Hash32> = (0..k).map(|_| hn(1 + next(&mut rng) % span)).collect();
                db.remove_blocks_by_hashes(&subset).unwrap();
            } else if op < 97 {
                let slot = next(&mut rng) as u64 % (counter as u64 + 2);
                db.remove_blocks_up_to_slot(slot);
            } else {
                db.clear();
            }
            assert_eq!(
                brute(&db),
                db.leaves,
                "leaves diverged from brute-force at step {step} (counter={counter})"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Core in-memory behaviour
    // -----------------------------------------------------------------------

    #[test]
    fn test_add_get_block() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"block1".to_vec());

        assert!(db.has_block(&h(1)));
        assert!(!db.has_block(&h(2)));
        assert_eq!(db.get_block_cbor(&h(1)).unwrap(), b"block1");
        assert_eq!(db.len(), 1);
        assert_eq!(db.get_tip(), Some((100, h(1), 10)));
    }

    #[test]
    fn test_rollback_truncates_selected_chain() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

        let removed = db.rollback_to_point(100, Some(&h(1)));
        assert_eq!(removed.len(), 2);
        assert!(db.has_block(&h(1)));
        assert!(db.has_block(&h(2))); // Non-destructive: still in store
        assert!(db.has_block(&h(3))); // Non-destructive: still in store
        assert_eq!(db.selected_chain_len(), 1);
        assert_eq!(db.get_tip(), Some((100, h(1), 10)));
    }

    #[test]
    fn test_fork_two_blocks_same_slot() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 100, 10, h(0), b"b2_fork".to_vec());

        assert!(db.has_block(&h(1)));
        assert!(db.has_block(&h(2)));
        assert_eq!(db.len(), 2);
    }

    #[test]
    fn test_remove_blocks_up_to_slot() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

        let removed = db.remove_blocks_up_to_slot(200);
        assert_eq!(removed.len(), 2);
        assert!(!db.has_block(&h(1)));
        assert!(!db.has_block(&h(2)));
        assert!(db.has_block(&h(3)));
    }

    #[test]
    fn test_next_block_after_slot() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

        let (slot, hash, _) = db.get_next_block_after_slot(0).unwrap();
        assert_eq!(slot, 100);
        assert_eq!(hash, h(1));

        let (slot, _, _) = db.get_next_block_after_slot(100).unwrap();
        assert_eq!(slot, 200);

        assert!(db.get_next_block_after_slot(300).is_none());
    }

    #[test]
    fn test_get_block_by_number() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());

        let (slot, hash, cbor) = db.get_block_by_number(10).unwrap();
        assert_eq!(slot, 100);
        assert_eq!(hash, h(1));
        assert_eq!(cbor, b"b1");

        assert!(db.get_block_by_number(99).is_none());
    }

    #[test]
    fn test_clear() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());

        db.clear();
        assert!(db.is_empty());
        assert_eq!(db.get_tip(), None);
    }

    #[test]
    fn test_get_blocks_in_slot_range() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

        let blocks = db.get_blocks_in_slot_range(100, 200);
        assert_eq!(blocks.len(), 2);
    }

    // -----------------------------------------------------------------------
    // WAL tests — new 88-byte format
    // -----------------------------------------------------------------------

    #[test]
    fn test_wal_creation_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        // Create DB with WAL and add blocks
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"block1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"block2".to_vec());
            db.add_block(h(3), 300, 30, h(2), b"block3".to_vec());

            assert_eq!(db.len(), 3);
            assert!(db.has_block(&h(1)));
            assert!(db.has_block(&h(2)));
            assert!(db.has_block(&h(3)));
        }

        // Re-open: should replay WAL and recover all blocks
        {
            let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert_eq!(db.len(), 3);
            assert!(db.has_block(&h(1)));
            assert!(db.has_block(&h(2)));
            assert!(db.has_block(&h(3)));
            assert_eq!(db.get_block_cbor(&h(1)).unwrap(), b"block1");
            assert_eq!(db.get_block_cbor(&h(2)).unwrap(), b"block2");
            assert_eq!(db.get_block_cbor(&h(3)).unwrap(), b"block3");
            assert_eq!(db.get_tip(), Some((300, h(3), 30)));
        }
    }

    #[test]
    fn test_wal_prev_hash_survives_crash() {
        // Verify that prev_hash is correctly recovered after a simulated crash
        // (process exit without clean shutdown — WAL not rewritten).
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            // Chain: genesis(h0) -> b1(h1) -> b2(h2) -> b3(h3)
            db.add_block(h(1), 100, 10, h(0), b"block1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"block2".to_vec());
            db.add_block(h(3), 300, 30, h(2), b"block3".to_vec());
            // Drop without calling clear() — simulates a crash.
        }

        // Re-open and check prev_hash was recovered for each block.
        {
            let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert_eq!(db.len(), 3);

            let b1 = db.get_block(&h(1)).unwrap();
            assert_eq!(b1.prev_hash, h(0), "b1 prev_hash should be h(0)");

            let b2 = db.get_block(&h(2)).unwrap();
            assert_eq!(b2.prev_hash, h(1), "b2 prev_hash should be h(1)");

            let b3 = db.get_block(&h(3)).unwrap();
            assert_eq!(b3.prev_hash, h(2), "b3 prev_hash should be h(2)");
        }
    }

    #[test]
    fn test_wal_successors_map_after_recovery() {
        // After crash-recovery the successors map must reflect the
        // recovered prev_hash values so fork detection works correctly.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            // Two forks from h(1): h(2a) and h(2b)
            db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"b2a".to_vec());
            db.add_block(h(3), 200, 20, h(1), b"b2b_fork".to_vec());
            // Drop without shutdown — simulates crash.
        }

        {
            let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert_eq!(db.len(), 3);

            // Both fork blocks report h(1) as their parent.
            assert_eq!(db.get_block(&h(2)).unwrap().prev_hash, h(1));
            assert_eq!(db.get_block(&h(3)).unwrap().prev_hash, h(1));

            // The successors map for h(1) should contain both fork hashes.
            let succs = db.successors.get(&h(1)).cloned().unwrap_or_default();
            assert!(
                succs.contains(&h(2)),
                "successors of h(1) should include h(2)"
            );
            assert!(
                succs.contains(&h(3)),
                "successors of h(1) should include h(3)"
            );
        }
    }

    #[test]
    fn test_wal_truncation_on_flush() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        // Create DB, add blocks, then remove some (simulating flush)
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
            db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

            // Simulate flush: remove blocks up to slot 200
            db.remove_blocks_up_to_slot(200);
            assert_eq!(db.len(), 1);
            assert!(db.has_block(&h(3)));
        }

        // Re-open: WAL should only contain block 3
        {
            let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert_eq!(db.len(), 1);
            assert!(!db.has_block(&h(1)));
            assert!(!db.has_block(&h(2)));
            assert!(db.has_block(&h(3)));
            assert_eq!(db.get_block_cbor(&h(3)).unwrap(), b"b3");
            // prev_hash for h(3) must be preserved through rewrite
            assert_eq!(db.get_block(&h(3)).unwrap().prev_hash, h(2));
        }
    }

    // -----------------------------------------------------------------------
    // WAL corruption recovery tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_wal_corrupted_recovery_partial_write() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        // Write one valid new-format entry followed by a truncated entry
        {
            let mut file = File::create(&wal_path).unwrap();

            // Valid entry: slot=100, block_no=10, hash=h(1), prev_hash=h(0)
            let cbor = b"block1";
            file.write_all(&WAL_MAGIC).unwrap();
            file.write_all(&100u64.to_be_bytes()).unwrap();
            file.write_all(&10u64.to_be_bytes()).unwrap();
            file.write_all(h(1).as_bytes()).unwrap();
            file.write_all(h(0).as_bytes()).unwrap(); // prev_hash
            file.write_all(&(cbor.len() as u32).to_be_bytes()).unwrap();
            file.write_all(cbor).unwrap();

            // Truncated entry: only magic + partial slot
            file.write_all(&WAL_MAGIC).unwrap();
            file.write_all(&[0u8; 3]).unwrap(); // Incomplete slot
        }

        // Open should recover the first valid entry and skip the truncated one
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 1);
        assert!(db.has_block(&h(1)));
        assert_eq!(db.get_block_cbor(&h(1)).unwrap(), b"block1");
        assert_eq!(db.get_block(&h(1)).unwrap().prev_hash, h(0));
    }

    #[test]
    fn test_wal_corrupted_recovery_bad_magic() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        // Write one valid entry followed by garbage
        {
            let mut file = File::create(&wal_path).unwrap();

            let cbor = b"block1";
            file.write_all(&WAL_MAGIC).unwrap();
            file.write_all(&100u64.to_be_bytes()).unwrap();
            file.write_all(&10u64.to_be_bytes()).unwrap();
            file.write_all(h(1).as_bytes()).unwrap();
            file.write_all(h(0).as_bytes()).unwrap(); // prev_hash
            file.write_all(&(cbor.len() as u32).to_be_bytes()).unwrap();
            file.write_all(cbor).unwrap();

            // Invalid magic followed by garbage
            file.write_all(b"JUNK").unwrap();
            file.write_all(&[0xAB; 100]).unwrap();
        }

        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 1);
        assert!(db.has_block(&h(1)));
    }

    #[test]
    fn test_wal_corrupted_recovery_truncated_cbor() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        // Write one valid entry followed by an entry with truncated CBOR
        {
            let mut file = File::create(&wal_path).unwrap();

            // Valid entry
            let cbor = b"ok";
            file.write_all(&WAL_MAGIC).unwrap();
            file.write_all(&100u64.to_be_bytes()).unwrap();
            file.write_all(&10u64.to_be_bytes()).unwrap();
            file.write_all(h(1).as_bytes()).unwrap();
            file.write_all(h(0).as_bytes()).unwrap(); // prev_hash
            file.write_all(&(cbor.len() as u32).to_be_bytes()).unwrap();
            file.write_all(cbor).unwrap();

            // Entry with valid header but cbor_len says 1000 bytes, only 5 written
            file.write_all(&WAL_MAGIC).unwrap();
            file.write_all(&200u64.to_be_bytes()).unwrap();
            file.write_all(&20u64.to_be_bytes()).unwrap();
            file.write_all(h(2).as_bytes()).unwrap();
            file.write_all(h(1).as_bytes()).unwrap(); // prev_hash
            file.write_all(&1000u32.to_be_bytes()).unwrap();
            file.write_all(&[0u8; 5]).unwrap(); // Only 5 of 1000 bytes
        }

        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 1);
        assert!(db.has_block(&h(1)));
        assert!(!db.has_block(&h(2)));
    }

    #[test]
    fn test_wal_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        // Create empty WAL file
        File::create(&wal_path).unwrap();

        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 0);
        assert!(db.is_empty());
        assert_eq!(db.get_tip(), None);
    }

    #[test]
    fn test_wal_no_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        // No WAL file exists yet
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 0);
        assert!(db.is_empty());
    }

    #[test]
    fn test_wal_clear_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
            db.clear();
        }

        // Re-open: WAL should be empty
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 0);
        assert!(db.is_empty());
    }

    /// A Byron boundary block that is already in the ImmutableDB shares its slot with the
    /// first block of the selected chain. A rollback to it leaves nothing selected.
    #[test]
    fn a_rollback_to_the_boundary_block_below_the_chain_cuts_the_block_in_its_slot() {
        let boundary = h(9);
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, boundary, b"b1".to_vec());
        db.add_block(h(2), 200, 11, h(1), b"b2".to_vec());

        assert_eq!(db.rollback_to_point(100, Some(&boundary)), [h(2), h(1)]);
        assert_eq!((db.selected_chain_len(), db.get_tip()), (0, None));
        assert!(db.has_block(&h(1)) && db.has_block(&h(2)));
    }

    /// The same for the origin, below a chain that begins in slot 0.
    #[test]
    fn a_rollback_to_the_origin_cuts_a_block_in_slot_0() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 0, 1, h(9), b"b1".to_vec());
        assert_eq!(db.rollback_to_point(0, None), [h(1)]);
        assert_eq!((db.selected_chain_len(), db.get_tip()), (0, None));
    }

    #[test]
    fn test_wal_rollback_preserves_all_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
            db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

            // Non-destructive rollback
            db.rollback_to_point(100, Some(&h(1)));
            assert_eq!(db.len(), 3); // All blocks retained
            assert_eq!(db.selected_chain_len(), 1);
        }

        // Re-open: ALL blocks recovered, longest chain selected
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 3);
        assert!(db.has_block(&h(1)));
        assert!(db.has_block(&h(2)));
        assert!(db.has_block(&h(3)));
        assert_eq!(db.selected_chain_len(), 3);
        assert_eq!(db.get_block(&h(1)).unwrap().prev_hash, h(0));
    }

    #[test]
    fn test_wal_destructive_rollback_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
            db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
            db.rollback_and_prune(100, Some(&h(1)));
            assert_eq!(db.len(), 1);
        }
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 1);
        assert!(db.has_block(&h(1)));
        assert!(!db.has_block(&h(2)));
    }

    #[test]
    fn test_wal_multiple_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        // Session 1: add blocks 1-2
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        }

        // Session 2: recover, add block 3
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert_eq!(db.len(), 2);
            db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
            assert_eq!(db.len(), 3);
        }

        // Session 3: recover all 3 blocks
        {
            let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert_eq!(db.len(), 3);
            assert!(db.has_block(&h(1)));
            assert!(db.has_block(&h(2)));
            assert!(db.has_block(&h(3)));
        }
    }

    // -----------------------------------------------------------------------
    // Legacy 56-byte WAL migration tests
    // -----------------------------------------------------------------------

    /// Write a single legacy 56-byte WAL entry directly to disk.
    fn write_legacy_entry(file: &mut File, slot: u64, block_no: u64, hash: Hash32, cbor: &[u8]) {
        file.write_all(&WAL_MAGIC).unwrap();
        file.write_all(&slot.to_be_bytes()).unwrap();
        file.write_all(&block_no.to_be_bytes()).unwrap();
        file.write_all(hash.as_bytes()).unwrap();
        file.write_all(&(cbor.len() as u32).to_be_bytes()).unwrap();
        file.write_all(cbor).unwrap();
    }

    #[test]
    fn test_legacy_wal_opens_without_panic() {
        // A legacy 56-byte WAL with three entries must open without error and
        // return all blocks with prev_hash = Hash32::ZERO.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        {
            let mut file = File::create(&wal_path).unwrap();
            write_legacy_entry(&mut file, 100, 10, h(1), b"block1");
            write_legacy_entry(&mut file, 200, 20, h(2), b"block2");
            write_legacy_entry(&mut file, 300, 30, h(3), b"block3");
        }

        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 3, "all three legacy blocks should be recovered");
        assert!(db.has_block(&h(1)));
        assert!(db.has_block(&h(2)));
        assert!(db.has_block(&h(3)));
    }

    #[test]
    fn test_legacy_wal_prev_hash_zero() {
        // Legacy entries have no stored prev_hash; they must recover as ZERO.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        {
            let mut file = File::create(&wal_path).unwrap();
            write_legacy_entry(&mut file, 100, 10, h(1), b"b1");
            write_legacy_entry(&mut file, 200, 20, h(2), b"b2");
        }

        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(
            db.get_block(&h(1)).unwrap().prev_hash,
            Hash32::ZERO,
            "legacy entry must have prev_hash=ZERO"
        );
        assert_eq!(
            db.get_block(&h(2)).unwrap().prev_hash,
            Hash32::ZERO,
            "legacy entry must have prev_hash=ZERO"
        );
    }

    #[test]
    fn test_legacy_wal_upgraded_after_rewrite() {
        // After a flush rewrite the WAL file must use the new 88-byte format,
        // so subsequent reopens parse it as new format.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        // Seed a legacy WAL with two blocks
        {
            let mut file = File::create(&wal_path).unwrap();
            write_legacy_entry(&mut file, 100, 10, h(1), b"b1");
            write_legacy_entry(&mut file, 200, 20, h(2), b"b2");
        }

        // Open (legacy parse), add a new block, remove the first two to
        // trigger a rewrite in new format.
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert_eq!(db.len(), 2);
            // Add a block with a real prev_hash
            db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
            // Remove legacy blocks — this rewrites the WAL in new format
            db.remove_blocks_up_to_slot(200);
            assert_eq!(db.len(), 1);
        }

        // The WAL file should now be in new format with CRC trailer
        let wal_data = fs::read(&wal_path).unwrap();
        // One entry: 88-byte header + 2 bytes CBOR + 4 bytes CRC trailer
        assert_eq!(
            wal_data.len(),
            WAL_HEADER_SIZE + 2 + WAL_CRC_SIZE,
            "rewritten WAL must use v3 format (88-byte header + CRC trailer)"
        );

        // Reopen and verify prev_hash is correct for the surviving block
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 1);
        assert_eq!(
            db.get_block(&h(3)).unwrap().prev_hash,
            h(2),
            "prev_hash must be exact after upgrade rewrite"
        );
    }

    #[test]
    fn test_legacy_wal_single_entry() {
        // A legacy WAL with only one entry is an edge case for detection.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        {
            let mut file = File::create(&wal_path).unwrap();
            write_legacy_entry(&mut file, 100, 10, h(1), b"solo");
        }

        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 1);
        assert!(db.has_block(&h(1)));
        assert_eq!(db.get_block_cbor(&h(1)).unwrap(), b"solo");
    }

    // -----------------------------------------------------------------------
    // Additional WAL edge case tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_wal_single_entry_add_remove_empty() {
        // Add one block, remove it, verify WAL file is effectively empty on reopen
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"only_block".to_vec());
            assert_eq!(db.len(), 1);

            // Remove the block by removing all blocks up to its slot
            db.remove_blocks_up_to_slot(100);
            assert_eq!(db.len(), 0);
            assert!(db.is_empty());
        }

        // Reopen: should be empty
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 0);
        assert!(db.is_empty());
        assert_eq!(db.get_tip(), None);
    }

    #[test]
    fn test_wal_replay_duplicate_entries() {
        // Manually write WAL with duplicate entries (same hash, different data).
        // Last entry should win since HashMap replaces previous value.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        {
            let mut file = File::create(&wal_path).unwrap();

            // Write two entries with the same hash but different CBOR
            for cbor in &[b"version_1".as_slice(), b"version_2".as_slice()] {
                file.write_all(&WAL_MAGIC).unwrap();
                file.write_all(&100u64.to_be_bytes()).unwrap();
                file.write_all(&10u64.to_be_bytes()).unwrap();
                file.write_all(h(1).as_bytes()).unwrap();
                file.write_all(h(0).as_bytes()).unwrap(); // prev_hash
                file.write_all(&(cbor.len() as u32).to_be_bytes()).unwrap();
                file.write_all(cbor).unwrap();
            }
        }

        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        // Should have 1 block (duplicate hash -> last wins)
        assert_eq!(db.len(), 1);
        assert!(db.has_block(&h(1)));
        // The second entry overwrites the first
        assert_eq!(db.get_block_cbor(&h(1)).unwrap(), b"version_2");
    }

    #[test]
    fn test_wal_large_100_entries_flush_and_shrink() {
        // Add 100+ entries, flush some, verify WAL shrinks on reopen
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            for i in 0..120u8 {
                let hash = Hash32::from_bytes([i; 32]);
                db.add_block(hash, i as u64 * 10, i as u64, h(0), vec![i; 64]);
            }
            assert_eq!(db.len(), 120);

            // Remove first 100 blocks (simulating flush to immutable)
            db.remove_blocks_up_to_slot(990); // slots 0..=990 -> indices 0..=99
        }

        // Reopen: should only have remaining blocks
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        // Blocks at slots 1000..1190 should remain (indices 100..119)
        assert!(db.len() <= 20);
        assert!(!db.is_empty());

        // Verify the WAL file is smaller than writing 120 entries.
        // Each entry is 88-byte header + 64-byte CBOR = 152 bytes.
        // 120 entries would be ~18240 bytes; remaining ~20 should be much less.
        let wal_path = wal_dir.join(WAL_FILENAME);
        let wal_size = fs::metadata(&wal_path).unwrap().len();
        assert!(wal_size < 5000, "WAL should have shrunk, got {wal_size}");
    }

    #[test]
    fn test_wal_open_close_reopen_state_preserved() {
        // Test that open, add, close, reopen preserves state exactly
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"block_one".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"block_two".to_vec());
            assert_eq!(db.len(), 2);
            assert_eq!(db.get_tip(), Some((200, h(2), 20)));
        }

        // Reopen - all state should be intact
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 2);
        assert!(db.has_block(&h(1)));
        assert!(db.has_block(&h(2)));
        assert_eq!(db.get_block_cbor(&h(1)).unwrap(), b"block_one");
        assert_eq!(db.get_block_cbor(&h(2)).unwrap(), b"block_two");
        // Tip should be the highest slot
        assert_eq!(db.get_tip(), Some((200, h(2), 20)));
        // prev_hash round-trips exactly
        assert_eq!(db.get_block(&h(1)).unwrap().prev_hash, h(0));
        assert_eq!(db.get_block(&h(2)).unwrap().prev_hash, h(1));
    }

    #[test]
    fn test_wal_entry_at_64kb_boundary() {
        // Test WAL entry with CBOR data exactly 64KB
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        let big_cbor = vec![0xAB; 65536]; // exactly 64KB

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), big_cbor.clone());
            assert_eq!(db.len(), 1);
        }

        // Reopen and verify the large block survived
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 1);
        assert!(db.has_block(&h(1)));
        assert_eq!(db.get_block_cbor(&h(1)).unwrap().len(), 65536);
        assert_eq!(db.get_block_cbor(&h(1)).unwrap(), big_cbor.as_slice());
        assert_eq!(db.get_block(&h(1)).unwrap().prev_hash, h(0));
    }

    #[test]
    fn test_remove_block_updates_tip() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

        assert_eq!(db.get_tip(), Some((300, h(3), 30)));

        // Remove the tip block
        db.remove_block(&h(3));
        assert!(!db.has_block(&h(3)));
        assert_eq!(db.len(), 2);
        // Note: tip is not recomputed on remove_block, only on rollback
    }

    #[test]
    fn test_volatile_new_is_empty() {
        let db = VolatileDB::new(Durability::NoImmutableStore);
        assert!(db.is_empty());
        assert_eq!(db.len(), 0);
        assert_eq!(db.get_tip(), None);
    }

    // -- Multi-fork chain management tests ------------------------------------

    #[test]
    fn test_selected_chain_grows_sequentially() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
        assert_eq!(db.selected_chain_len(), 3);
        assert_eq!(db.get_tip(), Some((300, h(3), 30)));
    }

    #[test]
    fn test_fork_block_not_on_selected_chain() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 100, 10, h(0), b"b3_fork".to_vec());
        assert!(db.has_block(&h(3)));
        assert_eq!(db.selected_chain_len(), 2);
        assert_eq!(db.get_tip(), Some((200, h(2), 20)));
    }

    #[test]
    fn test_rollback_then_extend_new_chain() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

        db.rollback_to_point(100, Some(&h(1)));
        db.add_block(h(4), 200, 20, h(1), b"b4_new".to_vec());
        db.add_block(h(5), 300, 30, h(4), b"b5_new".to_vec());

        assert_eq!(db.selected_chain_len(), 3);
        assert_eq!(db.get_tip(), Some((300, h(5), 30)));
        assert_eq!(db.len(), 5);
        let (_, hash, _) = db.get_block_by_number(20).unwrap();
        assert_eq!(hash, h(4));
    }

    #[test]
    fn test_walk_chain_back() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
        assert_eq!(db.walk_chain_back(&h(3)), vec![h(1), h(2), h(3)]);
        assert_eq!(db.walk_chain_back(&h(2)), vec![h(1), h(2)]);
    }

    #[test]
    fn test_get_leaf_tips() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        assert_eq!(db.get_leaf_tips().len(), 1);
        db.add_block(h(3), 200, 20, h(1), b"b3_fork".to_vec());
        assert_eq!(db.get_leaf_tips().len(), 2);
    }

    // -----------------------------------------------------------------------
    // get_all_fork_tips tests
    // -----------------------------------------------------------------------

    /// Empty DB has no fork tips.
    #[test]
    fn test_get_all_fork_tips_empty() {
        let db = VolatileDB::new(Durability::NoImmutableStore);
        assert!(db.get_all_fork_tips().is_empty());
    }

    /// A single linear chain has no fork tips.
    #[test]
    fn test_get_all_fork_tips_linear_chain() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

        // Selected chain: [h1, h2, h3] — no competing forks.
        let tips = db.get_all_fork_tips();
        assert!(
            tips.is_empty(),
            "linear chain has no fork tips but got: {tips:?}"
        );
    }

    /// One fork block produces one fork tip.
    #[test]
    fn test_get_all_fork_tips_one_fork() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Main chain: h1 → h2 → h3
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
        // Fork at h1: h4 (same block_no=20 as h2, different hash)
        db.add_block(h(4), 200, 20, h(1), b"b4_fork".to_vec());

        // Selected chain is [h1, h2, h3] (first to arrive wins).
        // h4 is NOT on selected chain and has no successors → fork tip.
        let tips = db.get_all_fork_tips();
        assert_eq!(tips.len(), 1, "expected 1 fork tip, got: {tips:?}");
        let (tip_hash, tip_bn, _) = tips[0];
        assert_eq!(tip_hash, h(4));
        assert_eq!(tip_bn.0, 20);
    }

    /// A fork that extends to be longer than the selected chain appears as
    /// a single fork tip at its leaf.
    #[test]
    fn test_get_all_fork_tips_longer_fork() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Main chain: h1 → h2 → h3 (block_nos 10, 20, 30)
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
        // Longer fork: h1 → h4 → h5 → h6 (block_nos 20, 30, 40)
        db.add_block(h(4), 200, 20, h(1), b"b4".to_vec());
        db.add_block(h(5), 300, 30, h(4), b"b5".to_vec());
        db.add_block(h(6), 400, 40, h(5), b"b6".to_vec());

        // Only h6 is the fork tip — h4 and h5 have successors.
        let tips = db.get_all_fork_tips();
        assert_eq!(tips.len(), 1, "expected 1 fork tip, got: {tips:?}");
        assert_eq!(tips[0].0, h(6), "fork tip should be h6");
        assert_eq!(tips[0].1 .0, 40, "fork tip should have block_no=40");
    }

    /// After a chain switch, the old chain's tip becomes a fork tip.
    #[test]
    fn test_get_all_fork_tips_after_switch() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Build a fork that is longer.
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
        db.add_block(h(4), 200, 20, h(1), b"b4".to_vec());
        db.add_block(h(5), 300, 30, h(4), b"b5".to_vec());
        db.add_block(h(6), 400, 40, h(5), b"b6".to_vec());

        // Switch to the longer fork.
        db.switch_chain(&h(6), None, u64::MAX, false);

        // After the switch, selected_chain = [h1, h4, h5, h6].
        // h3 has no successors and is NOT on selected_chain → fork tip.
        // h2 has no successors... wait: h2 IS NOT a leaf (h3 extends it).
        // Actually h3 is a leaf and not on selected chain.
        let tips = db.get_all_fork_tips();
        assert_eq!(tips.len(), 1, "expected 1 fork tip (h3), got: {tips:?}");
        assert_eq!(tips[0].0, h(3), "the old tip h3 should be the fork tip");
    }

    /// Cycle detection in walk_chain_back does not hang.
    ///
    /// This is a degenerate case (hash == prev_hash) that cannot occur in
    /// real Cardano blocks but should not cause an infinite loop.
    #[test]
    fn test_walk_chain_back_cycle_detection() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Block with hash == prev_hash (self-referential — degenerate).
        let self_ref = h(7);
        db.add_block(self_ref, 100, 10, self_ref, b"self_ref".to_vec());

        // walk_chain_back should return [self_ref] without looping forever.
        let chain = db.walk_chain_back(&self_ref);
        assert_eq!(chain, vec![self_ref], "should return only the block itself");
    }

    #[test]
    fn test_switch_chain() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
        db.add_block(h(4), 200, 20, h(1), b"b4".to_vec());
        db.add_block(h(5), 300, 30, h(4), b"b5".to_vec());
        db.add_block(h(6), 400, 40, h(5), b"b6".to_vec());

        assert_eq!(db.get_tip(), Some((300, h(3), 30)));
        let plan = db.switch_chain(&h(6), None, u64::MAX, false).unwrap();
        assert_eq!(plan.intersection, h(1));
        assert_eq!(plan.rollback, vec![h(3), h(2)]);
        assert_eq!(plan.apply, vec![h(4), h(5), h(6)]);
        assert_eq!(db.get_tip(), Some((400, h(6), 40)));
        assert_eq!(db.len(), 6);
    }

    /// Regression test for #439 follow-up: `switch_chain` must return `None`
    /// when the fork is unreachable from the current selected_chain, matching
    /// Haskell's `Paths.hs::isReachable = Nothing` / `StoreButDontChange`
    /// semantics. Previously this case invented an anchor from `new_chain[0]
    /// .prev_hash` and cleared `selected_chain`, producing a switch plan whose
    /// intersection was NOT in the volatile window — callers then tried to
    /// rollback to a point that couldn't be looked up, cascading through a
    /// catastrophic `Point::Origin` fallback that stalled the ledger.
    #[test]
    fn test_switch_chain_returns_none_for_unreachable_fork() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Selected chain: h(1) → h(2) → h(3)
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
        let tip_before = db.get_tip();
        let selected_len_before = db.selected_chain_len();

        // Detached fork that does NOT share any block with the selected
        // chain: h(99) → h(100).  `walk_chain_back(h(100))` returns
        // [h(99), h(100)] — neither is in selected_chain — so the
        // intersection cannot be located within the volatile window.
        db.add_block(h(99), 400, 40, h(98), b"detached1".to_vec());
        db.add_block(h(100), 500, 50, h(99), b"detached2".to_vec());

        let plan = db.switch_chain(&h(100), None, u64::MAX, false);
        assert!(
            plan.is_none(),
            "switch_chain must return None when the fork is unreachable \
             within the volatile window (Haskell isReachable = Nothing); \
             got: {plan:?}"
        );

        // Selected chain and tip must be UNCHANGED — StoreButDontChange.
        assert_eq!(
            db.selected_chain_len(),
            selected_len_before,
            "unreachable fork must not truncate selected_chain"
        );
        assert_eq!(
            db.get_tip(),
            tip_before,
            "unreachable fork must not reset the tip"
        );
        // The detached blocks remain in the store (they might become reachable
        // once the missing prefix arrives).
        assert!(db.has_block(&h(99)));
        assert!(db.has_block(&h(100)));
    }

    /// When both the selected chain and the fork anchor their oldest
    /// VolatileDB block at the same pre-VolatileDB hash (== immutable tip),
    /// `switch_chain` must consider the fork reachable and build a plan that
    /// rolls back the entire selected_chain and applies the entire new_chain.
    ///
    /// Matches Haskell `isReachable` `Paths.hs::go`'s `AF.Empty anchor` case:
    /// when the reverse path's terminal hash equals the chain fragment's
    /// anchor hash (the immutable tip), the common ancestor IS the anchor.
    #[test]
    fn test_switch_chain_reachable_via_immutable_anchor() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Anchor (immutable tip) is h(200) at slot 50 — NOT in VolatileDB.
        //
        // This anchor MUST NOT be `h(0)`. `h(0)` is `[0u8; 32]` ==
        // `Hash32::ZERO`, which is dugite's canonical GENESIS parent (the
        // encoder maps it to CBOR `null` == Haskell `PrevHash = GenesisHash`),
        // so the original version of this test was really exercising the
        // genesis-rooted case while claiming to exercise the immutable-anchor
        // case. Use a non-ZERO anchor so this test covers the immutable-tip path
        // it is named for.
        //
        // The genesis-rooted case is covered separately by
        // `test_switch_chain_genesis_anchor_requires_ledger_at_origin` (#1057).
        // Selected chain: h(1) → h(2), both children of h(200).
        db.add_block(h(1), 100, 10, h(200), b"s1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"s2".to_vec());
        // Fork chain: h(10) → h(11), both also descendants of h(200) but on
        // a different branch (share only the immutable anchor).
        db.add_block(h(10), 150, 11, h(200), b"f1".to_vec());
        db.add_block(h(11), 250, 21, h(10), b"f2".to_vec());
        db.add_block(h(12), 350, 22, h(11), b"f3".to_vec());

        // Without immutable_anchor the fork is unreachable: its root's
        // prev_hash is a real block hash we do not have, and it is not genesis.
        assert!(
            db.switch_chain(&h(12), None, u64::MAX, false).is_none(),
            "without knowing the immutable anchor, fork stays unreachable"
        );

        // Passing the immutable anchor (h(200) at slot 50) allows the switch.
        let plan = db
            .switch_chain(&h(12), Some((h(200), 50)), u64::MAX, false)
            .expect("fork is reachable via immutable-tip anchor");
        assert_eq!(
            plan.intersection,
            h(200),
            "intersection is the immutable tip"
        );
        assert_eq!(plan.intersection_slot, 50);
        assert_eq!(
            plan.rollback,
            vec![h(2), h(1)],
            "rollback is entire selected chain, newest first"
        );
        assert_eq!(
            plan.apply,
            vec![h(10), h(11), h(12)],
            "apply is entire new chain, oldest first"
        );
        assert_eq!(db.get_tip(), Some((350, h(12), 22)));
    }

    /// A fork whose root came from a LEGACY WAL entry must NOT be treated as
    /// genesis-rooted, even though its recorded `prev_hash` is `Hash32::ZERO`.
    ///
    /// `Hash32::ZERO` carries two meanings inside this module: dugite's canonical Origin
    /// parent, AND the placeholder for a parent a legacy 56-byte WAL entry never stored.
    /// The #1057 genesis arm keys off the first meaning, so without `unknown_prev` it
    /// would read "we do not know this block's parent" as "this block roots at genesis"
    /// and authorise a full-volatile rollback for a fork that does not.
    ///
    /// The preconditions co-occur naturally on a young upgraded node — a pre-upgrade WAL,
    /// an empty ImmutableDB, and a ledger anchored at Origin — and the last two are
    /// precisely the regime the genesis arm exists to serve.
    #[test]
    fn switch_chain_refuses_genesis_anchor_for_a_legacy_recovered_root() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, Hash32::ZERO, b"mine1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"mine2".to_vec());

        // A competing, longer fork sharing no block with ours. Its root's prev_hash reads
        // ZERO, but only because the entry was recovered from a legacy WAL — the parent
        // is genuinely unknown, so this fork's rootedness is NOT established.
        db.add_block(h(10), 150, 11, Hash32::ZERO, b"theirs1".to_vec());
        db.add_block(h(11), 250, 21, h(10), b"theirs2".to_vec());
        db.add_block(h(12), 350, 22, h(11), b"theirs3".to_vec());
        db.unknown_prev.insert(h(10));

        // Even with the ledger able to reach Origin, the switch must be declined.
        let plan = db.switch_chain(&h(12), None, u64::MAX, true);
        assert!(
            plan.is_none(),
            "a legacy-recovered root must not be accepted as genesis-rooted — ZERO there \
             means UNKNOWN parent, and acting on it authorises a rollback of a fork whose \
             root is not genesis"
        );

        // Control: the SAME topology with a genuinely known genesis parent IS accepted,
        // so the guard rejects the placeholder rather than the whole genesis arm.
        db.unknown_prev.remove(&h(10));
        let plan = db.switch_chain(&h(12), None, u64::MAX, true);
        assert!(
            plan.is_some(),
            "with a KNOWN genesis parent the same fork must still switch — otherwise the \
             guard has disabled #1057's fix rather than narrowing it"
        );
    }

    /// #1057 half A: a fork rooted at GENESIS is reachable with an EMPTY
    /// ImmutableDB — but only when the caller says the ledger is at Origin.
    ///
    /// This is the storage half of the wedge. `Hash32::ZERO` is dugite's canonical
    /// Origin parent, and with nothing flushed the immutable anchor is `None`, so
    /// the previous code found no reachable ancestor and returned
    /// `StoreButDontChange` forever.
    ///
    /// BOTH polarities are asserted, and the `false` one is the important one: the
    /// version of this fix WITHOUT the ledger condition was implemented and
    /// reverted, because storage then handed chain selection a plan the ledger
    /// could not execute ("Rollback target outside LedgerSeq volatile window AND
    /// no canonical snapshot available"), leaving the node at block 4 while the
    /// network was at 84 — worse than unfixed.
    ///
    /// Note what a unit test can and cannot do here: this bounds `switch_chain`.
    /// It does NOT establish that the resulting plan is executable — nothing here
    /// drives it through the ledger, which is exactly how the reverted attempt
    /// passed four RED-proven unit tests. The system-level check is
    /// `testnet/local-devnet/genesis-fork-round.sh`.
    #[test]
    fn test_switch_chain_genesis_anchor_requires_ledger_at_origin() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Selected chain: our own two blocks, rooted at GENESIS.
        db.add_block(h(1), 100, 10, Hash32::ZERO, b"mine1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"mine2".to_vec());
        // A competing chain, also rooted at GENESIS, sharing NO block with ours.
        db.add_block(h(10), 150, 11, Hash32::ZERO, b"theirs1".to_vec());
        db.add_block(h(11), 250, 21, h(10), b"theirs2".to_vec());
        db.add_block(h(12), 350, 22, h(11), b"theirs3".to_vec());

        // Ledger NOT at Origin → must refuse, even though the fork is longer.
        assert!(
            db.switch_chain(&h(12), None, u64::MAX, false).is_none(),
            "a genesis-rooted plan the ledger cannot execute must NOT be emitted \
             — that is the reverted fix"
        );

        // Ledger at Origin → reachable, anchored at genesis.
        let plan = db
            .switch_chain(&h(12), None, u64::MAX, true)
            .expect("a genesis-rooted fork is reachable when the ledger is at Origin");
        assert_eq!(
            plan.intersection,
            Hash32::ZERO,
            "the intersection IS genesis"
        );
        assert_eq!(plan.intersection_slot, 0);
        assert_eq!(
            plan.rollback,
            vec![h(2), h(1)],
            "roll back our entire own chain, newest first"
        );
        assert_eq!(
            plan.apply,
            vec![h(10), h(11), h(12)],
            "apply the peer's entire chain, oldest first"
        );
        assert_eq!(db.get_tip(), Some((350, h(12), 22)));
    }

    /// A Byron chain starts with the epoch-0 EBB, whose parent is the BYRON
    /// GENESIS HASH (Haskell `GenesisHash`), and the first main block's parent is
    /// the EBB. With that hash configured as a genesis parent the fork anchors at
    /// genesis exactly as a Shelley null-prev fork does.
    #[test]
    fn switch_chain_genesis_anchor_accepts_a_byron_ebb_first_chain() {
        let byron_genesis = h(0xB0);
        let build = |configured: bool| {
            let mut db = VolatileDB::new(Durability::NoImmutableStore);
            if configured {
                db.set_genesis_anchor(vec![byron_genesis], false);
            }
            // Ours: EBB then one main block.
            db.add_block(h(1), 100, 0, byron_genesis, b"ebb".to_vec());
            db.add_block(h(2), 120, 1, h(1), b"main1".to_vec());
            // A competing chain from its own EBB, longer.
            db.add_block(h(10), 100, 0, byron_genesis, b"ebb2".to_vec());
            db.add_block(h(11), 130, 1, h(10), b"t1".to_vec());
            db.add_block(h(12), 150, 2, h(11), b"t2".to_vec());
            db
        };
        let mut db = build(true);
        let plan = db
            .switch_chain(&h(12), None, u64::MAX, true)
            .expect("a Byron chain rooted at the configured genesis hash anchors at genesis");
        assert_eq!(plan.intersection, Hash32::ZERO);
        assert_eq!(plan.apply, vec![h(10), h(11), h(12)]);

        // Not configured: the Byron genesis hash is an unknown parent, as before.
        let mut db = build(false);
        assert!(db.switch_chain(&h(12), None, u64::MAX, true).is_none());
    }

    /// The one genesis-parent rule: a KNOWN `ZERO` or a configured genesis hash;
    /// never a legacy placeholder `ZERO`, never any other hash.
    #[test]
    fn is_genesis_parent_truth_table() {
        let byron_genesis = h(0xB0);
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.set_genesis_anchor(vec![byron_genesis], false);
        db.unknown_prev.insert(h(7));
        assert!(
            db.is_genesis_parent(&h(1), &Hash32::ZERO),
            "Shelley null prev"
        );
        assert!(
            db.is_genesis_parent(&h(1), &byron_genesis),
            "Byron genesis hash"
        );
        assert!(!db.is_genesis_parent(&h(1), &h(0xB1)), "any other hash");
        assert!(
            !db.is_genesis_parent(&h(7), &Hash32::ZERO),
            "a legacy WAL placeholder ZERO is not genesis"
        );
        assert!(!db.is_genesis_parent(&h(7), &byron_genesis));
    }

    /// The genesis clause must not become a general escape hatch: a fork whose
    /// root's `prev_hash` is an unknown NON-genesis hash stays unreachable even
    /// with `allow_genesis_anchor = true`.
    #[test]
    fn test_genesis_anchor_does_not_excuse_unknown_non_genesis_root() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, Hash32::ZERO, b"mine1".to_vec());
        // Fork root's parent h(200) is neither in the DB nor genesis.
        db.add_block(h(10), 150, 11, h(200), b"theirs1".to_vec());
        db.add_block(h(11), 250, 21, h(10), b"theirs2".to_vec());
        assert!(
            db.switch_chain(&h(11), None, u64::MAX, true).is_none(),
            "an unknown non-genesis root must stay unreachable regardless of the \
             ledger — otherwise the clause weakens Haskell's isReachable"
        );
    }

    /// A `SwitchPlan` returned by `switch_chain` must carry the intersection
    /// slot — not just the hash — so callers can build a `Point::Specific(slot,
    /// hash)` for ledger rollback without a second lookup that could miss the
    /// block if it's been flushed to immutable storage.  Matches Haskell's
    /// `AnchoredFragment` anchor which is always `(SlotNo, HeaderHash, BlockNo)`.
    #[test]
    fn test_switch_plan_carries_intersection_slot() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 111, 10, h(0), b"b1".to_vec()); // intersection-to-be, slot 111
        db.add_block(h(2), 222, 20, h(1), b"a-chain".to_vec());
        db.add_block(h(3), 333, 30, h(2), b"a-chain".to_vec());
        db.add_block(h(4), 222, 20, h(1), b"b-chain".to_vec());
        db.add_block(h(5), 333, 30, h(4), b"b-chain".to_vec());
        db.add_block(h(6), 444, 40, h(5), b"b-chain-tip".to_vec());

        let plan = db
            .switch_chain(&h(6), None, u64::MAX, false)
            .expect("reachable fork");
        assert_eq!(plan.intersection, h(1));
        assert_eq!(
            plan.intersection_slot, 111,
            "intersection slot must be populated from VolatileDB.blocks[hash].slot"
        );
    }

    /// `candidate_contains_invalid` walks the volatile chain back from a tip and
    /// reports whether any block on it is in the invalid set (Haskell
    /// `truncateRejectedBlocks` — chain selection must not adopt a candidate
    /// whose ancestry contains a known-invalid block).
    #[test]
    fn test_candidate_contains_invalid() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Chain h(1) → h(2) → h(3) off immutable anchor h(0).
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());

        let empty: HashSet<Hash32> = HashSet::new();
        assert!(
            !db.candidate_contains_invalid(&h(3), &empty),
            "an empty invalid set never matches"
        );

        let inv: HashSet<Hash32> = [h(2)].into_iter().collect();
        assert!(
            db.candidate_contains_invalid(&h(3), &inv),
            "chain ending at h(3) contains the invalid block h(2)"
        );
        assert!(
            db.candidate_contains_invalid(&h(2), &inv),
            "the tip itself being invalid counts"
        );
        assert!(
            !db.candidate_contains_invalid(&h(1), &inv),
            "chain ending at h(1) does not reach h(2)"
        );
    }

    /// `truncateRejectedBlocks` for one candidate: cut back to the parent of
    /// the OLDEST invalid block, empty when that parent is not stored.
    #[test]
    fn test_valid_prefix_tip_cuts_before_the_oldest_invalid_block() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // h(1) → h(2) → h(3) → h(4) off immutable anchor h(0).
        for i in 1..=4u8 {
            db.add_block(h(i), 100 * i as u64, 10 * i as u64, h(i - 1), vec![i]);
        }
        let set = |v: &[u8]| v.iter().map(|&i| h(i)).collect::<HashSet<Hash32>>();
        assert_eq!(db.valid_prefix_tip(&h(4), &set(&[])), Some(h(4)));
        assert_eq!(
            db.valid_prefix_tip(&h(4), &set(&[9])),
            Some(h(4)),
            "unrelated"
        );
        assert_eq!(
            db.valid_prefix_tip(&h(4), &set(&[4])),
            Some(h(3)),
            "invalid tip"
        );
        assert_eq!(
            db.valid_prefix_tip(&h(4), &set(&[3, 2])),
            Some(h(1)),
            "the OLDEST invalid block decides"
        );
        assert_eq!(
            db.valid_prefix_tip(&h(4), &set(&[1])),
            None,
            "nothing valid is stored below the oldest invalid block"
        );
    }

    /// Ouroboros k-finality: `switch_chain` must REFUSE a fork whose adoption
    /// would roll the selected chain back more than `k` (`max_rollback`)
    /// blocks, and the refusal must be a true no-op (StoreButDontChange) —
    /// `selected_chain` is left untouched.
    ///
    /// Regression test for the 2026-05-29 mainnet stall: a fork intersecting
    /// 10 629 blocks back was adopted (k = 2160), the k-deep LedgerSeq could
    /// not satisfy the rollback, and the snapshot+replay fallback reset the
    /// ledger to genesis → unrecoverable.  Matches Haskell, where a candidate
    /// requiring a rollback past the immutable tip (== selected tip − k) is
    /// architecturally impossible.
    #[test]
    fn test_switch_chain_refuses_rollback_beyond_k() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Selected chain off immutable anchor h(0): h(1)→h(2)→h(3)→h(4)→h(5).
        db.add_block(h(1), 100, 10, h(0), b"s1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"s2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"s3".to_vec());
        db.add_block(h(4), 400, 40, h(3), b"s4".to_vec());
        db.add_block(h(5), 500, 50, h(4), b"s5".to_vec());
        assert_eq!(db.get_tip(), Some((500, h(5), 50)));

        // A strictly-longer fork branching off the intersection h(1):
        // h(1)→h(20)→h(21)→h(22)→h(23)→h(24).  Adopting it rolls back
        // {h5,h4,h3,h2} = 4 blocks.
        db.add_block(h(20), 250, 21, h(1), b"f0".to_vec());
        db.add_block(h(21), 350, 31, h(20), b"f1".to_vec());
        db.add_block(h(22), 450, 41, h(21), b"f2".to_vec());
        db.add_block(h(23), 550, 51, h(22), b"f3".to_vec());
        db.add_block(h(24), 650, 61, h(23), b"f4".to_vec());

        // k = 3 < rollback depth 4 → refuse, leaving the selected chain intact.
        assert!(
            db.switch_chain(&h(24), None, 3, false).is_none(),
            "fork requiring a 4-block rollback must be refused when k = 3"
        );
        assert_eq!(
            db.get_tip(),
            Some((500, h(5), 50)),
            "refused switch must be a no-op: selected tip unchanged"
        );

        // k = 4 == rollback depth 4 → permitted (Haskell allows rollback ≤ k).
        let plan = db
            .switch_chain(&h(24), None, 4, false)
            .expect("rollback of exactly k must be permitted");
        assert_eq!(plan.intersection, h(1));
        assert_eq!(plan.rollback, vec![h(5), h(4), h(3), h(2)]);
        assert_eq!(plan.apply, vec![h(20), h(21), h(22), h(23), h(24)]);
        assert_eq!(db.get_tip(), Some((650, h(24), 61)));
    }

    /// The k-cap also applies to the immutable-anchor reachability case:
    /// a fork that anchors at the immutable tip but whose adoption would roll
    /// back the entire (> k) selected chain must be refused.
    #[test]
    fn test_switch_chain_refuses_full_volatile_rollback_beyond_k() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        // Selected chain h(1)→h(2)→h(3) off immutable anchor h(0).
        db.add_block(h(1), 100, 10, h(0), b"s1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"s2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"s3".to_vec());
        // Fork sharing only the immutable anchor h(0): h(10)→h(11)→h(12)→h(13).
        db.add_block(h(10), 150, 11, h(0), b"f1".to_vec());
        db.add_block(h(11), 250, 21, h(10), b"f2".to_vec());
        db.add_block(h(12), 350, 31, h(11), b"f3".to_vec());
        db.add_block(h(13), 450, 41, h(12), b"f4".to_vec());

        // Full-volatile rollback depth = 3 (entire selected chain). k = 2 → refuse.
        assert!(
            db.switch_chain(&h(13), Some((h(0), 50)), 2, false)
                .is_none(),
            "full-volatile rollback of 3 blocks must be refused when k = 2"
        );
        assert_eq!(
            db.get_tip(),
            Some((300, h(3), 30)),
            "refused immutable-anchor switch must leave selected tip unchanged"
        );
    }

    #[test]
    fn test_slot_battle_scenario() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 90, 9, h(0), b"parent".to_vec());
        db.add_block(h(2), 100, 10, h(1), b"our_forged".to_vec());
        db.add_block(h(3), 100, 10, h(1), b"network_better".to_vec());

        db.rollback_to_point(90, Some(&h(1)));
        assert!(db.has_block(&h(2)));
        assert!(db.has_block(&h(3)));

        let plan = db.switch_chain(&h(3), None, u64::MAX, false).unwrap();
        assert_eq!(plan.apply, vec![h(3)]);
        assert_eq!(db.get_tip(), Some((100, h(3), 10)));
        assert_eq!(db.len(), 3);
    }

    #[test]
    fn test_flush_trims_selected_chain() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 300, 30, h(2), b"b3".to_vec());
        assert_eq!(db.selected_chain_len(), 3);
        db.remove_blocks_up_to_slot(200);
        assert_eq!(db.len(), 1);
        assert_eq!(db.selected_chain_len(), 1);
    }

    #[test]
    fn test_rebuild_selected_chain_picks_longest() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 10, h(0), b"b1".to_vec());
        db.add_block(h(2), 200, 20, h(1), b"b2".to_vec());
        db.add_block(h(3), 200, 20, h(1), b"b3".to_vec());
        db.add_block(h(4), 300, 30, h(3), b"b4".to_vec());
        db.add_block(h(5), 400, 40, h(4), b"b5".to_vec());
        // Currently on A: h(1)→h(2)
        assert_eq!(db.get_tip(), Some((200, h(2), 20)));
        db.rebuild_selected_chain();
        // B is longer: h(1)→h(3)→h(4)→h(5)
        assert_eq!(db.selected_chain_len(), 4);
        assert_eq!(db.get_tip(), Some((400, h(5), 40)));
    }

    /// Regression test for the BP-forged-fork scenario:
    ///
    /// The BP forges a block at block_no N (stored in the WAL with full ancestry
    /// from an earlier ImmutableDB-anchored chain). The network adopts a competing
    /// block at the same height N — but its PREDECESSOR (block_no N's canonical
    /// version) is never written to the WAL. The canonical chain continuation
    /// (block_no N+1 onward) is stored in the WAL as a disconnected island.
    ///
    /// Old bug: `rebuild_selected_chain` compared chain walk *lengths* rather than
    /// tip *block_no*. The fork chain appeared "longer" (had more WAL ancestors)
    /// than the canonical chain (whose root was missing), so the fork was
    /// (non-deterministically) selected. This caused the node to offer the dead
    /// fork hash as a ChainSync intersection candidate, which blocked recovery.
    ///
    /// Fix: use `tip_block_no` as the primary key — highest block_no always wins.
    #[test]
    fn test_rebuild_selected_chain_prefers_highest_block_no_over_walk_length() {
        // Segment A: long chain of historical blocks (h1…h5), all connected.
        // This simulates blocks that were synced before the fork event.
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 100, 1, h(0), b"a1".to_vec()); // prev=h(0): ImmDB anchor
        db.add_block(h(2), 200, 2, h(1), b"a2".to_vec());
        db.add_block(h(3), 300, 3, h(2), b"a3".to_vec());
        db.add_block(h(4), 400, 4, h(3), b"a4".to_vec());
        db.add_block(h(5), 500, 5, h(4), b"a5".to_vec()); // the fork point predecessor

        // Fork block: BP forged at block_no=6, prev=h(5). This extends Segment A.
        db.add_block(h(6), 510, 6, h(5), b"fork".to_vec());

        // Canonical chain: missing link h(99) at block_no=6 is NOT in the WAL.
        // The canonical continuation at block_no=7..11 has prev=h(99) as root.
        // This is the "disconnected island" that the network produced.
        db.insert_block_internal(h(7), 600, 7, h(99), b"c7".to_vec(), true); // prev=h(99) NOT in WAL
        db.add_block(h(8), 700, 8, h(7), b"c8".to_vec());
        db.add_block(h(9), 800, 9, h(8), b"c9".to_vec());
        db.add_block(h(10), 900, 10, h(9), b"c10".to_vec());
        db.add_block(h(11), 1000, 11, h(10), b"c11".to_vec()); // canonical tip, block_no=11

        // After adding in this order:
        // - selected chain from add_block: h1→h2→h3→h4→h5→h6 (fork, 6 deep)
        // - h7..h11 don't connect to h6, stored as orphans
        db.rebuild_selected_chain();

        // Canonical tip (h11, block_no=11) must beat fork tip (h6, block_no=6)
        // even though the canonical walk-back length is only 5 (h11..h7, stops at h99)
        // while the fork walk-back is 6 (h6..h1).
        assert_eq!(
            db.get_tip(),
            Some((1000, h(11), 11)),
            "canonical chain with higher block_no must be selected even with shorter WAL walk"
        );
    }

    // -----------------------------------------------------------------------
    // WAL CRC32 validation tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_wal_crc_validates_on_replay() {
        // Write entries via the normal API (produces v3 with CRC), then
        // verify that replay succeeds and all entries are recovered.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");

        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"block1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"block2".to_vec());
            db.add_block(h(3), 300, 30, h(2), b"block3".to_vec());
        }

        // Reopen — must recover all three blocks via CRC-validated replay.
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 3);
        assert!(db.has_block(&h(1)));
        assert!(db.has_block(&h(2)));
        assert!(db.has_block(&h(3)));
    }

    #[test]
    fn test_wal_crc_detects_corrupted_cbor() {
        // Write a v3 WAL entry, then corrupt the CBOR data. Replay should
        // detect the CRC mismatch and stop before the corrupted entry.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        // Write two valid v3 entries via the API
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"block1".to_vec());
            db.add_block(h(2), 200, 20, h(1), b"block2".to_vec());
        }

        // Corrupt the CBOR of the second entry by flipping a byte.
        {
            let mut data = fs::read(&wal_path).unwrap();
            // First entry: 88 header + 6 cbor + 4 crc = 98 bytes
            // Second entry starts at 98: header(88) + cbor starts at 186
            let cbor_offset = 98 + WAL_HEADER_SIZE;
            assert!(cbor_offset < data.len(), "offset must be within file");
            data[cbor_offset] ^= 0xFF; // flip bits
            fs::write(&wal_path, &data).unwrap();
        }

        // Reopen — should recover only the first (uncorrupted) entry.
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 1, "only the first entry should survive CRC check");
        assert!(db.has_block(&h(1)));
        assert!(!db.has_block(&h(2)));
    }

    #[test]
    fn test_wal_crc_detects_truncated_trailer() {
        // Write a v3 entry then truncate the CRC trailer.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        // Write one valid entry
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(1), 100, 10, h(0), b"block1".to_vec());
        }

        // Truncate the last 2 bytes (partial CRC)
        {
            let data = fs::read(&wal_path).unwrap();
            fs::write(&wal_path, &data[..data.len() - 2]).unwrap();
        }

        // Reopen — the single entry has a truncated CRC trailer.
        // detect_crc_format returns false (CRC doesn't validate because
        // it's truncated), so replay treats it as v2 and recovers the
        // entry since the header+cbor are complete.
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(
            db.len(),
            1,
            "should recover entry when CRC is truncated (v2 fallback)"
        );
        assert!(db.has_block(&h(1)));
    }

    #[test]
    fn test_wal_v2_entries_replay_without_crc() {
        // Manually construct a v2 WAL file (no CRC trailers) and verify
        // that replay works correctly without CRC validation.
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join(WAL_FILENAME);

        {
            use std::io::Write;
            let mut file = File::create(&wal_path).unwrap();
            // Write two v2 entries (no CRC trailer)
            for i in 1..=2u8 {
                let cbor = format!("block{i}");
                let cbor_bytes = cbor.as_bytes();
                file.write_all(&WAL_MAGIC).unwrap();
                file.write_all(&(i as u64 * 100).to_be_bytes()).unwrap(); // slot
                file.write_all(&(i as u64 * 10).to_be_bytes()).unwrap(); // block_no
                file.write_all(h(i).as_bytes()).unwrap(); // hash
                file.write_all(h(i - 1).as_bytes()).unwrap(); // prev_hash
                file.write_all(&(cbor_bytes.len() as u32).to_be_bytes())
                    .unwrap();
                file.write_all(cbor_bytes).unwrap();
                // No CRC trailer — v2 format
            }
        }

        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.len(), 2, "v2 entries must replay without CRC");
        assert!(db.has_block(&h(1)));
        assert!(db.has_block(&h(2)));
        assert_eq!(db.get_block(&h(2)).unwrap().prev_hash, h(1));
    }

    // -----------------------------------------------------------------------
    // Adversarial tests for #439 correctness fixes (item 2.2)
    // -----------------------------------------------------------------------

    /// Deep fork unreachability: a ~100-block detached fork whose ancestry is
    /// entirely absent from VolatileDB must NOT trigger a chain switch.
    ///
    /// This covers item 2.2: `VolatileDB::switch_chain` must not fabricate
    /// anchors when the new chain's intersection with the selected chain is
    /// outside the volatile window (Haskell `isReachable = Nothing`).
    ///
    /// Scenario:
    ///   - Selected chain:  genesis → a1 → a2 → … → a100  (100 blocks)
    ///   - Detached fork:   f1 → f2 → … → f100            (100 blocks)
    ///     where f1.prev_hash points to a hash NEVER added to this DB.
    ///
    /// Hash generation uses 2-byte keys (prefix 0x00 = selected, 0x01 = fork)
    /// in bytes [0..2] with a u16 counter to avoid any single-byte wrap
    /// collisions between the two chains.
    ///
    /// `switch_chain(&f100)` must return `None` because `walk_chain_back`
    /// produces [f1..f100], none of which appear on `selected_chain`.
    /// The selected chain and tip must remain completely unchanged.
    #[test]
    fn test_switch_chain_unreachable_on_deep_fork() {
        const N: usize = 100;

        /// Build a deterministic 32-byte hash from a prefix byte and an index.
        /// `prefix=0x00` for selected chain, `prefix=0x01` for detached fork.
        /// Uses big-endian u16 in bytes [1..3] so indices up to 65535 are safe.
        fn chain_hash(prefix: u8, idx: u16) -> Hash32 {
            let mut bytes = [0u8; 32];
            bytes[0] = prefix;
            bytes[1] = (idx >> 8) as u8;
            bytes[2] = (idx & 0xFF) as u8;
            Hash32::from_bytes(bytes)
        }

        // Sentinel: an anchor outside the window (used as prev_hash for f0).
        // Must not collide with any chain_hash(p, i) for any p or i.
        let outside_anchor = Hash32::from_bytes({
            let mut b = [0xFFu8; 32];
            b[0] = 0xFE; // distinct prefix
            b
        });

        let mut db = VolatileDB::new(Durability::NoImmutableStore);

        // Build the selected chain: blocks sel_0 → sel_1 → … → sel_99.
        for i in 0u16..(N as u16) {
            let hash = chain_hash(0x00, i);
            let prev = if i == 0 {
                Hash32::ZERO
            } else {
                chain_hash(0x00, i - 1)
            };
            db.add_block(hash, (i as u64 + 1) * 100, i as u64 + 1, prev, vec![0u8; 4]);
        }

        assert_eq!(
            db.selected_chain_len(),
            N,
            "selected chain must have {N} blocks"
        );
        let tip_before = db.get_tip();

        // Build the detached fork: blocks fork_0 → fork_1 → … → fork_99.
        // fork_0.prev_hash = outside_anchor (not in the DB).
        for i in 0u16..(N as u16) {
            let hash = chain_hash(0x01, i);
            let prev = if i == 0 {
                outside_anchor
            } else {
                chain_hash(0x01, i - 1)
            };
            // Give fork blocks a higher block_no so chain selection would
            // prefer them — this ensures that if switch_chain wrongly returns
            // Some(...) it is because the unreachability check failed, not
            // because the fork wasn't preferred.
            db.add_block(
                hash,
                (N as u64 + i as u64 + 1) * 100,
                N as u64 + i as u64 + 1,
                prev,
                vec![1u8; 4],
            );
        }

        // The fork tip is the last fork block.
        let fork_tip = chain_hash(0x01, N as u16 - 1);
        assert!(
            db.has_block(&fork_tip),
            "fork tip must be in VolatileDB before the switch attempt"
        );

        // Attempt switch — must return None (unreachable fork).
        let plan = db.switch_chain(&fork_tip, None, u64::MAX, false);
        assert!(
            plan.is_none(),
            "switch_chain must return None for a deep detached fork \
             (item 2.2: no fabricated anchors); got: {plan:?}"
        );

        // Selected chain and tip must be UNCHANGED — StoreButDontChange.
        assert_eq!(
            db.selected_chain_len(),
            N,
            "selected chain length must not change after unreachable-fork attempt"
        );
        assert_eq!(
            db.get_tip(),
            tip_before,
            "selected chain tip must not change after unreachable-fork attempt"
        );

        // All selected-chain blocks must still be present.
        for i in 0u16..(N as u16) {
            let hash = chain_hash(0x00, i);
            assert!(
                db.has_block(&hash),
                "selected-chain block {i} must still be present after failed switch"
            );
        }
    }

    // ── G4: WAL size cap enforcement ────────────────────────────────────────

    /// After calling compact_wal, the WAL on disk must contain only entries for
    /// blocks currently in memory (not all blocks ever written).
    #[test]
    fn test_wal_compact_shrinks_after_flush() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path();
        let mut db = VolatileDB::open(path, Durability::NoImmutableStore).expect("open");

        // Add 5 blocks (simulating a small chain).
        let blocks: Vec<(Hash32, u64, u64, Hash32, Vec<u8>)> = (0u64..5)
            .map(|i| {
                let mut h = [0u8; 32];
                h[0..8].copy_from_slice(&i.to_be_bytes());
                let mut prev = [0u8; 32];
                if i > 0 {
                    prev[0..8].copy_from_slice(&(i - 1).to_be_bytes());
                }
                (
                    Hash32::from_bytes(h),
                    i * 1000,
                    i,
                    Hash32::from_bytes(prev),
                    vec![0u8; 512], // 512-byte CBOR stub
                )
            })
            .collect();

        for (hash, slot, block_no, prev, cbor) in &blocks {
            db.add_block(*hash, *slot, *block_no, *prev, cbor.clone());
        }

        let wal_path = path.join("volatile-wal.bin");
        let size_after_adds = std::fs::metadata(&wal_path).unwrap().len();
        assert!(size_after_adds > 0, "WAL must have content after adds");

        // Remove 3 blocks (simulating flush_to_immutable removing them from memory)
        let hashes_to_remove: Vec<Hash32> = blocks[..3].iter().map(|(h, ..)| *h).collect();
        db.remove_blocks_by_hashes(&hashes_to_remove).unwrap();

        let size_after_flush = std::fs::metadata(&wal_path).unwrap().len();
        assert!(
            size_after_flush < size_after_adds,
            "WAL must shrink after flushed blocks are removed (was {size_after_adds}, now {size_after_flush})"
        );

        // Compact_wal must be idempotent and result in size <= size_after_flush
        db.compact_wal();
        let size_after_compact = std::fs::metadata(&wal_path).unwrap().len();
        assert!(
            size_after_compact <= size_after_flush,
            "compact_wal must not grow the WAL"
        );
    }

    /// Verify that WAL_COMPACTION_SLACK_BYTES is exposed (compile-time check) and that
    /// compact_wal is called before writing when the WAL exceeds the cap.
    ///
    /// We cannot easily create a 400 MiB WAL in a unit test, so we verify that
    /// the compaction path works correctly by checking that compact_wal does not
    /// corrupt the WAL and that the remaining entries can be replayed.
    #[test]
    fn test_wal_compact_preserves_replay_integrity() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path();
        let mut db = VolatileDB::open(path, Durability::NoImmutableStore).expect("open");

        let (hash, prev) = {
            let mut h = [0u8; 32];
            h[0] = 1;
            let p = [0u8; 32];
            (Hash32::from_bytes(h), Hash32::from_bytes(p))
        };
        db.add_block(hash, 1000, 1, prev, vec![0xde, 0xad, 0xbe, 0xef]);

        // Compact directly — should rewrite with 1 entry.
        db.compact_wal();

        // Close and reopen to verify replay.
        drop(db);
        let db2 =
            VolatileDB::open(path, Durability::NoImmutableStore).expect("reopen after compact");
        assert!(
            db2.has_block(&hash),
            "block must survive compact + close + reopen"
        );
    }

    fn flushed_wal_fixture(
        dir: &Path,
        durability: Durability,
    ) -> (VolatileDB, impl Fn(u64) -> (Hash32, u64, u64, Hash32)) {
        let mk = |i: u64| {
            let mut hb = [0u8; 32];
            hb[0..8].copy_from_slice(&i.to_be_bytes());
            let mut pb = [0u8; 32];
            if i > 1 {
                pb[0..8].copy_from_slice(&(i - 1).to_be_bytes());
            }
            (Hash32::from_bytes(hb), i * 100, i, Hash32::from_bytes(pb))
        };
        let mut db = VolatileDB::open(dir, durability).expect("open");
        for i in 1..=4u64 {
            let (h, slot, bn, prev) = mk(i);
            db.add_block(h, slot, bn, prev, vec![i as u8; 8]);
        }
        db.remove_flushed_blocks(&[mk(1).0]);
        assert!(db.flushed_pending_durability());
        (db, mk)
    }

    /// A VolatileDB with no ImmutableDB cannot make flushed blocks durable, so
    /// every rewrite that would drop them REFUSES, before it touches memory (a
    /// removed block must not reappear after a restart).
    #[test]
    fn no_store_refuses_to_drop_flushed_blocks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wal_path = tmp.path().join("volatile-wal.bin");
        let (mut db, mk) = flushed_wal_fixture(tmp.path(), Durability::NoImmutableStore);
        let wal_before = std::fs::read(&wal_path).unwrap();

        assert!(db.remove_blocks_by_hashes(&[mk(4).0]).is_err());
        assert!(db.has_block(&mk(4).0), "refused removal kept the block");
        assert!(db.rollback_and_prune(0, None).is_empty());
        assert!(db.remove_blocks_up_to_slot(1000).is_empty());
        db.clear();
        assert_eq!(db.len(), 3, "refused clear kept every block");
        db.compact_wal();
        // An append that crosses the slack tries to compact, and is refused too.
        db.set_wal_compaction_slack(0);
        db.add_block(mk(5).0, 500, 5, mk(5).3, vec![5; 8]);
        assert!(db.has_block(&mk(5).0));
        let wal_after = std::fs::read(&wal_path).unwrap();
        assert_eq!(
            &wal_after[..wal_before.len()],
            &wal_before[..],
            "no rewrite happened: the flushed block's entry is still first"
        );
    }

    /// A rewrite that fails is reported, and leaves the log as it was. What a kill
    /// leaves of a rewrite before its rename does not matter to the next one.
    #[test]
    fn a_failed_rewrite_is_an_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tmp_file = tmp.path().join("volatile-wal.tmp");
        let mk = |i: u8| {
            (
                Hash32::from_bytes([i; 32]),
                u64::from(i) * 100,
                u64::from(i),
            )
        };
        let mut db = VolatileDB::open(tmp.path(), Durability::NoImmutableStore).unwrap();
        for i in 1..=4u8 {
            let (h, slot, bn) = mk(i);
            db.add_block(h, slot, bn, mk(i - 1).0, vec![i; 8]);
        }
        db.sync_wal().unwrap();
        std::fs::create_dir(&tmp_file).unwrap();
        let gone = db.with_stored_descendants(&[mk(3).0, mk(9).0]);
        assert_eq!(gone.len(), 2, "3 and 4, and nothing that is not stored");
        assert!(db.remove_blocks_by_hashes(&gone).is_err());
        drop(db);

        let mut db = VolatileDB::open(tmp.path(), Durability::NoImmutableStore).unwrap();
        assert!(db.has_block(&mk(4).0), "the log is as it was");
        std::fs::remove_dir(&tmp_file).unwrap();
        std::fs::write(&tmp_file, b"half a rewrite").unwrap();
        db.remove_blocks_by_hashes(&gone).unwrap();
        db.add_block(mk(5).0, 500, 3, mk(2).0, vec![5; 8]);
        db.sync_wal().unwrap();
        drop(db);
        let db = VolatileDB::open(tmp.path(), Durability::NoImmutableStore).unwrap();
        let stored = [1, 2, 3, 4, 5].map(|i| db.has_block(&mk(i).0));
        assert_eq!(stored, [true, true, false, false, true]);
    }

    /// A filesystem that cannot fsync a directory does not make a removal fail: the
    /// rename has been done. Any other error of that fsync does.
    #[test]
    fn a_removal_needs_no_directory_fsync_where_there_is_none() {
        use crate::immutable_db::test_events::fail_dir_fsync;
        for (errno, removed) in [
            (libc::EINVAL, true),
            (libc::ENOTSUP, true),
            (libc::EIO, false),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let hash = Hash32::from_bytes([1; 32]);
            let mut db = VolatileDB::open(tmp.path(), Durability::NoImmutableStore).unwrap();
            db.add_block(hash, 100, 1, Hash32::ZERO, vec![1; 8]);
            fail_dir_fsync(Some(errno));
            let result = db.remove_blocks_by_hashes(&[hash]);
            fail_dir_fsync(None);
            assert_eq!(result.is_ok(), removed, "errno {errno}: {result:?}");
            drop(db);
            let db = VolatileDB::open(tmp.path(), Durability::NoImmutableStore).unwrap();
            assert!(!db.has_block(&hash), "errno {errno}: the log was replaced");
        }
    }

    /// With an ImmutableDB to sync, the same operations go through (the sync
    /// releases the pending flag) and shrink the WAL.
    #[test]
    fn store_syncs_then_rewrites() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wal_path = tmp.path().join("volatile-wal.bin");
        let (mut db, mk) = flushed_wal_fixture(
            tmp.path(),
            Durability::Store(crate::immutable_db::DurabilityHandle::new(StopState::new())),
        );
        let wal_before = std::fs::read(&wal_path).unwrap().len();
        db.remove_blocks_by_hashes(&[mk(4).0]).unwrap();
        assert!(!db.has_block(&mk(4).0));
        assert!(std::fs::read(&wal_path).unwrap().len() < wal_before);
        assert!(!db.flushed_pending_durability());
    }

    /// GC deletes the blocks of every fork from before the slot, whether or not
    /// they were ever selected, and keeps those at the slot (a Byron EBB shares
    /// it) and after it. Nothing is deleted before the delay.
    #[test]
    fn gc_deletes_every_block_from_before_the_slot() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        for (n, slot, block_no, prev) in [
            (1, 10, 1, Hash32::ZERO), // selected
            (2, 20, 2, h(1)),         // selected
            (3, 30, 3, h(2)),         // selected
            (4, 15, 2, h(1)),         // a fork that was never selected
            (5, 20, 2, h(1)),         // one at the slot
            (6, 25, 3, h(4)),         // and one after it
        ] {
            db.add_block(h(n), slot, block_no, prev, vec![n]);
        }
        db.rollback_to_point(20, Some(&h(2)));
        assert_eq!(db.collect_garbage(), 0, "nothing is scheduled");
        db.schedule_gc(20);
        assert!(!db.gc_is_due());
        assert_eq!(db.collect_garbage(), 0, "not before the delay");
        assert_eq!(db.len(), 6);

        db.expire_gc_schedule_for_test();
        assert!(db.gc_is_due());
        assert_eq!(db.collect_garbage(), 2);
        let stored: Vec<u8> = (1..=6).filter(|n| db.has_block(&h(*n))).collect();
        assert_eq!(stored, vec![2, 3, 5, 6]);
        assert_eq!(db.selected_chain, vec![h(2)]);
        assert!(!db.gc_is_due(), "done");
    }

    /// GC compacts the WAL when it holds more than the slack in blocks that were
    /// deleted or flushed, also when they were live at the last compaction.
    #[test]
    fn gc_compacts_the_wal_once_the_garbage_exceeds_the_slack() {
        const SLACK: u64 = 10_000;
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        for (old, flushed, compacts) in [
            (1..=2u8, false, false),
            (1..=20, false, true),
            (1..=20, true, true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let size = || {
                let wal = tmp.path().join(WAL_FILENAME);
                std::fs::metadata(wal).unwrap().len()
            };
            let durability =
                Durability::Store(crate::immutable_db::DurabilityHandle::new(StopState::new()));
            let mut db = VolatileDB::open(tmp.path(), durability).unwrap();
            db.set_wal_compaction_slack(SLACK);
            for n in old.clone() {
                db.add_block(h(n), n.into(), 1, h(200), vec![n; 1_000]);
            }
            db.add_block(h(100), 100, 1, h(200), vec![0; 1_000]);
            db.compact_wal();
            let before = size();
            assert_eq!(before, db.wal_size_floor, "control: all of it is live");

            if flushed {
                db.remove_flushed_blocks(&old.clone().map(h).collect::<Vec<_>>());
                assert_eq!(size(), before, "control: the flush leaves the WAL alone");
            }
            db.schedule_gc(100);
            db.expire_gc_schedule_for_test();
            let deleted = db.collect_garbage();
            assert_eq!(deleted, if flushed { 0 } else { old.len() });
            let one_block = (WAL_HEADER_SIZE + 1_000 + 4) as u64;
            assert_eq!(size(), if compacts { one_block } else { before });
        }
    }

    /// While a backlog goes, the rewrites of the log together write no more than the
    /// size it had, and the log stays below twice the blocks that are left plus the slack.
    #[test]
    fn the_log_of_a_shrinking_backlog_is_rewritten_in_linear_time() {
        const SLACK: u64 = 10_000;
        const ENTRY: u64 = (WAL_HEADER_SIZE + 1_000 + 4) as u64;
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        let tmp = tempfile::tempdir().unwrap();
        let mut db = VolatileDB::open(tmp.path(), Durability::NoImmutableStore).unwrap();
        db.set_wal_compaction_slack(SLACK);
        for n in 1..=200 {
            db.add_block(h(n), n.into(), 1, h(250), vec![n; 1_000]);
        }
        db.compact_wal();
        let size = || {
            let wal = tmp.path().join(WAL_FILENAME);
            std::fs::metadata(wal).unwrap().len()
        };
        let whole = size();
        assert_eq!(whole, 200 * ENTRY, "control");

        let (mut before, mut written, mut rewrites) = (whole, 0, 0);
        // Each collection leaves more garbage than the slack.
        for left in (0..20).rev().map(|n| n * 10) {
            db.schedule_gc(201 - left);
            db.expire_gc_schedule_for_test();
            assert_eq!(db.collect_garbage(), 10, "control");
            let live = left * ENTRY;
            assert!(size() <= live + live.max(SLACK), "{left} blocks left");
            if size() != before {
                assert_eq!(size(), live, "{left} blocks left: a rewrite");
                (before, written, rewrites) = (live, written + live, rewrites + 1);
            }
        }
        assert!(rewrites > 2, "control: {rewrites}");
        assert!(written <= whole, "{written} bytes written for {whole}");
    }

    /// To take copied blocks off the front of the selected chain, the rest of it is not
    /// looked at. A block from the middle is found all the same.
    #[test]
    fn copied_blocks_leave_the_chain_without_a_look_at_the_rest() {
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        for n in 1..=100 {
            db.add_block(h(n), n.into(), n.into(), h(n - 1), vec![n]);
        }
        for first in (1..=81).step_by(20) {
            db.remove_flushed_blocks(&(first..first + 20).map(h).collect::<Vec<_>>());
            let left: Vec<Hash32> = (first + 20..=100).map(h).collect();
            assert_eq!(db.selected_chain, left);
        }
        assert_eq!(db.chain_scans, 0);

        for n in 101..=105 {
            db.add_block(h(n), n.into(), n.into(), h(n - 1), vec![n]);
        }
        db.remove_flushed_blocks(&[h(101), h(103)]);
        assert_eq!(db.selected_chain, [h(102), h(104), h(105)]);
        assert_eq!(db.chain_scans, 1, "control");
    }

    /// A GC is due 60 to 70 s after a copy, and copies close together share one.
    #[test]
    fn copies_close_together_share_a_gc() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        for (secs, slot) in [(0, 100), (5, 200), (10, 300), (11, 400), (30, 350)] {
            db.schedule_gc_at(slot, at(secs));
        }
        let expected = [(at(70), 300), (at(81), 400), (at(100), 350)];
        assert_eq!(db.gc_schedule, expected);

        // All that are due run as one, up to the latest slot.
        db.add_block(Hash32::from_bytes([1; 32]), 360, 1, Hash32::ZERO, vec![1]);
        db.expire_gc_schedule_for_test();
        assert_eq!(db.collect_garbage(), 1);
        assert!(!db.gc_is_due());
    }

    /// Fix 1 (incremental WAL): the hot flush path (`remove_flushed_blocks`)
    /// must NOT rewrite/shrink the WAL — the previous unconditional rewrite was
    /// an O(retain-window) re-serialise+fsync on every batch. Deferral is
    /// byte-safe because flushed blocks are ancestors of the immutable tip and
    /// are reconstructed exactly by the open-time `prune_unreachable_from`
    /// (mirrored here), recovering retained blocks with byte-identical CBOR.
    #[test]
    fn remove_flushed_blocks_defers_wal_and_recovers_byte_exact() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path();
        let wal_path = path.join("volatile-wal.bin");

        // Chain b1<-b2<-...<-b6, each with a distinct CBOR payload.
        let mk = |i: u64| {
            let mut hb = [0u8; 32];
            hb[0..8].copy_from_slice(&i.to_be_bytes());
            let mut pb = [0u8; 32];
            if i > 1 {
                pb[0..8].copy_from_slice(&(i - 1).to_be_bytes());
            }
            (Hash32::from_bytes(hb), i * 100, i, Hash32::from_bytes(pb))
        };
        let cbor = |i: u64| vec![i as u8; 8 + i as usize];

        let mut db = VolatileDB::open(path, Durability::NoImmutableStore).expect("open");
        for i in 1..=6u64 {
            let (h, slot, bn, prev) = mk(i);
            db.add_block(h, slot, bn, prev, cbor(i));
        }
        let size_before = std::fs::metadata(&wal_path).unwrap().len();

        // Flush b1..b3 via the deferred path. Anchor (immutable tip) = b3;
        // retained volatile window = b4, b5, b6.
        let flushed: Vec<Hash32> = (1..=3u64).map(|i| mk(i).0).collect();
        db.remove_flushed_blocks(&flushed);

        // In-memory state is correct immediately.
        assert_eq!(db.len(), 3, "only b4,b5,b6 remain in memory");
        for i in 1..=3u64 {
            assert!(!db.has_block(&mk(i).0), "b{i} removed from memory");
        }
        for i in 4..=6u64 {
            assert!(db.has_block(&mk(i).0), "b{i} retained in memory");
        }

        // DEFERRED: the WAL on disk was not rewritten/shrunk (the whole point —
        // a regression to the old unconditional rewrite would shrink it here).
        let size_after = std::fs::metadata(&wal_path).unwrap().len();
        assert_eq!(
            size_after, size_before,
            "deferred flush must not rewrite the WAL on the hot path"
        );

        // Crash + recovery: reopen replays the (deferred) WAL — all six blocks
        // come back — then prune unreachable-from-anchor exactly as
        // ChainDB::open does. The flushed ancestors b1,b2,b3 must be pruned.
        drop(db);
        let mut db2 = VolatileDB::open(path, Durability::NoImmutableStore).expect("reopen");
        assert_eq!(db2.len(), 6, "replay restores the full deferred WAL");
        let anchor = mk(3).0;
        let pruned = db2.prune_unreachable_from(&anchor, mk(3).1);
        assert_eq!(
            pruned,
            UnreachablePrune {
                at_or_below_anchor: 3,
                above_anchor: 0
            },
            "flushed ancestors (anchor included) are garbage, not disconnected"
        );
        assert_eq!(db2.len(), 3, "recovery prunes the flushed ancestor blocks");
        for i in 1..=3u64 {
            assert!(!db2.has_block(&mk(i).0), "b{i} pruned on recovery");
        }
        for i in 4..=6u64 {
            assert_eq!(
                db2.get_block_cbor(&mk(i).0).map(|c| c.to_vec()),
                Some(cbor(i)),
                "retained b{i} recovers byte-exact CBOR"
            );
        }
    }

    /// Regression for the 2026-05-29 sync collapse: when the live volatile set
    /// serializes to more than the old absolute WAL cap, compaction rewrote the
    /// whole WAL on EVERY append (it could never shrink below the live set, so
    /// `WAL > cap` stayed true). The slack-above-floor trigger must record the
    /// post-compaction size as `wal_size_floor` and NOT recompact until the WAL
    /// grows past `floor + WAL_COMPACTION_SLACK_BYTES`.
    #[test]
    fn test_wal_compaction_floor_avoids_per_block_recompaction() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path();
        let mut db = VolatileDB::open(path, Durability::NoImmutableStore).expect("open");
        let wal_path = path.join("volatile-wal.bin");

        let mk = |i: u64| {
            let mut h = [0u8; 32];
            h[0..8].copy_from_slice(&i.to_be_bytes());
            let mut prev = [0u8; 32];
            if i > 0 {
                prev[0..8].copy_from_slice(&(i - 1).to_be_bytes());
            }
            (Hash32::from_bytes(h), i * 1000, i, Hash32::from_bytes(prev))
        };

        for i in 0..10u64 {
            let (h, slot, bn, prev) = mk(i);
            db.add_block(h, slot, bn, prev, vec![0u8; 4096]);
        }
        // No compaction has run yet (WAL is far below floor(0) + slack).
        assert_eq!(
            db.wal_size_floor, 0,
            "no compaction triggered for a tiny WAL"
        );

        // Explicit compaction records the live-set floor.
        db.compact_wal();
        let floor = db.wal_size_floor;
        assert!(floor > 0, "floor recorded after compaction");
        assert_eq!(
            floor,
            std::fs::metadata(&wal_path).unwrap().len(),
            "floor must equal the post-compaction WAL file size"
        );

        // Many more appends stay far below floor + 400 MiB slack, so add_block
        // must NOT recompact — the floor stays put. Under the old absolute-cap
        // logic with a live set above the cap, this is exactly where every
        // append recompacted the entire WAL.
        for i in 10..200u64 {
            let (h, slot, bn, prev) = mk(i);
            db.add_block(h, slot, bn, prev, vec![0u8; 4096]);
        }
        assert_eq!(
            db.wal_size_floor, floor,
            "add_block must not recompact while WAL stays below floor + slack"
        );
        assert!(
            std::fs::metadata(&wal_path).unwrap().len() > floor,
            "WAL grew with appends but was not recompacted back to the floor"
        );
    }

    /// Blocks taken off the selection and selected again while a collection is already
    /// due survive it: they are after the immutable tip it was scheduled for.
    #[test]
    fn a_block_selected_again_survives_a_collection_that_was_already_due() {
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 10, 0, Hash32::ZERO, vec![1]);
        db.add_block(h(2), 20, 1, h(1), vec![2]);
        db.add_block(h(3), 30, 2, h(2), vec![3]);
        db.add_block(h(9), 5, 0, Hash32::ZERO, vec![9]);
        assert_eq!(db.get_tip(), Some((30, h(3), 2)), "control");
        db.rollback_to_point(10, Some(&h(1)));
        db.schedule_gc(10);
        db.expire_gc_schedule_for_test();
        assert!(
            db.gc_is_due(),
            "control: due before they are selected again"
        );

        db.extend_selection_with(&h(2));
        db.extend_selection_with(&h(3));

        assert_eq!(db.collect_garbage(), 1, "control: it deletes the old fork");
        assert!(!db.has_block(&h(9)));
        assert!(db.has_block(&h(2)) && db.has_block(&h(3)));
        assert_eq!(db.get_tip(), Some((30, h(3), 2)));
    }

    /// A switch leaves the blocks it rolls back stored, however long ago it was,
    /// until the ImmutableDB has passed their slot. So does a fork that was never
    /// selected.
    #[test]
    fn fork_blocks_stay_until_the_immutable_tip_has_passed_them() {
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 10, 1, Hash32::ZERO, vec![1]);
        db.add_block(h(2), 20, 2, h(1), vec![2]);
        db.add_block(h(0xF2), 25, 2, h(1), vec![3]);
        db.add_block(h(0xF3), 30, 3, h(0xF2), vec![4]);
        db.add_block(h(0xE2), 25, 2, h(1), vec![5]);
        let plan = db
            .switch_chain(&h(0xF3), None, 10, false)
            .expect("a switch");
        assert_eq!(plan.rollback, [h(2)], "control");
        db.expire_gc_schedule_for_test();
        assert_eq!(db.collect_garbage(), 0, "losing is no reason");
        let mut copy = |blocks: &[Hash32], slot| {
            db.remove_flushed_blocks(blocks);
            db.schedule_gc(slot);
            db.expire_gc_schedule_for_test();
            let deleted = db.collect_garbage();
            let left = [2, 0xE2, 0xF3].map(|n| db.has_block(&h(n)));
            (deleted, left)
        };
        assert_eq!(copy(&[h(1)], 10), (0, [true; 3]));
        // Block 2 is at slot 20. 0xE2 has the slot of the immutable tip itself.
        assert_eq!(copy(&[h(0xF2)], 25), (1, [false, true, true]));
        assert_eq!(db.selected_chain, [h(0xF3)]);
        db.schedule_gc(30);
        db.expire_gc_schedule_for_test();
        assert_eq!(db.collect_garbage(), 1);
        assert!(!db.has_block(&h(0xE2)));
        assert!(db.has_block(&h(0xF3)), "the selected chain is not touched");
    }

    /// Where a walk back meets the selected chain does not depend on the length of
    /// the chain, and is right below a boundary block, which hides the block before
    /// it in the index by number.
    #[test]
    fn an_invalid_ancestor_is_found_up_to_the_selection_only() {
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(1), 10, 1, Hash32::ZERO, vec![1]);
        db.add_block(h(2), 20, 2, h(1), vec![2]);
        db.add_block(h(0xEB), 21, 2, h(2), vec![3]);
        db.add_block(h(3), 30, 3, h(0xEB), vec![4]);
        for (from, prev) in [(0x10u8, 1u8), (0x20, 2), (0x30, 0xEB), (0x40, 3)] {
            db.add_block_gated(h(from), 40, 4, h(prev), vec![5], false);
            db.add_block_gated(h(from + 1), 41, 5, h(from), vec![6], false);
            let ask = |bad: u8| {
                let invalid = HashSet::from([h(bad)]);
                db.has_invalid_ancestor_off_selection(&h(from + 1), &invalid)
            };
            assert!(ask(from), "{from:x}: the parent, off the selection");
            assert!(
                !ask(from + 1),
                "{from:x}: the block itself is not asked about"
            );
            assert!(!ask(0x77), "{from:x}: a block elsewhere");
        }
    }

    /// `has_invalid_ancestor_off_selection` stops at a block that the index by number
    /// names. So whatever changed the selection, the index may name selected blocks only.
    /// It may lack one: a boundary block that is cut again takes the number with it.
    #[test]
    fn the_index_by_number_names_selected_blocks_only_after_every_cut() {
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        // 1 - 2 - EB (a boundary block, number 2 too) - 3 - 4 - 5, and two forks: F3 - F4
        // - F5 - F6 on EB, E3 - E4 on 2.
        let scene = || {
            let mut db = VolatileDB::new(Durability::NoImmutableStore);
            db.add_block(h(1), 10, 1, Hash32::ZERO, vec![1]);
            db.add_block(h(2), 20, 2, h(1), vec![1]);
            db.add_block(h(0xEB), 21, 2, h(2), vec![1]);
            db.add_block(h(3), 30, 3, h(0xEB), vec![1]);
            db.add_block(h(4), 40, 4, h(3), vec![1]);
            db.add_block(h(5), 50, 5, h(4), vec![1]);
            let mut prev = h(0xEB);
            for n in 3..=6u8 {
                db.add_block_gated(
                    h(0xF0 + n),
                    u64::from(n) * 10 + 1,
                    n.into(),
                    prev,
                    vec![1],
                    false,
                );
                prev = h(0xF0 + n);
            }
            db.add_block_gated(h(0xE3), 32, 3, h(2), vec![1], false);
            db.add_block_gated(h(0xE4), 42, 4, h(0xE3), vec![1], false);
            db
        };
        type Cut = (&'static str, fn(&mut VolatileDB));
        fn of(n: u8) -> Hash32 {
            Hash32::from_bytes([n; 32])
        }
        let cuts: [Cut; 16] = [
            ("nothing", |_| ()),
            ("back to 4", |db| {
                drop(db.rollback_to_point(40, Some(&of(4))))
            }),
            ("back to EB", |db| {
                drop(db.rollback_to_point(21, Some(&of(0xEB))))
            }),
            ("back to 2", |db| {
                drop(db.rollback_to_point(20, Some(&of(2))))
            }),
            ("back to before 1", |db| drop(db.rollback_to_point(5, None))),
            ("depth 4", |db| {
                assert_eq!(db.truncate_selection_to_depth(4), 2)
            }),
            ("depth 2", |db| {
                assert_eq!(db.truncate_selection_to_depth(2), 4)
            }),
            ("switch to F6", |db| {
                assert!(db.switch_chain(&of(0xF6), None, 100, false).is_some());
            }),
            ("switch to E4", |db| {
                assert!(db.switch_chain(&of(0xE4), None, 100, false).is_some());
            }),
            ("switch, back to 2, and 3 of the fork", |db| {
                assert!(db.switch_chain(&of(0xF6), None, 100, false).is_some());
                db.rollback_to_point(20, Some(&of(2)));
                db.extend_selection_with(&of(0xE3));
            }),
            ("5 removed", |db| db.remove_block(&of(5))),
            ("4 and 5 removed", |db| {
                db.remove_blocks_by_hashes(&[of(4), of(5)]).unwrap();
            }),
            ("1 and 2 flushed", |db| {
                db.remove_flushed_blocks(&[of(1), of(2)])
            }),
            ("removed up to slot 21", |db| {
                drop(db.remove_blocks_up_to_slot(21))
            }),
            ("pruned to 3", |db| {
                drop(db.rollback_and_prune(30, Some(&of(3))))
            }),
            ("switch to F6, copied up to F4 and collected", |db| {
                assert!(db.switch_chain(&of(0xF6), None, 100, false).is_some());
                db.remove_flushed_blocks(&[1, 2, 0xEB, 0xF3, 0xF4].map(of));
                db.schedule_gc(41);
                db.expire_gc_schedule_for_test();
                assert_eq!(db.collect_garbage(), 3);
            }),
        ];
        let mut asked = [0; 2];
        for (name, cut) in cuts {
            let mut db = scene();
            cut(&mut db);
            for (no, at) in &db.block_no_index {
                assert!(db.selected_chain.contains(at), "{name}: stale at {no}");
            }
            // The same answer as from the whole selection.
            for block in db.blocks.keys() {
                for bad in db.blocks.keys().filter(|b| !db.selected_chain.contains(b)) {
                    let mut at = db.blocks[block].prev_hash;
                    let expected = loop {
                        if at == *bad {
                            break true;
                        }
                        match db.blocks.get(&at) {
                            Some(b) if !db.selected_chain.contains(&at) => at = b.prev_hash,
                            _ => break false,
                        }
                    };
                    asked[usize::from(expected)] += 1;
                    assert_eq!(
                        db.has_invalid_ancestor_off_selection(block, &HashSet::from([*bad])),
                        expected,
                        "{name}: {block}, {bad} is invalid"
                    );
                }
            }
        }
        assert!(asked.iter().all(|n| *n > 20), "control: {asked:?}");
    }

    // ── Restart recovery: the tip among equal-length chains ───────────────────

    /// A Byron header has no VRF output, so the order cannot rank it against a
    /// Praos one whichever side it is on: the first enumerated candidate stays.
    /// The Byron side here is the LATER candidate with the lower "VRF" bytes,
    /// which a check of the incumbent alone would have let win.
    #[test]
    fn a_byron_candidate_is_not_ranked_by_vrf() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(0x01), 10, 1, Hash32::ZERO, vec![1]);
        db.add_block_with_view(
            h(0x20),
            20,
            2,
            h(0x01),
            vec![2],
            praos_view(0x20, 0x01, 20, 2, 7, 0, 0x90),
        );
        let byron = SelectView::of_header(
            dugite_primitives::era::Era::Byron,
            &praos_hdr(0x30, 0x01, 21, 2, 8, 0, 0x10),
            false,
        );
        db.add_block_with_view(h(0x30), 21, 2, h(0x01), vec![3], byron);
        db.reselect_selected_chain();
        assert_eq!(db.get_tip(), Some((20, h(0x20), 2)));
    }

    /// A Praos header for the recovery tiebreak. Only the fields `comparePraos`
    /// reads are meaningful.
    fn praos_hdr(
        hash: u8,
        parent: u8,
        slot: u64,
        block_no: u64,
        pool: u8,
        opcert: u64,
        vrf: u8,
    ) -> dugite_primitives::block::BlockHeader {
        use dugite_primitives::block::{
            BlockHeader, HeaderProtocol, OperationalCert, ProtocolVersion, VrfOutput,
        };
        BlockHeader {
            header_hash: h(hash),
            prev_hash: h(parent),
            issuer_vkey: vec![pool; 32],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![vrf; 32],
                proof: vec![],
            },
            block_number: BlockNo(block_no),
            slot: SlotNo(slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: opcert,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion { major: 9, minor: 0 },
            kes_signature: vec![],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: HeaderProtocol::Praos,
            leios: None,
        }
    }

    fn praos_view(
        hash: u8,
        parent: u8,
        slot: u64,
        block_no: u64,
        pool: u8,
        opcert: u64,
        vrf: u8,
    ) -> SelectView {
        SelectView::of_header(
            dugite_primitives::era::Era::Conway,
            &praos_hdr(hash, parent, slot, block_no, pool, opcert, vrf),
            false,
        )
    }

    /// A full tie (same pool, slot, opcert counter and VRF output) is decided by
    /// Haskell's enumeration order alone: `maximalCandidates` walks each block's
    /// successors in ascending hash order and the stable sort keeps the first, so
    /// the smaller hash wins WHICHEVER arrived first. Neither arrival order nor a
    /// larger hash decides.
    #[test]
    fn a_full_tie_takes_the_first_enumerated_candidate_whatever_arrived_first() {
        for first in [0x10u8, 0x20] {
            let dir = tempfile::tempdir().unwrap();
            let wal_dir = dir.path().join("volatile");
            {
                let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
                db.add_block(h(0x01), 10, 1, Hash32::ZERO, b"parent".to_vec());
                let second = if first == 0x10 { 0x20 } else { 0x10 };
                db.add_block(h(first), 20, 2, h(0x01), vec![first]);
                db.add_block(h(second), 20, 2, h(0x01), vec![second]);
            }
            let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert_eq!(
                db.get_tip(),
                Some((20, h(0x10), 2)),
                "the first enumerated (smallest hash) wins; {first:#x} arrived first"
            );
        }
    }

    /// The same after WAL rewrites: the choice is a function of the stored set,
    /// not of how the WAL was written.
    #[test]
    fn a_full_tie_survives_a_wal_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(h(0x01), 10, 1, Hash32::ZERO, b"parent".to_vec());
            for n in (0..40u8).rev() {
                db.add_block(h(0x10 + n), 20, 2, h(0x01), vec![n]);
            }
            db.compact_wal();
        }
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(db.get_tip(), Some((20, h(0x10), 2)));
    }

    /// Equal-length tips from different pools are ordered by the lower VRF output
    /// (`comparePraos`), whatever their hashes and arrival order.
    #[test]
    fn recovery_orders_equal_length_tips_by_lower_vrf_not_by_hash() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(0x01), 10, 1, Hash32::ZERO, vec![1]);
        // First to arrive and larger hash, but the higher VRF output.
        db.add_block_with_view(
            h(0xF0),
            20,
            2,
            h(0x01),
            vec![2],
            praos_view(0xF0, 0x01, 20, 2, 7, 0, 0x90),
        );
        // Later, smaller hash, lower VRF output: preferred.
        db.add_block_with_view(
            h(0x20),
            21,
            2,
            h(0x01),
            vec![3],
            praos_view(0x20, 0x01, 21, 2, 8, 0, 0x10),
        );
        db.rebuild_selected_chain();
        assert_eq!(db.get_tip(), Some((21, h(0x20), 2)));
    }

    /// One pool, one slot: the higher opcert issue number wins, not the hash and
    /// not the arrival order.
    #[test]
    fn recovery_prefers_the_higher_opcert_counter_for_one_pool_and_slot() {
        let mut db = VolatileDB::new(Durability::NoImmutableStore);
        db.add_block(h(0x01), 10, 1, Hash32::ZERO, vec![1]);
        db.add_block_with_view(
            h(0xF0),
            20,
            2,
            h(0x01),
            vec![2],
            praos_view(0xF0, 0x01, 20, 2, 7, 3, 0x50),
        );
        db.add_block_with_view(
            h(0x20),
            20,
            2,
            h(0x01),
            vec![3],
            praos_view(0x20, 0x01, 20, 2, 7, 4, 0x50),
        );
        db.rebuild_selected_chain();
        assert_eq!(db.get_tip(), Some((20, h(0x20), 2)));
    }

    // ── Restart over a real WAL of real, decodable blocks ────────────────────

    /// The restart path itself. The blocks are real Conway blocks that differ only
    /// in the fields `comparePraos` reads, written to a WAL and read back through
    /// `VolatileDB::open`: no view is kept across a restart, so the order
    /// comes from decoding the stored CBOR. Two pools, one parent, one height;
    /// the lower VRF block has the LARGER hash and arrives second, so neither
    /// the enumeration order of a full tie nor arrival order yields it: only
    /// decoding the stored CBOR does.
    #[test]
    fn restart_decodes_the_stored_blocks_and_picks_the_lower_vrf() {
        use crate::praos_fixtures::lower_vrf_with_larger_hash;
        let parent = h(0x01);
        let (low, high) = lower_vrf_with_larger_hash(parent);
        assert!(low.hash > high.hash && low.vrf < high.vrf);
        assert_eq!(low.block_no, high.block_no);

        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            assert!(db.add_block(
                high.hash,
                high.slot,
                high.block_no,
                parent,
                high.cbor.clone()
            ));
            assert!(!db.add_block(low.hash, low.slot, low.block_no, parent, low.cbor.clone()));
            assert_eq!(
                db.get_tip().map(|t| t.1),
                Some(high.hash),
                "high is incumbent"
            );
        }
        let db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(
            db.get_tip().map(|t| t.1),
            Some(low.hash),
            "the lower VRF output wins, decoded from the stored CBOR"
        );
    }

    /// Open selects among everything stored; once the immutable tip is known the
    /// selection must be made again among its descendants. A tip that is not reachable from the
    /// anchor must never be the selected one, even when its VRF is lower.
    #[test]
    fn an_unreachable_equal_height_lower_vrf_tip_is_not_selected_from_the_immutable_tip() {
        use crate::praos_fixtures::lower_vrf_with_larger_hash;
        let anchor = h(0x01);
        let (low, high) = lower_vrf_with_larger_hash(anchor);
        // `low` roots at a parent the database does not hold: unreachable.
        let stray_parent = h(0x77);
        let unreachable = crate::praos_fixtures::variant(stray_parent, 2, 0x05, 9);
        assert!(unreachable.vrf < high.vrf);

        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("volatile");
        {
            let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
            db.add_block(
                high.hash,
                high.slot,
                high.block_no,
                anchor,
                high.cbor.clone(),
            );
            db.add_block(
                unreachable.hash,
                unreachable.slot,
                unreachable.block_no,
                stray_parent,
                unreachable.cbor.clone(),
            );
        }
        let mut db = VolatileDB::open(&wal_dir, Durability::NoImmutableStore).unwrap();
        assert_eq!(
            db.get_tip().map(|t| t.1),
            Some(unreachable.hash),
            "without an anchor, selection ranges over everything stored"
        );
        let pruned = db.prune_unreachable_from(&anchor, 0);
        assert_eq!(pruned.at_or_below_anchor + pruned.above_anchor, 1);
        assert!(db.has_block(&unreachable.hash), "it stays stored");
        db.anchor_at(SlotNo(0), anchor);
        db.reselect_selected_chain();
        assert_eq!(db.get_tip().map(|t| t.1), Some(high.hash));
        assert!(db.is_on_selected_chain(&high.hash));
        let _ = low;
    }
}
