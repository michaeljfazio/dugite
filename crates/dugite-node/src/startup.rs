//! Pieces of the startup path: the invalid block cache, header prechecks and
//! the discovery of ledger snapshots on disk.
//!
//! # Mithril bypass (Invariant 6 exception)
//!
//! The Haskell architecture mandates that all new blocks enter the VolatileDB
//! first and only migrate to ImmutableDB via the background copy-to-immutable
//! thread (Invariant 6: "blocks enter VolatileDB only"). Mithril import is the
//! **one documented exception** to this rule.
//!
//! Mithril bulk import writes millions of already-finalised blocks *directly*
//! to ImmutableDB chunk files, bypassing the VolatileDB and chain selection
//! entirely. This is justified because:
//!
//! - Mithril blocks have been digest-verified against a trusted aggregator
//!   and a stake-threshold multi-signature. They are already trustworthy.
//! - They are far beyond rollback depth `k` — routing them through VolatileDB
//!   and chain selection would add O(4 million × chain-sel cost) overhead with
//!   zero benefit.
//! - After import the node always enters the normal startup path, which builds
//!   the ledger from the ImmutableDB tip produced by the import.
//!
//! No other code path may write directly to ImmutableDB outside of the
//! copy-to-immutable background thread and Mithril import.
//!
//! # Header validation prechecks
//!
//! Before a block from a peer is admitted to the VolatileDB and chain
//! selection, four lightweight prechecks are performed (matching Haskell's
//! `chainSelectionForBlock` header prechecks):
//!
//! 1. `block.slot > immutable_tip_slot` — the block is not already immutable.
//! 2. Block hash is not already present in the VolatileDB (dedup).
//! 3. Block hash is not in the invalid block cache.
//! 4. `block.prev_hash == immutable_tip_hash` OR `prev_hash` is a block hash
//!    already in the VolatileDB (the parent is reachable).
//!
//! Only after all four checks pass does the block enter VolatileDB.

// This module is new code not yet wired into the node startup path. All public
// items will be used in the integration step (Subsystem 4/6 wiring). Suppress
// dead-code warnings until that step completes.
#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tracing::warn;

use dugite_ledger::LedgerState;
use dugite_primitives::hash::Hash32;

// ─── InvalidBlockCache ───────────────────────────────────────────────────────

/// A cache of block hashes that have been definitively rejected as invalid.
///
/// Blocks in this cache are never re-admitted to the VolatileDB. The cache
/// survives rollbacks — once a block is known bad it stays bad regardless of
/// which fork the chain is on.
///
/// Currently in-memory only (cleared on restart). Future work: persist to disk
/// so that known-bad blocks are remembered across restarts, avoiding redundant
/// re-validation.
#[derive(Debug, Default)]
pub struct InvalidBlockCache {
    hashes: HashSet<Hash32>,
}

impl InvalidBlockCache {
    /// Create a new, empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark a block hash as definitively invalid.
    pub fn insert(&mut self, hash: Hash32) {
        self.hashes.insert(hash);
    }

    /// Check whether a block hash is in the cache.
    pub fn contains(&self, hash: &Hash32) -> bool {
        self.hashes.contains(hash)
    }

    /// Number of entries in the cache.
    pub fn len(&self) -> usize {
        self.hashes.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }
}

/// Recover an `InvalidBlockCache` for the given database path.
///
/// Currently always returns an empty cache: invalid-block state is not yet
/// persisted to disk. In a future iteration this will load a small file written
/// by the addBlockRunner so that known-bad blocks survive node restarts.
///
/// # Parameters
///
/// - `_db_path` — Reserved for future use when persistence is added.
pub fn recover_invalid_cache(_db_path: &Path) -> InvalidBlockCache {
    InvalidBlockCache::new()
}

// ─── Header validation prechecks ─────────────────────────────────────────────

/// The result of running the header validation prechecks on an incoming block.
#[derive(Debug, PartialEq, Eq)]
pub enum HeaderPrecheckResult {
    /// All checks passed; the block may enter the VolatileDB.
    Ok,
    /// The block's slot is at or below the immutable tip — it is already
    /// immutable and cannot be a new volatile block.
    SlotNotAboveImmutableTip {
        block_slot: u64,
        immutable_tip_slot: u64,
    },
    /// The block is already present in the VolatileDB (duplicate).
    AlreadyInVolatileDb { hash: Hash32 },
    /// The block is in the invalid block cache.
    InvalidBlockCacheHit { hash: Hash32 },
    /// The block's `prev_hash` does not connect to either the immutable tip or
    /// any known VolatileDB block — the parent is unreachable.
    PrevHashUnreachable { prev_hash: Hash32 },
}

/// Perform tentative header validation prechecks before admitting a block to
/// VolatileDB and chain selection.
///
/// Matches Haskell's `chainSelectionForBlock` prechecks in
/// `ChainDB/Impl/ChainSel.hs`. These checks are inexpensive (no CBOR decode,
/// no ledger state access) and gate all the expensive work that follows.
///
/// # Parameters
///
/// - `hash` — Header hash of the candidate block.
/// - `slot` — Slot number of the candidate block.
/// - `prev_hash` — `prev_hash` field from the candidate block's header.
/// - `immutable_tip_slot` — Slot of the current immutable tip (0 for genesis).
/// - `immutable_tip_hash` — Hash of the current immutable tip
///   (`Hash32::ZERO` if the ImmutableDB is empty).
/// - `volatile_has_block` — Closure that returns `true` if the given hash is
///   already present in the VolatileDB.
/// - `invalid_cache` — Invalid block cache to check.
pub fn check_header_preconditions(
    hash: &Hash32,
    slot: u64,
    prev_hash: &Hash32,
    immutable_tip_slot: u64,
    immutable_tip_hash: &Hash32,
    volatile_has_block: impl Fn(&Hash32) -> bool,
    invalid_cache: &InvalidBlockCache,
) -> HeaderPrecheckResult {
    // Check 1: slot must be strictly above the immutable tip slot.
    // A block at or below the immutable tip is already finalised and can never
    // be a new candidate on the volatile chain.
    if slot <= immutable_tip_slot {
        return HeaderPrecheckResult::SlotNotAboveImmutableTip {
            block_slot: slot,
            immutable_tip_slot,
        };
    }

    // Check 2: not a duplicate already in VolatileDB.
    if volatile_has_block(hash) {
        return HeaderPrecheckResult::AlreadyInVolatileDb { hash: *hash };
    }

    // Check 3: not in the invalid block cache.
    if invalid_cache.contains(hash) {
        return HeaderPrecheckResult::InvalidBlockCacheHit { hash: *hash };
    }

    // Check 4: prev_hash must connect to the immutable tip or to a known
    // VolatileDB block. An orphan whose parent is unknown would never be
    // selected by chain selection, but we reject it early to avoid filling
    // the VolatileDB with unreachable blocks.
    //
    // Special case: if the immutable tip is genesis (slot 0, ZERO hash) we
    // accept any prev_hash that equals the immutable tip hash. This handles
    // the very first block on a fresh chain (its prev_hash is the genesis
    // hash, which may not be ZERO for Shelley-first networks).
    let connects_to_immutable = prev_hash == immutable_tip_hash;
    let connects_to_volatile = volatile_has_block(prev_hash);
    if !connects_to_immutable && !connects_to_volatile {
        return HeaderPrecheckResult::PrevHashUnreachable {
            prev_hash: *prev_hash,
        };
    }

    HeaderPrecheckResult::Ok
}

// ─── Snapshot discovery ───────────────────────────────────────────────────────

/// A discovered snapshot file together with the ledger slot encoded in its
/// header (read without full deserialisation where possible).
pub(crate) struct SnapshotCandidate {
    pub(crate) path: PathBuf,
    /// Slot encoded in the snapshot's ledger tip. Used to select the best
    /// snapshot at or below the immutable tip.
    pub(crate) ledger_slot: u64,
}

/// Enumerate all `ledger-snapshot-epoch*.bin` files in `db_path` and return
/// them sorted by ledger slot descending (newest first).
///
/// Each candidate requires loading the snapshot to check its exact ledger tip.
/// We accept this cost during startup — it is bounded by the number of retained
/// snapshots (≤ 2 by default) and happens only once per start.
pub(crate) fn enumerate_snapshots(db_path: &Path) -> Vec<SnapshotCandidate> {
    let mut candidates: Vec<SnapshotCandidate> = Vec::new();

    let Ok(entries) = std::fs::read_dir(db_path) else {
        return candidates;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();

        // New format: ledger-snapshot-epoch{E}-slot{S}.bin — slot in filename.
        if let Some(slot) = parse_slot_from_snapshot_filename(&name_str) {
            candidates.push(SnapshotCandidate {
                path,
                ledger_slot: slot,
            });
            continue;
        }

        // Legacy format: ledger-snapshot-epoch{E}.bin or ledger-snapshot.bin.
        // Must fully deserialize to extract the slot (backward compat).
        let is_epoch = name_str.starts_with("ledger-snapshot-epoch") && name_str.ends_with(".bin");
        let is_latest = name_str == "ledger-snapshot.bin";
        if !is_epoch && !is_latest {
            continue;
        }

        match LedgerState::load_snapshot(&path) {
            Ok(state) => {
                let ledger_slot = state.tip.point.slot().map(|s| s.0).unwrap_or(0);
                candidates.push(SnapshotCandidate { path, ledger_slot });
            }
            Err(e) => {
                warn!(
                    path = %path.display(),
                    "Startup: ignoring unreadable snapshot: {e}"
                );
            }
        }
    }

    // Sort newest-first so the first suitable candidate can be taken directly.
    candidates.sort_by_key(|r| std::cmp::Reverse(r.ledger_slot));
    candidates
}

/// Extract the slot number from a new-format snapshot filename.
///
/// Matches `ledger-snapshot-epoch{E}-slot{S}.bin` and returns `S`.
fn parse_slot_from_snapshot_filename(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("ledger-snapshot-epoch")?;
    let rest = rest.strip_suffix(".bin")?;
    let slot_part = rest.split("-slot").nth(1)?;
    slot_part.parse::<u64>().ok()
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;

    // ── InvalidBlockCache ─────────────────────────────────────────────────────

    #[test]
    fn invalid_cache_insert_and_contains() {
        let mut cache = InvalidBlockCache::new();
        assert!(cache.is_empty());

        let h1 = Hash32::from_bytes([1u8; 32]);
        let h2 = Hash32::from_bytes([2u8; 32]);
        cache.insert(h1);

        assert!(cache.contains(&h1));
        assert!(!cache.contains(&h2));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn invalid_cache_duplicate_insert() {
        let mut cache = InvalidBlockCache::new();
        let h = Hash32::from_bytes([42u8; 32]);
        cache.insert(h);
        cache.insert(h); // duplicate — must not panic or double-count
        assert_eq!(cache.len(), 1);
    }

    // ── recover_invalid_cache ─────────────────────────────────────────────────

    #[test]
    fn recover_invalid_cache_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = recover_invalid_cache(tmp.path());
        assert!(cache.is_empty());
    }

    // ── Header validation prechecks ───────────────────────────────────────────

    /// Build a simple closure that checks a fixed set of "known" volatile hashes.
    fn make_volatile_checker(known: &[Hash32]) -> impl Fn(&Hash32) -> bool + '_ {
        |h| known.contains(h)
    }

    #[test]
    fn precheck_ok_connects_to_immutable_tip() {
        let immutable_hash = Hash32::from_bytes([10u8; 32]);
        let block_hash = Hash32::from_bytes([20u8; 32]);
        let cache = InvalidBlockCache::new();

        let result = check_header_preconditions(
            &block_hash,
            /* slot */ 100,
            /* prev_hash */ &immutable_hash,
            /* immutable_tip_slot */ 50,
            /* immutable_tip_hash */ &immutable_hash,
            make_volatile_checker(&[]),
            &cache,
        );

        assert_eq!(result, HeaderPrecheckResult::Ok);
    }

    #[test]
    fn precheck_ok_connects_to_volatile_parent() {
        let immutable_hash = Hash32::from_bytes([10u8; 32]);
        let parent_hash = Hash32::from_bytes([15u8; 32]); // in volatile
        let block_hash = Hash32::from_bytes([20u8; 32]);
        let cache = InvalidBlockCache::new();

        let result = check_header_preconditions(
            &block_hash,
            100,
            &parent_hash,
            50,
            &immutable_hash,
            make_volatile_checker(&[parent_hash]),
            &cache,
        );

        assert_eq!(result, HeaderPrecheckResult::Ok);
    }

    #[test]
    fn precheck_fails_slot_at_immutable_tip() {
        let immutable_hash = Hash32::from_bytes([10u8; 32]);
        let block_hash = Hash32::from_bytes([20u8; 32]);
        let cache = InvalidBlockCache::new();

        // Block slot == immutable tip slot — should fail.
        let result = check_header_preconditions(
            &block_hash,
            50, // same as immutable tip
            &immutable_hash,
            50,
            &immutable_hash,
            make_volatile_checker(&[]),
            &cache,
        );

        assert!(matches!(
            result,
            HeaderPrecheckResult::SlotNotAboveImmutableTip { .. }
        ));
    }

    #[test]
    fn precheck_fails_slot_below_immutable_tip() {
        let immutable_hash = Hash32::from_bytes([10u8; 32]);
        let block_hash = Hash32::from_bytes([20u8; 32]);
        let cache = InvalidBlockCache::new();

        let result = check_header_preconditions(
            &block_hash,
            30, // older than immutable tip
            &immutable_hash,
            50,
            &immutable_hash,
            make_volatile_checker(&[]),
            &cache,
        );

        assert!(matches!(
            result,
            HeaderPrecheckResult::SlotNotAboveImmutableTip { .. }
        ));
    }

    #[test]
    fn precheck_fails_already_in_volatile() {
        let immutable_hash = Hash32::from_bytes([10u8; 32]);
        let block_hash = Hash32::from_bytes([20u8; 32]);
        let cache = InvalidBlockCache::new();

        let result = check_header_preconditions(
            &block_hash,
            100,
            &immutable_hash,
            50,
            &immutable_hash,
            // block_hash itself is "already in volatile"
            make_volatile_checker(&[block_hash]),
            &cache,
        );

        assert!(matches!(
            result,
            HeaderPrecheckResult::AlreadyInVolatileDb { .. }
        ));
    }

    #[test]
    fn precheck_fails_invalid_block_cache_hit() {
        let immutable_hash = Hash32::from_bytes([10u8; 32]);
        let block_hash = Hash32::from_bytes([20u8; 32]);
        let mut cache = InvalidBlockCache::new();
        cache.insert(block_hash);

        let result = check_header_preconditions(
            &block_hash,
            100,
            &immutable_hash,
            50,
            &immutable_hash,
            make_volatile_checker(&[]),
            &cache,
        );

        assert!(matches!(
            result,
            HeaderPrecheckResult::InvalidBlockCacheHit { .. }
        ));
    }

    #[test]
    fn precheck_fails_prev_hash_unreachable() {
        let immutable_hash = Hash32::from_bytes([10u8; 32]);
        let block_hash = Hash32::from_bytes([20u8; 32]);
        let orphan_parent = Hash32::from_bytes([99u8; 32]); // unknown
        let cache = InvalidBlockCache::new();

        let result = check_header_preconditions(
            &block_hash,
            100,
            &orphan_parent, // not immutable tip, not in volatile
            50,
            &immutable_hash,
            make_volatile_checker(&[]),
            &cache,
        );

        assert!(matches!(
            result,
            HeaderPrecheckResult::PrevHashUnreachable { .. }
        ));
    }

    // ── Header precheck: slot boundary edge cases ─────────────────────────────

    #[test]
    fn precheck_slot_exactly_one_above_tip_is_ok() {
        let immutable_hash = Hash32::from_bytes([10u8; 32]);
        let block_hash = Hash32::from_bytes([20u8; 32]);
        let cache = InvalidBlockCache::new();

        let result = check_header_preconditions(
            &block_hash,
            51, // exactly 1 above immutable tip at 50
            &immutable_hash,
            50,
            &immutable_hash,
            make_volatile_checker(&[]),
            &cache,
        );

        assert_eq!(result, HeaderPrecheckResult::Ok);
    }

    // ── recover_invalid_cache independence from path ───────────────────────────

    #[test]
    fn recover_invalid_cache_path_does_not_exist_is_ok() {
        // Path that does not exist — should not panic, just return empty cache.
        let cache = recover_invalid_cache(Path::new("/nonexistent/path/that/never/exists"));
        assert!(cache.is_empty());
    }

    // ── Snapshot filename parsing (#410) ─────────────────────────────────────

    #[test]
    fn parse_slot_from_filename_new_format() {
        assert_eq!(
            parse_slot_from_snapshot_filename("ledger-snapshot-epoch5-slot12345.bin"),
            Some(12345)
        );
    }

    #[test]
    fn parse_slot_from_filename_large_values() {
        assert_eq!(
            parse_slot_from_snapshot_filename("ledger-snapshot-epoch999-slot87654321.bin"),
            Some(87654321)
        );
    }

    #[test]
    fn parse_slot_from_filename_legacy_returns_none() {
        assert_eq!(
            parse_slot_from_snapshot_filename("ledger-snapshot-epoch5.bin"),
            None
        );
    }

    #[test]
    fn parse_slot_from_filename_latest_returns_none() {
        assert_eq!(
            parse_slot_from_snapshot_filename("ledger-snapshot.bin"),
            None
        );
    }

    #[test]
    fn parse_slot_from_filename_invalid_slot_returns_none() {
        assert_eq!(
            parse_slot_from_snapshot_filename("ledger-snapshot-epoch5-slotabc.bin"),
            None
        );
    }

    #[test]
    fn parse_slot_from_filename_no_bin_extension_returns_none() {
        assert_eq!(
            parse_slot_from_snapshot_filename("ledger-snapshot-epoch5-slot100"),
            None
        );
    }

    #[test]
    fn enumerate_snapshots_new_format_avoids_deserialization() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path();

        // Create a new-format snapshot file (contents don't matter — should not be read)
        std::fs::write(
            db_path.join("ledger-snapshot-epoch10-slot50000.bin"),
            b"garbage",
        )
        .unwrap();

        let candidates = enumerate_snapshots(db_path);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].ledger_slot, 50000);
    }

    #[test]
    fn enumerate_snapshots_sorts_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path();

        std::fs::write(db_path.join("ledger-snapshot-epoch5-slot10000.bin"), b"x").unwrap();
        std::fs::write(db_path.join("ledger-snapshot-epoch8-slot30000.bin"), b"x").unwrap();
        std::fs::write(db_path.join("ledger-snapshot-epoch6-slot20000.bin"), b"x").unwrap();

        let candidates = enumerate_snapshots(db_path);
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].ledger_slot, 30000);
        assert_eq!(candidates[1].ledger_slot, 20000);
        assert_eq!(candidates[2].ledger_slot, 10000);
    }
}
