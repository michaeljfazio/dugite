//! ChainSelQueue — sequential block processing queue, matching Haskell's
//! `addBlockAsync` / `addBlockRunner` pattern from `ChainSel.hs`.
//!
//! All blocks (whether received from peers or forged locally) enter the node
//! via a single bounded MPSC channel and are processed **one at a time** by
//! the [`add_block_runner`] task.  The sequential discipline means:
//!
//! * No concurrency hazard between chain selection and storage writes.
//! * Invalid-block decisions are visible to every subsequent block immediately.
//! * Fork tracking is deterministic and audit-able.
//!
//! # Current State
//!
//! `add_block_runner` writes every valid, unknown block to the VolatileDB,
//! runs chain selection, and returns [`AddBlockResult::AddedAsTip`] when the
//! block extended the selected chain or [`AddBlockResult::StoredAsFork`] when
//! it was stored as a fork block.  The caller no longer needs a post-hoc tip
//! re-lookup to distinguish the two cases.
//!
//! # Haskell reference
//!
//! `ouroboros-consensus ChainDB/Impl/ChainSel.hs` — `addBlockAsync`,
//! `addBlockRunner`, `chainSelectionForBlock`.
//!
//! # Invariants
//!
//! * Only one outstanding `add_block_runner` task must run per `ChainSelQueue`.
//! * Blocks are stored to VolatileDB **before** any chain-selection logic runs.
//! * Once a block is in the invalid-block cache, it can never become valid.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, RwLock};
use tracing::{debug, error, info, trace, warn};

use dugite_consensus::SelectView;
use dugite_primitives::hash::{BlockHeaderHash, Hash32};
use dugite_primitives::leios::LeiosPoint;
use dugite_primitives::time::{BlockNo, SlotNo};

use crate::chain_db::{ChainDB, SharedChainDb};

// ---------------------------------------------------------------------------
// Public message types
// ---------------------------------------------------------------------------

/// Message sent to the chain-selection background task.
///
/// Currently there is only one variant; future work may add `Shutdown`,
/// `Flush`, or priority hint messages.
#[allow(clippy::large_enum_variant)] // AddBlock dominates the queue; boxing would churn every producer for no win
pub enum ChainSelMessage {
    /// Request to add a block to the chain.
    ///
    /// The block is identified by its header hash plus enough metadata to
    /// write it to storage without re-parsing the CBOR.  The `result_tx`
    /// oneshot is fulfilled when the runner finishes processing the block.
    AddBlock {
        /// Blake2b-256 hash of the block header.
        hash: BlockHeaderHash,
        /// Absolute slot number of the block.
        slot: SlotNo,
        /// Sequential block number (height).
        block_no: BlockNo,
        /// Hash of the predecessor block (links the chain).
        prev_hash: BlockHeaderHash,
        /// Raw CBOR bytes of the complete block.
        cbor: Vec<u8>,
        /// What the chain order reads from the block (#497). `None` for callers
        /// that have none; then only a longer chain is preferred.
        view: Option<SelectView>,
        /// Fulfillment channel for the processing result.
        result_tx: oneshot::Sender<AddBlockResult>,
    },

    /// Re-run chain selection with no new block — Haskell
    /// `ChainSelReprocessLoEBlocks`. Sent when the Limit on Eagerness
    /// changes (or the GSM enters CaughtUp) so blocks whose adoption was
    /// deferred by `trimToLoE` get re-evaluated even when no further block
    /// arrives. Returns the selection outcome: `TriggeredFork` when a
    /// deferred candidate is now adoptable, `StoredAsFork` when nothing
    /// changed.
    ReprocessLoE {
        /// The rest of a selection whose best candidate was refused (`None` for
        /// a plain reprocess).
        failed: Option<FailedSwitch>,
        /// Fulfillment channel for the selection outcome.
        result_tx: oneshot::Sender<AddBlockResult>,
    },
}

/// A selection that has to go on because the replay of the candidate it chose
/// was refused (Haskell `chainSelection`'s `go`, `Impl/ChainSel.hs` L1115-1188:
/// the candidates are cut before the refused block, `truncateRejectedBlocks`,
/// and those still preferable to the CURRENT chain are tried).
///
/// Haskell validates a candidate before it replaces the current chain. dugite
/// has switched the selection by then and rolled it back to the intersection,
/// so the chain that was selected has to be named to compete as the current
/// one, and with it the candidates of that selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailedSwitch {
    /// The block whose arrival started the selection: only candidates containing
    /// it are considered. `None` for a reprocess, which considers all.
    pub trigger: Option<BlockHeaderHash>,
    /// The tip of the chain selected before the switch, `None` when the switch
    /// only extended the selection. A candidate must be strictly preferred over
    /// it.
    pub incumbent: Option<BlockHeaderHash>,
    /// The blocks of each plan tried so far, oldest first. A refused block may
    /// be gone from the store, which cuts the candidates it was in off from
    /// `trigger`; what precedes it is still a candidate.
    pub tried: Vec<Vec<BlockHeaderHash>>,
}

/// Which stored chains a selection pass looks at.
enum Candidates {
    /// Those containing this block, which was just stored
    /// (`chainSelectionForBlock`).
    Containing(BlockHeaderHash),
    /// All (`ChainSelReprocessLoEBlocks`).
    All,
    /// Those of a selection that goes on.
    After(FailedSwitch),
}

/// Result returned to the caller after `AddBlock` is processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddBlockResult {
    /// The block was stored and is the new selected-chain tip.
    ///
    /// The caller's submitted block IS the new tip iff `tip_hash` equals
    /// the hash they submitted. If the block was stored but another block
    /// already extended the tip in a race, this variant is NOT returned —
    /// see `StoredAsFork`.
    ///
    /// Mirrors Haskell's `SuccesfullyAddedBlock (Point blk)` in
    /// `Storage/ChainDB/API.hs` — the new tip point is always carried.
    AddedAsTip {
        tip_hash: BlockHeaderHash,
        tip_slot: SlotNo,
        tip_block_no: BlockNo,
    },
    /// The block was stored in the VolatileDB but is NOT on the selected
    /// chain (a fork block with reachable ancestry but not winning chain
    /// selection).
    StoredAsFork,
    /// The block failed validation. The reason string is human-readable.
    Invalid(String),
    /// The block could not be written to the VolatileDB, and nothing changed. It
    /// says nothing about the block or who sent it: the node must stop (see
    /// [`crate::StopCause`]).
    StorageFailed(String),
    /// The block was already present in either the VolatileDB or ImmutableDB.
    AlreadyKnown,
    /// The block was ignored: its number is at or below the immutable tip's, so
    /// no chain through it can be adopted. It is not stored, not marked invalid,
    /// and no fault of the peer that sent it (Haskell's
    /// `IgnoreBlockOlderThanImmTip`).
    OlderThanImmutableTip,
    /// Chain selection switched to a strictly-longer competing fork. The
    /// VolatileDB has already updated `selected_chain`. The caller must
    /// rollback the ledger to `intersection_hash`/`intersection_slot`.
    ///
    /// Matches Haskell `ChainDiff` (Paths.hs:~55).
    TriggeredFork {
        /// Common ancestor of the old and new chains (the fork point).
        intersection_hash: BlockHeaderHash,
        /// Slot of the intersection block, pre-resolved by VolatileDB so the
        /// caller can build a rollback `Point` without a second lookup.
        intersection_slot: SlotNo,
        /// Hashes of blocks on the old chain to roll back, newest-first.
        rollback: Vec<BlockHeaderHash>,
        /// Hashes of blocks on the new chain to apply, oldest-first.
        apply: Vec<BlockHeaderHash>,
    },
}

// ---------------------------------------------------------------------------
// Invalid-block cache
// ---------------------------------------------------------------------------

/// Whose failure an entry of the invalid-block cache records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidCause {
    /// The block breaks a rule: every node refuses it.
    Block,
    /// We could not judge or apply it. It is not selected, but no peer is held
    /// to it: other nodes can have it on their chain.
    Ours,
    /// None. The block certifies this endorser block, and is not selected before
    /// the node has all of it.
    Waits(LeiosPoint),
}

/// An entry in the invalid-block cache.
struct InvalidEntry {
    cause: InvalidCause,
    /// The slot of the block.
    slot: SlotNo,
    /// Human-readable reason the block was rejected.
    reason: String,
    /// Monotonic instant at which this entry was inserted.
    inserted_at: Instant,
}

/// The blocks that were refused: Haskell's `cdbInvalid` (`ChainDbEnv`,
/// ouroboros-consensus 5.5.0.0).
///
/// `add_block_runner` asks it before it stores a block, chain selection adopts no
/// chain through one of its blocks, and ChainSync ends the session of a peer whose
/// chain has one that is at fault itself ([`Self::refuted`]).
///
/// As in Haskell, an entry is kept until the immutable tip is past the slot of the
/// block (`garbageCollectBlocks`, `ChainDB/Impl/Background.hs` L454-458:
/// `Map.filter ((>= slotNo) . invalidBlockSlotNo)`). No chain that can still be
/// selected has the block then.
///
/// Two things are our own:
///
/// - A block that only we could not judge ([`InvalidCause::Ours`], unknown to
///   Haskell) is forgotten after `ttl`: it can be on everybody else's chain, and
///   may be tried again.
/// - There are at most [`Self::MAX_ENTRIES`]. The slot is the peer's to choose, so
///   entries from far ahead would never leave. The oldest one makes room, with a
///   warning.
///
/// Forgetting an entry costs only work: the block is judged again if it is offered
/// again, and refused for the same reason. It never makes a block invalid, so no
/// peer is held to anything by it.
pub struct InvalidBlockCache {
    /// Map from block hash to invalidation reason and insertion instant.
    entries: HashMap<BlockHeaderHash, InvalidEntry>,
    /// How long a block that only we could not judge is kept.
    ttl: Duration,
    /// Insertion-order queue for FIFO eviction (oldest first).
    order: std::collections::VecDeque<BlockHeaderHash>,
    /// How many entries had to make room for another.
    evicted: u64,
    /// Stored blocks whose slot has not come yet, with that slot. They are not
    /// invalid: chain selection passes over them until they are released.
    early: HashMap<BlockHeaderHash, SlotNo>,
    /// Stored blocks with a valid certificate of an endorser block that is not
    /// complete, with their slot and the endorser block. As in Haskell they count
    /// as absent (`ignoreParkedCertRB`, ouroboros-consensus 12.0.1
    /// `ChainDB/Impl/Leios.hs`). A quorum of the stake signs each certificate, so
    /// nobody can fill this.
    waiting: HashMap<BlockHeaderHash, (SlotNo, LeiosPoint)>,
    /// Marked changed by every insertion (the fingerprint of Haskell's
    /// `cdbInvalid`).
    changed: tokio::sync::watch::Sender<()>,
}

impl InvalidBlockCache {
    /// Maximum number of entries retained without eviction. Haskell's map has no
    /// bound but the immutable tip.
    pub const MAX_ENTRIES: usize = 1_024;

    /// How long a block that only we could not judge is kept: 10 minutes.
    pub const DEFAULT_TTL: Duration = Duration::from_secs(600);

    /// Create a new cache with the default capacity and TTL.
    pub fn new() -> Self {
        Self::with_ttl(Self::DEFAULT_TTL)
    }

    /// Create a new cache with a custom TTL.  Useful in tests.
    pub fn with_ttl(ttl: Duration) -> Self {
        InvalidBlockCache {
            entries: HashMap::new(),
            ttl,
            order: std::collections::VecDeque::new(),
            evicted: 0,
            early: HashMap::new(),
            waiting: HashMap::new(),
            changed: tokio::sync::watch::Sender::new(()),
        }
    }

    /// Wakes when a block is added.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// Why the block is invalid on every node (Haskell `getIsInvalidBlock`).
    /// `None` also for one that only we could not judge.
    pub fn refuted(&self, hash: &BlockHeaderHash) -> Option<&str> {
        self.entries
            .get(hash)
            .filter(|e| e.cause == InvalidCause::Block)
            .map(|e| e.reason.as_str())
    }

    /// Insert the block `hash` of `slot` into the cache with the given rejection reason.
    ///
    /// If the cache has reached [`MAX_ENTRIES`], the oldest entry is evicted
    /// first.  If `hash` is already present its entry is updated in-place
    /// (TTL reset, reason updated) without affecting the eviction queue order,
    /// but an invalid block stays one if we cannot judge it another time.
    pub fn insert(&mut self, hash: BlockHeaderHash, slot: SlotNo, reason: String) {
        self.insert_for(hash, slot, reason, InvalidCause::Block);
    }

    /// [`Self::insert`] with whose failure it is.
    pub fn insert_for(
        &mut self,
        hash: BlockHeaderHash,
        slot: SlotNo,
        reason: String,
        cause: InvalidCause,
    ) {
        if let InvalidCause::Waits(endorser_block) = cause {
            self.waiting.insert(hash, (slot, endorser_block));
            return;
        }
        if cause == InvalidCause::Ours && self.refuted(&hash).is_some() {
            return;
        }
        self.changed.send_replace(());
        if let Some(entry) = self.entries.get_mut(&hash) {
            // Refresh the existing entry in-place; no queue change needed.
            entry.cause = cause;
            entry.reason = reason;
            entry.inserted_at = Instant::now();
            return;
        }

        // Evict oldest entry if at capacity.
        if self.entries.len() >= Self::MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
                // Whoever fills the cache must not fill the log with it.
                if self.evicted.is_multiple_of(Self::MAX_ENTRIES as u64) {
                    warn!(
                        entries = Self::MAX_ENTRIES,
                        forgotten = self.evicted + 1,
                        forgotten_block = %oldest.to_hex(),
                        "Too many invalid blocks to remember: the oldest are forgotten, and \
                         judged again if they are offered again"
                    );
                }
                self.evicted += 1;
            }
        }

        self.entries.insert(
            hash,
            InvalidEntry {
                cause,
                slot,
                reason,
                inserted_at: Instant::now(),
            },
        );
        self.order.push_back(hash);
    }

    /// Forget the blocks from before `slot`, that of the immutable tip. Nobody is
    /// woken: this makes no block invalid (Haskell keeps the fingerprint).
    pub fn forget_before(&mut self, slot: SlotNo) {
        self.waiting.retain(|_, (at, _)| *at >= slot);
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.slot >= slot);
        if self.entries.len() < before {
            let entries = &self.entries;
            self.order.retain(|hash| entries.contains_key(hash));
        }
    }

    /// Look up a block hash in the cache.
    ///
    /// Returns `Some(reason)` if the block is known-invalid and its cache
    /// entry has not expired.  Expired entries are lazily removed.
    ///
    /// Returns `None` if the block is unknown or its entry has expired.
    pub fn get(&mut self, hash: &BlockHeaderHash) -> Option<&str> {
        self.get_at(hash, Instant::now())
    }

    /// [`Self::get`] at the time `now`.
    fn get_at(&mut self, hash: &BlockHeaderHash, now: Instant) -> Option<&str> {
        if let Some(entry) = self.entries.get(hash) {
            if entry.cause == InvalidCause::Block
                || now.saturating_duration_since(entry.inserted_at) < self.ttl
            {
                // Entry is still valid — return a reference to the reason.
                // Safety: re-borrow through the map for lifetime correctness.
                return self.entries.get(hash).map(|e| e.reason.as_str());
            }
            // Entry has expired — remove it lazily.
            self.entries.remove(hash);
            // Also remove from the order queue (O(n) but rare in practice).
            self.order.retain(|h| h != hash);
        }
        None
    }

    /// Number of live (non-expired) entries in the cache.
    ///
    /// This is an *approximate* count because expiry is lazy — expired entries
    /// are only removed on [`get`] or when a new insert triggers eviction.
    /// Use this for monitoring/debugging, not for correctness decisions.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the cache contains no live entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Snapshot of all cached invalid-block hashes, for ancestry checks during
    /// chain selection (Haskell `truncateRejectedBlocks`: a candidate whose
    /// chain contains a known-invalid block must never be adopted).
    ///
    /// Includes any lazily-expired entries — that only ever over-rejects a
    /// candidate (conservatively safe), and the entry is purged on the next
    /// `get`. Callers should snapshot once and reuse; this is only consulted
    /// when the cache is non-empty (i.e. after a fork-replay failure).
    pub fn hash_set(&self) -> std::collections::HashSet<BlockHeaderHash> {
        self.entries.keys().copied().collect()
    }

    /// How many held blocks are kept in the store until their slot comes.
    pub const MAX_KEPT_EARLY: usize = 256;

    /// How far ahead of the clock the slot of such a block may be.
    pub const MAX_KEPT_EARLY_SLOTS: u64 = 3_600;

    /// Keep the stored block `hash` out of chain selection until its slot comes.
    /// Returns whether it should also be kept in the store until then: `latest` is
    /// the last slot that has come, and a peer must not fill the store with blocks
    /// from any later one.
    ///
    /// Haskell never adds such a block: its ChainSync client waits for the slot
    /// or drops the peer (`InFutureCheck`). dugite finds out when it applies the
    /// block, which is stored by then.
    pub fn hold_early(&mut self, hash: BlockHeaderHash, slot: SlotNo, latest: SlotNo) -> bool {
        self.early.insert(hash, slot);
        self.early.len() <= Self::MAX_KEPT_EARLY
            && slot.0 <= latest.0.saturating_add(Self::MAX_KEPT_EARLY_SLOTS)
    }

    /// The blocks held until their slot comes.
    pub fn early(&self) -> &HashMap<BlockHeaderHash, SlotNo> {
        &self.early
    }

    /// Let chain selection have the held blocks `release` accepts. Returns
    /// whether there was one.
    pub fn release_early(&mut self, release: impl Fn(&BlockHeaderHash, SlotNo) -> bool) -> bool {
        let before = self.early.len();
        self.early.retain(|hash, slot| !release(hash, *slot));
        self.early.len() < before
    }

    /// The blocks that wait for an endorser block, with their slot and that one.
    pub fn waiting(&self) -> &HashMap<BlockHeaderHash, (SlotNo, LeiosPoint)> {
        &self.waiting
    }

    /// Let chain selection have the blocks whose endorser block `is_complete`.
    /// Returns whether there was one.
    pub fn release_waiting(&mut self, is_complete: impl Fn(LeiosPoint) -> bool) -> bool {
        let before = self.waiting.len();
        self.waiting.retain(|_, (_, point)| !is_complete(*point));
        self.waiting.len() < before
    }

    /// The blocks no candidate may contain now: the invalid ones, those held
    /// until their slot comes and those that wait for an endorser block. `None`
    /// when there are none.
    pub fn excluded(&self) -> Option<HashSet<BlockHeaderHash>> {
        if self.is_empty() && self.early.is_empty() && self.waiting.is_empty() {
            return None;
        }
        let mut excluded = self.hash_set();
        excluded.extend(self.early.keys());
        excluded.extend(self.waiting.keys());
        Some(excluded)
    }
}

impl Default for InvalidBlockCache {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// add_block_runner
// ---------------------------------------------------------------------------

/// Background task that processes blocks from the [`ChainSelMessage`] queue.
///
/// This is the Rust equivalent of Haskell's `addBlockRunner` loop.  It must
/// run as exactly **one** `tokio::spawn`-ed task per [`ChainSelHandle`].
///
/// # Processing steps for each `AddBlock` message
///
/// 1. Return `OlderThanImmutableTip` for a block that is too old to matter, then
///    check VolatileDB and ImmutableDB — return `AlreadyKnown` if present.
/// 2. Check the invalid-block cache — return `Invalid` if previously rejected.
/// 3. Write to VolatileDB, leaving the selection alone.
/// 4. Run chain selection over the stored chains that contain the block.
/// 5. Return `AddedAsTip` if the selection was extended with the block alone,
///    `TriggeredFork` for any other change, else `StoredAsFork`.
///
/// # Arguments
///
/// * `rx` — receiving end of the MPSC queue.
/// * `chain_db` — shared ChainDB protected by a read-write lock.
/// * `invalid_cache` — shared invalid-block cache (also protected by a lock
///   so the handle can inspect it independently if needed).
pub async fn add_block_runner(
    mut rx: mpsc::Receiver<ChainSelMessage>,
    chain_db: Arc<SharedChainDb>,
    invalid_cache: Arc<RwLock<InvalidBlockCache>>,
    // #1057 half A: published by the node; gates `switch_chain`'s genesis arm.
    ledger_can_reach_origin: Arc<std::sync::atomic::AtomicBool>,
) {
    debug!("add_block_runner: started");

    while let Some(msg) = rx.recv().await {
        match msg {
            ChainSelMessage::AddBlock {
                hash,
                slot,
                block_no,
                prev_hash,
                cbor,
                view,
                result_tx,
            } => {
                let result = process_add_block(
                    &hash,
                    slot,
                    block_no,
                    prev_hash,
                    cbor,
                    view.as_ref(),
                    &chain_db,
                    &invalid_cache,
                    &ledger_can_reach_origin,
                )
                .await;

                trace!(
                    hash = %hash.to_hex(),
                    slot = slot.0,
                    block_no = block_no.0,
                    result = ?result,
                    "add_block_runner: processed block"
                );

                // A send failure means the caller dropped their receiver —
                // this is not an error; log at trace and continue.
                if result_tx.send(result).is_err() {
                    trace!(hash = %hash.to_hex(), "add_block_runner: result receiver dropped");
                }
            }
            ChainSelMessage::ReprocessLoE { failed, result_tx } => {
                let invalid_snapshot = invalid_cache.read().await.excluded();
                let candidates = failed.map_or(Candidates::All, Candidates::After);
                let result = run_selection_pass(
                    &mut *chain_db.write().await,
                    candidates,
                    invalid_snapshot.as_ref(),
                    true,
                    ledger_can_reach_origin.load(std::sync::atomic::Ordering::Relaxed),
                )
                .unwrap_or(AddBlockResult::StoredAsFork);
                if result_tx.send(result).is_err() {
                    trace!("add_block_runner: ReprocessLoE receiver dropped");
                }
            }
        }
    }

    debug!("add_block_runner: channel closed, exiting");
}

/// The tips of the stored chains a pass over `candidates` looks at, before the
/// LoE trims them, cut before the first block of `invalid` (the known-invalid
/// blocks and those held until their slot comes, [`InvalidBlockCache::excluded`]).
///
/// - `Containing(b)`: `constructPreferableCandidates` (`Impl/ChainSel.hs`
///   L739-771, ouroboros-consensus 5.5.0.0). `b` fits on the current chain or
///   is reachable from it through no invalid block, and is followed through its
///   stored, not invalid successors to the end. A chain without `b` is not a
///   candidate, however good; and `b` with an invalid block under it has none.
/// - `All`: `ChainSelReprocessLoEBlocks` (L377-418) does the same for every
///   successor of a block of the current chain, which is every stored chain
///   that leaves it. A stored chain is reached from its last block here, and
///   one that does not connect is refused by `switch_to_fork`.
/// - `After(failed)`: the candidates of the pass that chose the refused chain,
///   each cut before its first invalid block (`truncateRejectedBlocks`), and
///   the chain selected before it.
fn candidate_tips(
    db: &ChainDB,
    candidates: &Candidates,
    invalid: Option<&HashSet<Hash32>>,
) -> Vec<Hash32> {
    let cut = |tip: Hash32| match invalid {
        None => Some(tip),
        Some(inv) => db.valid_prefix_tip(&tip, inv),
    };
    let all = || -> Vec<Hash32> {
        db.get_all_fork_tips()
            .into_iter()
            .filter_map(|(tip, _, _)| cut(tip))
            .collect()
    };
    match candidates {
        Candidates::Containing(block) => {
            if invalid.is_some_and(|inv| {
                inv.contains(block) || db.has_invalid_ancestor_off_selection(block, inv)
            }) {
                debug!(
                    hash = %block.to_hex(),
                    "chain_sel: the block is, or follows, one no candidate may contain"
                );
                return Vec::new();
            }
            db.maximal_candidates(block, invalid)
        }
        Candidates::All => all(),
        Candidates::After(failed) => {
            let mut tips = match &failed.trigger {
                None => all(),
                Some(block) if db.get_volatile_block_meta(block).is_some() => db
                    .maximal_candidates(block, None)
                    .into_iter()
                    .filter_map(cut)
                    .collect(),
                Some(_) => Vec::new(),
            };
            for plan in &failed.tried {
                let kept = plan
                    .iter()
                    .take_while(|hash| {
                        db.get_volatile_block_meta(hash).is_some()
                            && !invalid.is_some_and(|inv| inv.contains(*hash))
                    })
                    .last();
                tips.extend(kept);
            }
            tips
        }
    }
}

/// One chain selection (Haskell `chainSelectionForBlock` /
/// `ChainSelReprocessLoEBlocks`) over the stored chains `candidates` names.
///
/// Applies `trimToLoE` to every candidate (identity when the LoE is disabled —
/// the praos fast path), keeps those preferred over the current chain, and
/// selects the best that connects to it.
///
/// Returns:
/// - `Some(AddedAsTip{..})` — the selection was extended with the added block
///   and nothing else;
/// - `Some(TriggeredFork{..})` — any other change of selection, for the caller
///   to replay on the ledger;
/// - `None` — the selection stands.
fn run_selection_pass(
    db: &mut ChainDB,
    candidates: Candidates,
    invalid: Option<&HashSet<Hash32>>,
    prefer_praos: bool,
    ledger_can_reach_origin: bool,
) -> Option<AddBlockResult> {
    if let Some(cause) = db.storage_failure().borrow().as_ref() {
        return Some(AddBlockResult::StorageFailed(cause.to_string()));
    }

    let current_tip_info = db.get_tip_info();
    let current_tip_block_no: u64 = current_tip_info
        .as_ref()
        .map(|(_slot, _hash, bn)| bn.0)
        .unwrap_or(0);

    let current_tip_hash = current_tip_info.as_ref().map(|(_, h, _)| *h);

    // The added block, when it fits on the current chain.
    let extension = match &candidates {
        Candidates::Containing(block) if db.fits_on_selection(block) => Some(*block),
        _ => None,
    };
    let incumbent = match &candidates {
        Candidates::After(failed) => failed.incumbent,
        _ => None,
    };

    // `trimToLoE` (Ouroboros Genesis): refresh the published LoE and trim every
    // candidate. `Allowed` passes through; `TrimmedTo` candidates participate as
    // their trimmed ancestor; `Deferred` candidates are invisible to this pass
    // and re-enter when the LoE changes. With the LoE disabled (praos) this is
    // the identity. The incumbent is the current chain, which is not trimmed.
    db.refresh_loe_view();
    let fork_tips: Vec<(Hash32, BlockNo, SlotNo)> = candidate_tips(db, &candidates, invalid)
        .into_iter()
        .filter_map(|tip| match db.loe_verdict(&tip) {
            crate::loe_trim::LoeVerdict::Allowed => Some(tip),
            crate::loe_trim::LoeVerdict::TrimmedTo(ancestor) => Some(ancestor),
            crate::loe_trim::LoeVerdict::Deferred => None,
        })
        .chain(incumbent)
        .filter_map(|tip| {
            db.get_volatile_block_meta(&tip)
                .map(|(slot, block_no)| (tip, block_no, slot))
        })
        .collect();

    // Whether the chain ending in `cand` beats the one ending in `best`. The block
    // numbers decide first; between chains of equal length the `SelectView`s do.
    // When a stored block does not decode there is no view, and `best` stands.
    //
    // `preferring` picks one of the two comparisons Haskell uses
    // (ouroboros-consensus 5.5.0.0):
    //  - against the current chain it is `preferAnchoredCandidate`, which
    //    restricts the VRF comparison to tips 5 slots apart from Conway on;
    //  - the ORDER among eligible candidates is `sortCandidates` via
    //    `compareAnchoredFragments` (`Util/AnchoredFragment.hs`), which is the
    //    total `Ord`: `comparePraos UnrestrictedVRFTiebreaker`. The restricted
    //    relation is not transitive, so it cannot order a set.
    fn beats(
        best: (&Hash32, u64),
        cand: (&Hash32, u64),
        db: &mut ChainDB,
        preferring: bool,
    ) -> bool {
        if cand.1 != best.1 {
            return cand.1 > best.1;
        }
        let (Some(best), Some(cand)) = (db.volatile_view(best.0), db.volatile_view(cand.0)) else {
            return false;
        };
        if preferring {
            best.prefers(&cand)
        } else {
            best.compare(&cand) == std::cmp::Ordering::Less
        }
    }

    // Candidates preferred over the CURRENT chain (the selected tip), as
    // Haskell's `constructPreferableCandidates` / `preferAnchoredCandidate`
    // filter them. Callers that submit without a view get the length rule alone.
    let preferred: Vec<(Hash32, BlockNo, SlotNo)> = {
        let mut out: Vec<(Hash32, BlockNo, SlotNo)> = Vec::new();
        for (h, bn, slot) in &fork_tips {
            // A chain that contains the current one and goes on is preferred over
            // it, also where the block number does not say so: the first block
            // of a chain (number 0) and a Byron EBB (its parent's number).
            let extends = match (&current_tip_info, &extension) {
                (None, _) => true,
                (Some(_), Some(block)) => db.stored_chain_contains(h, block),
                (Some((_, tip, _)), None) => db
                    .get_volatile_block_link(h)
                    .is_some_and(|(_, _, prev)| prev == *tip),
            };
            let wins = extends
                || match (prefer_praos, current_tip_hash.as_ref()) {
                    (true, Some(cur)) => beats((cur, current_tip_block_no), (h, bn.0), db, true),
                    _ => bn.0 > current_tip_block_no,
                };
            if wins {
                out.push((*h, *bn, *slot));
            }
        }
        // A fixed order, so ties between equally good candidates resolve the
        // same way on every run (the fork-tip set is a hash map).
        out.sort_by_key(|(h, _, _)| *h.as_bytes());
        out.dedup_by_key(|(h, _, _)| *h);
        out
    };

    // The best of `cands`. With an `incumbent` (the tip of the chain selected
    // before a failed switch, the current chain in Haskell's terms) among them,
    // only the candidates strictly preferred over it under the RESTRICTED
    // tiebreak are eligible; if none is, the incumbent stays. The eligible
    // ones (or all of `cands` when there is no incumbent) are ranked by the
    // total order: the maximum of length, then the unrestricted tiebreak.
    fn pick_best(
        cands: &[(Hash32, BlockNo, SlotNo)],
        incumbent: Option<Hash32>,
        db: &mut ChainDB,
    ) -> Option<usize> {
        if cands.is_empty() {
            return None;
        }
        let tip = |i: usize| (&cands[i].0, cands[i].1 .0);
        let inc = incumbent.and_then(|inc| cands.iter().position(|c| c.0 == inc));
        let eligible: Vec<usize> = match inc {
            Some(inc) => {
                let e: Vec<usize> = (0..cands.len())
                    .filter(|&i| i != inc && beats(tip(inc), tip(i), db, true))
                    .collect();
                if e.is_empty() {
                    return Some(inc);
                }
                e
            }
            None => (0..cands.len()).collect(),
        };
        let mut best = eligible[0];
        for &i in &eligible[1..] {
            if beats(tip(best), tip(i), db, false) {
                best = i;
            }
        }
        Some(best)
    }

    let mut remaining = preferred;
    while let Some(i) = pick_best(&remaining, incumbent, db) {
        let (fork_hash, fork_bn, fork_slot) = remaining.remove(i);
        if extension == Some(fork_hash) {
            db.extend_selection_with(&fork_hash);
            return Some(AddBlockResult::AddedAsTip {
                tip_hash: fork_hash,
                tip_slot: fork_slot,
                tip_block_no: fork_bn,
            });
        }
        info!(
            fork_hash = %fork_hash.to_hex(),
            fork_block_no = fork_bn.0,
            fork_slot = fork_slot.0,
            current_tip_block_no,
            "chain_sel: switching to a preferred chain"
        );

        if let Some(plan) = db.switch_to_fork(&fork_hash, ledger_can_reach_origin) {
            return Some(AddBlockResult::TriggeredFork {
                intersection_hash: plan.intersection,
                intersection_slot: SlotNo(plan.intersection_slot),
                rollback: plan.rollback,
                apply: plan.apply,
            });
        }
        // `switch_to_fork` returned None: the intersection is not
        // reachable within the VolatileDB window.  Per Haskell
        // `isReachable = Nothing` (`Paths.hs`), this is the
        // `StoreButDontChange` case for THIS candidate — the block stays in
        // VolatileDB and the next best candidate is tried, since an
        // unreachable chain is no candidate at all. The caller does NOT
        // attempt a ledger rollback for it; the block will re-enter chain
        // selection later if its ancestry becomes complete.
        // #1057: report the INPUTS to the decision, not just its outcome.
        //
        // "fork unreachable" is the same message whether the fork's root is genesis
        // or an unknown mid-chain hash, and whether the genesis arm was closed
        // because the ledger cannot reach Origin or because the root simply does not
        // anchor anywhere. Three separate live runs were spent guessing between those
        // cases from a log line that could not distinguish them.
        //
        // `ledger_can_reach_origin` is the one input a reader cannot recover from the
        // ChainDB afterwards, so it is the important one to state.
        warn!(
            fork_hash = %fork_hash.to_hex(),
            fork_block_no = fork_bn.0,
            fork_slot = fork_slot.0,
            current_tip_block_no,
            ledger_can_reach_origin,
            immutable_anchored = db.get_immutable_tip_point().is_some(),
            volatile_selected_len = db.volatile_selected_chain_count(),
            "chain_sel: fork unreachable — StoreButDontChange"
        );
    }

    None
}

/// Core processing logic for a single `AddBlock` message.
///
/// Extracted from the runner loop to make unit testing straightforward.
#[allow(clippy::too_many_arguments)]
async fn process_add_block(
    hash: &BlockHeaderHash,
    slot: SlotNo,
    block_no: BlockNo,
    prev_hash: BlockHeaderHash,
    cbor: Vec<u8>,
    view: Option<&SelectView>,
    chain_db: &Arc<SharedChainDb>,
    invalid_cache: &Arc<RwLock<InvalidBlockCache>>,
    // #1057 half A: gates `switch_chain`'s genesis-anchor arm.
    ledger_can_reach_origin: &Arc<std::sync::atomic::AtomicBool>,
) -> AddBlockResult {
    // --- Step 1: Age, then duplicate check (VolatileDB + ImmutableDB) ------
    //
    // In the order of Haskell's `chainSelSync` (ouroboros-consensus 5.5.0.0,
    // `ChainDB/Impl/ChainSel.hs` L432-448): too old, already stored, invalid.
    // The first two punish nobody; only the third does. An old block that is
    // also in the invalid cache is therefore ignored without a complaint.
    let immutable_slot = {
        // Acquire a read lock — no writes needed just for these checks.
        let db = chain_db.read().await;
        if db.is_older_than_immutable_tip(block_no, crate::chain_db::is_byron_ebb_envelope(&cbor)) {
            trace!(
                hash = %hash.to_hex(),
                block_no = block_no.0,
                "chain_sel: ignoring a block at or below the immutable tip"
            );
            return AddBlockResult::OlderThanImmutableTip;
        }
        if db.has_block(hash) {
            trace!(hash = %hash.to_hex(), "chain_sel: block already known");
            return AddBlockResult::AlreadyKnown;
        }
        db.get_immutable_tip_point().and_then(|tip| tip.slot())
    };

    // A block the node forged itself takes this same path (Haskell's forge
    // calls `ChainDB.addBlockAsync chainDB noPunish newBlock`, NodeKernel/
    // Forge.hs, ouroboros-consensus 5.5.0.0): it is stored and then selected
    // only if `trimToLoE` leaves it in a preferable candidate. In Genesis mode
    // an own block the Limit on Eagerness does not reach is stored and not
    // adopted, and the forge reports TraceDidntAdoptBlock.

    // --- Step 2: Invalid-block cache check ---------------------------------
    //
    // Reject the arriving block if it is itself known-invalid, and snapshot the
    // cache so Step 4 can refuse to adopt any fork whose ancestry contains a
    // known-invalid block (Haskell `truncateRejectedBlocks`). The snapshot is
    // `None` whenever the cache is empty — the normal case — so the ancestry
    // check is a zero-cost no-op during healthy sync.
    let invalid_snapshot: Option<HashSet<Hash32>> = {
        let mut cache = invalid_cache.write().await;
        if let Some(slot) = immutable_slot {
            cache.forget_before(slot);
        }
        if let Some(reason) = cache.get(hash) {
            debug!(
                hash = %hash.to_hex(),
                reason,
                "chain_sel: block is in invalid cache"
            );
            return AddBlockResult::Invalid(reason.to_owned());
        }
        cache.excluded()
    };

    // --- Step 3: Write to VolatileDB ---------------------------------------
    // --- Step 4: Chain selection (Haskell `chainSelectionForBlock`) ---------
    //
    // `chainSelSync` writes the block and then selects among the chains that
    // contain it (`Impl/ChainSel.hs` L451-457). Under one lock: nobody sees the
    // block stored and not yet considered.
    let mut db = chain_db.write().await;
    if let Err(e) = db.store_block(
        hash.to_owned(),
        slot,
        block_no,
        prev_hash,
        cbor,
        view.cloned(),
    ) {
        error!(
            hash = %hash.to_hex(),
            error = %e,
            "chain_sel: failed to write block to VolatileDB"
        );
        return AddBlockResult::StorageFailed(e.to_string());
    }
    run_selection_pass(
        &mut db,
        Candidates::Containing(*hash),
        invalid_snapshot.as_ref(),
        view.is_some(),
        ledger_can_reach_origin.load(std::sync::atomic::Ordering::Relaxed),
    )
    .unwrap_or(AddBlockResult::StoredAsFork)
}

// ---------------------------------------------------------------------------
// ChainSelHandle
// ---------------------------------------------------------------------------

/// Client-side handle for submitting blocks to the chain-selection queue.
///
/// Cheap to clone — it is just an `mpsc::Sender` plus a reference to the
/// shared invalid-block cache.  Each handle can be given to a different
/// subsystem (sync pipeline, block forger, test harness) independently.
///
/// # Example
///
/// ```rust,ignore
/// let (handle, runner_future) = ChainSelHandle::new(chain_db.clone());
/// tokio::spawn(runner_future);
///
/// let result = handle
///     .submit_block(hash, slot, block_no, prev_hash, cbor)
///     .await
///     .unwrap();
/// ```
#[derive(Clone)]
pub struct ChainSelHandle {
    tx: mpsc::Sender<ChainSelMessage>,
    /// Shared invalid-block cache.  Exposed so callers can pre-seed the cache
    /// (e.g. from a persisted blacklist) or inspect it for monitoring.
    pub invalid_cache: Arc<RwLock<InvalidBlockCache>>,
    /// #1057: can the LEDGER be rolled back to Origin?
    ///
    /// NOT "is the ledger at Origin" — that gate was implemented, measured, and
    /// found too narrow: holding ANY chain disqualified the longer one, including a
    /// chain adopted seconds earlier from a peer that was itself broken. On the
    /// devnet a node that had just reset re-adopted a stale 10-block chain from its
    /// sibling and was wedged again 30 seconds later against the canonical
    /// 155-block chain.
    ///
    /// The real predicate is that a rollback to Origin is EXECUTABLE, which holds
    /// when the LedgerSeq's anchor IS Origin and the window is coherent:
    /// `find_rollback_n(Origin)` then returns `Some(deltas.len())` — the
    /// full-rewind-to-anchor case — so no snapshot and no re-initialisation is
    /// needed. A snapshot-restored ledger has a non-Origin anchor, which is exactly
    /// why the earlier attempt hit "Rollback target outside LedgerSeq volatile
    /// window AND no canonical snapshot available".
    ///
    /// `dugite-storage` sits below `dugite-ledger` and cannot read either, so the
    /// node publishes the answer via
    /// [`ChainSelHandle::set_ledger_can_reach_origin`].
    ///
    /// Defaults to `false`, the conservative direction: the genesis arm stays off,
    /// i.e. exactly the pre-#1057 behaviour. A caller that forgets to publish loses
    /// the fix, never correctness.
    ledger_can_reach_origin: Arc<std::sync::atomic::AtomicBool>,
}

impl ChainSelHandle {
    /// Default MPSC channel capacity.
    ///
    /// Chosen to be large enough to absorb a burst of pipelined block-fetch
    /// responses (pipeline depth is typically 300) while keeping backpressure
    /// intact.  When the queue fills the sender will apply natural backpressure
    /// via `await` in [`submit_block`].
    pub const DEFAULT_CHANNEL_CAPACITY: usize = 512;

    /// Create a new `ChainSelHandle` and return the associated runner future.
    ///
    /// Callers MUST spawn the returned future (via `tokio::spawn`) before
    /// calling `submit_block`.
    ///
    /// ```rust,ignore
    /// let (handle, runner) = ChainSelHandle::new(chain_db);
    /// tokio::spawn(runner);
    /// ```
    pub fn new(chain_db: Arc<SharedChainDb>) -> (Self, impl std::future::Future<Output = ()>) {
        Self::with_capacity(chain_db, Self::DEFAULT_CHANNEL_CAPACITY)
    }

    /// Create with a custom channel capacity.  Primarily useful in tests.
    pub fn with_capacity(
        chain_db: Arc<SharedChainDb>,
        capacity: usize,
    ) -> (Self, impl std::future::Future<Output = ()>) {
        let invalid_cache = Arc::new(RwLock::new(InvalidBlockCache::new()));
        let (tx, rx) = mpsc::channel(capacity);
        let ledger_can_reach_origin = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let runner = add_block_runner(
            rx,
            chain_db,
            Arc::clone(&invalid_cache),
            Arc::clone(&ledger_can_reach_origin),
        );

        let handle = ChainSelHandle {
            tx,
            invalid_cache,
            ledger_can_reach_origin,
        };

        (handle, runner)
    }

    /// The shared `ledger_can_reach_origin` flag (#1057).
    ///
    /// Handed to BlockFetch's gross-request invariant so BOTH layers read the SAME
    /// predicate from the SAME cell. They disagreed once — storage on
    /// `ledger_can_reach_origin` while BlockFetch still tested `ledger tip ==
    /// Origin` — and the result was a node that would have accepted the fork switch
    /// but never received the blocks to switch to. Two layers gating one decision on
    /// two different predicates is a bug waiting to happen; sharing the cell makes
    /// it inexpressible.
    pub fn ledger_can_reach_origin_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.ledger_can_reach_origin)
    }

    /// Publish whether the ledger can be rolled back to Origin (#1057).
    ///
    /// The node calls this whenever the ledger tip changes. It gates
    /// `VolatileDB::switch_chain`'s genesis-anchor arm, which must not emit a
    /// genesis-rooted `SwitchPlan` the ledger cannot execute — doing so relocates
    /// the #1057 wedge from BlockFetch to the ledger rollback, which was measured
    /// live and reverted.
    ///
    /// Returns what was published before.
    pub fn set_ledger_can_reach_origin(&self, at_origin: bool) -> bool {
        self.ledger_can_reach_origin
            .swap(at_origin, std::sync::atomic::Ordering::Relaxed)
    }

    /// Re-run chain selection after the Limit on Eagerness advanced
    /// (Haskell `ChainSelReprocessLoEBlocks` / `triggerChainSelectionAsync`).
    ///
    /// Returns the selection outcome — `Some(TriggeredFork{..})` when a
    /// previously-deferred candidate is now adoptable (the caller must run
    /// the fork-switch plan), `Some(StoredAsFork)` when nothing changed,
    /// `None` when the runner has exited.
    pub async fn reprocess_loe(&self) -> Option<AddBlockResult> {
        self.reprocess(None).await
    }

    /// Go on with a selection whose chosen candidate was refused, after the
    /// selected chain was rolled back to the intersection. See [`FailedSwitch`].
    pub async fn reselect_after_failed_fork(&self, failed: FailedSwitch) -> Option<AddBlockResult> {
        self.reprocess(Some(failed)).await
    }

    async fn reprocess(&self, failed: Option<FailedSwitch>) -> Option<AddBlockResult> {
        let (result_tx, result_rx) = oneshot::channel();
        self.tx
            .send(ChainSelMessage::ReprocessLoE { failed, result_tx })
            .await
            .ok()?;
        result_rx.await.ok()
    }

    /// Submit a block for chain-selection processing.
    ///
    /// Awaits backpressure if the queue is full.  Returns `None` if the
    /// background runner has exited (i.e. the channel is closed).
    ///
    /// # Arguments
    ///
    /// * `hash` — Blake2b-256 block header hash.
    /// * `slot` — Absolute slot number.
    /// * `block_no` — Block height.
    /// * `prev_hash` — Hash of the parent block.
    /// * `cbor` — Raw CBOR bytes of the complete block.
    pub async fn submit_block(
        &self,
        hash: BlockHeaderHash,
        slot: SlotNo,
        block_no: BlockNo,
        prev_hash: BlockHeaderHash,
        cbor: Vec<u8>,
    ) -> Option<AddBlockResult> {
        let (result_tx, result_rx) = oneshot::channel();

        self.tx
            .send(ChainSelMessage::AddBlock {
                hash,
                slot,
                block_no,
                prev_hash,
                cbor,
                view: None, // length only
                result_tx,
            })
            .await
            .ok()?;

        result_rx.await.ok()
    }

    /// Variant of [`submit_block`] that also forwards the block's
    /// [`SelectView`], so that chain selection can choose between chains of equal
    /// length (issue #497). Build it with [`SelectView::of_block`].
    ///
    /// Production callers (live BlockFetch path, forge path) should call this
    /// method.  The legacy [`submit_block`] is retained as a thin wrapper for
    /// tests.
    pub async fn submit_block_with_view(
        &self,
        hash: BlockHeaderHash,
        slot: SlotNo,
        block_no: BlockNo,
        prev_hash: BlockHeaderHash,
        cbor: Vec<u8>,
        view: SelectView,
    ) -> Option<AddBlockResult> {
        let (result_tx, result_rx) = oneshot::channel();

        self.tx
            .send(ChainSelMessage::AddBlock {
                hash,
                slot,
                block_no,
                prev_hash,
                cbor,
                view: Some(view),
                result_tx,
            })
            .await
            .ok()?;

        result_rx.await.ok()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::block::Point;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, SlotNo};
    use std::path::Path;

    // -----------------------------------------------------------------------
    // Helper: open a ChainDB in a temp dir
    // -----------------------------------------------------------------------

    fn make_chain_db(dir: &Path) -> Arc<SharedChainDb> {
        let db = ChainDB::open(dir).expect("failed to open test ChainDB");
        Arc::new(SharedChainDb::new(db))
    }

    /// Minimal synthetic CBOR for tests: just the hash bytes, enough to be
    /// non-empty and distinguishable per block.
    fn fake_cbor(hash: &Hash32) -> Vec<u8> {
        hash.as_bytes().to_vec()
    }

    /// Blocks are submitted by number `n`; the parent is given.
    async fn submit(handle: &ChainSelHandle, n: u8, parent: Hash32) -> AddBlockResult {
        let (hash, number) = (Hash32::from_bytes([n; 32]), u64::from(n));
        handle
            .submit_block(
                hash,
                SlotNo(10 * number),
                BlockNo(number),
                parent,
                fake_cbor(&hash),
            )
            .await
            .unwrap()
    }

    /// The state after every import: an ImmutableDB, here with blocks 1 to 3,
    /// and no volatile block. Or, `imported` off, a new database whose genesis
    /// parent is `[0xBB; 32]`. `k` is 2.
    fn without_volatile_blocks(dir: &Path, imported: bool) -> Arc<SharedChainDb> {
        let mut db = ChainDB::open_with_genesis_parents(
            dir,
            &crate::config::ImmutableConfig::default(),
            2,
            crate::chain_db::immutable_chunk_size(2),
            &[Hash32::from_bytes([0xBB; 32])],
            crate::immutable_validation::shelley_body_check,
        )
        .unwrap();
        for n in 1..=if imported { 3u8 } else { 0 } {
            let (hash, number) = (Hash32::from_bytes([n; 32]), u64::from(n));
            let cbor = fake_cbor(&hash);
            db.put_blocks_batch(&[(SlotNo(10 * number), &hash, BlockNo(number), &cbor, false)])
                .unwrap();
        }
        Arc::new(SharedChainDb::new(db))
    }

    /// With no volatile block, a chain that does not follow the ImmutableDB's tip
    /// (or genesis) is stored and never selected, however long it is, and the
    /// honest chain is selected whether it arrives before or after it. A ledger
    /// that could be rolled back to Origin changes nothing.
    #[tokio::test]
    async fn with_no_volatile_block_only_the_successor_of_the_immutable_tip_is_selected() {
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        for (imported, parent, stranger, ledger_can_reach_origin) in [
            (true, h(3), h(2), false),  // forks off below the immutable tip
            (true, h(3), h(99), false), // an unknown parent
            // Genesis, but the ImmutableDB is not empty.
            (true, h(3), Hash32::ZERO, false),
            (true, h(3), Hash32::ZERO, true),
            (true, h(3), h(0xBB), true),
            (false, h(0xBB), h(99), true),
            (false, Hash32::ZERO, h(99), true),
        ] {
            for stranger_first in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let chain_db = without_volatile_blocks(dir.path(), imported);
                let before = chain_db.read().await.get_tip_info();
                let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
                tokio::spawn(runner);
                handle.set_ledger_can_reach_origin(ledger_can_reach_origin);
                if !stranger_first {
                    let r = submit(&handle, 4, parent).await;
                    assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{r:?}");
                }
                let mut prev = stranger;
                for n in 20..=30u8 {
                    let r = submit(&handle, n, prev).await;
                    assert_eq!(r, AddBlockResult::StoredAsFork, "stranger {n}");
                    prev = h(n);
                }
                if stranger_first {
                    let mut db = chain_db.write().await;
                    assert_eq!(db.get_tip_info(), before);
                    assert_eq!(db.volatile_selected_chain_count(), 0);
                    // Nothing to copy is not an error that halts the node.
                    assert_eq!(db.flush_to_immutable().unwrap(), 0);
                    drop(db);
                    let r = submit(&handle, 4, parent).await;
                    assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{r:?}");
                }
                let r = submit(&handle, 5, h(4)).await;
                assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{r:?}");
                let db = chain_db.read().await;
                assert_eq!(db.get_tip_info(), Some((SlotNo(50), h(5), BlockNo(5))));
                assert!(db.has_block(&h(30)), "stored all the same");
            }
        }
    }

    /// The first block after the tip was refused and its children were not (one
    /// range of a peer that altered one body). Once the first block arrives, the
    /// whole chain is selected in one step, from the immutable tip or genesis, and
    /// it can be copied.
    #[tokio::test]
    async fn the_children_of_a_refused_first_block_are_selected_once_it_arrives() {
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        for (imported, parent, intersection, slot) in
            [(true, h(3), h(3), 30), (false, h(0xBB), Hash32::ZERO, 0)]
        {
            let dir = tempfile::tempdir().unwrap();
            let chain_db = without_volatile_blocks(dir.path(), imported);
            let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
            // As the node publishes it: a ledger at genesis, or an imported one.
            handle.set_ledger_can_reach_origin(!imported);
            tokio::spawn(runner);
            for n in 5..=9u8 {
                let r = submit(&handle, n, h(n - 1)).await;
                assert_eq!(r, AddBlockResult::StoredAsFork, "child {n}");
            }
            let r = submit(&handle, 4, parent).await;
            let expected = AddBlockResult::TriggeredFork {
                intersection_hash: intersection,
                intersection_slot: SlotNo(slot),
                rollback: vec![],
                apply: (4..=9).map(h).collect(),
            };
            assert_eq!(r, expected);
            let mut db = chain_db.write().await;
            assert_eq!(db.volatile_selected_chain_count(), 6);
            assert_eq!(db.flush_to_immutable().unwrap(), 4);
            assert_eq!(db.get_immutable_tip().block_number, BlockNo(7));
        }
    }

    /// A crash lost a block in the middle of the volatile chain, or the first one
    /// after the ImmutableDB's tip. The blocks after it are still stored after the
    /// start and not selected. When the lost block arrives they are selected with
    /// it: none of them has to be fetched again.
    #[tokio::test]
    async fn the_blocks_after_a_gap_are_selected_when_the_lost_block_arrives() {
        for lost in [11, 8] {
            let dir = tempfile::tempdir().unwrap();
            let mut chain = vec![Hash32::from_bytes([90; 32])];
            let genesis = [chain[0]];
            let open = || {
                ChainDB::open_with_genesis_parents(
                    dir.path(),
                    &crate::config::ImmutableConfig::default(),
                    6,
                    crate::chain_db::immutable_chunk_size(6),
                    &genesis,
                    crate::immutable_validation::shelley_body_check,
                )
                .unwrap()
            };
            let mut blocks = Vec::new();
            for n in 1..=13u32 {
                let b = crate::praos_fixtures::numbered_at(n, n, chain[n as usize - 1]);
                chain.push(b.hash);
                blocks.push(b);
            }
            let mut db = open();
            // Blocks 1 to 7 are copied to the ImmutableDB, and then `lost` is missing.
            for b in &blocks {
                let (slot, number) = (SlotNo(b.slot), BlockNo(b.block_no));
                let parent = chain[b.block_no as usize - 1];
                db.add_block(b.hash, slot, number, parent, b.cbor.clone())
                    .unwrap();
            }
            assert_eq!(db.flush_to_immutable_batch(50).unwrap(), 7);
            db.persist().unwrap();
            db.remove_volatile_blocks_durable(&[chain[lost]]).unwrap();
            drop(db);

            let db = open();
            assert_eq!(db.get_immutable_tip().block_number, BlockNo(7), "control");
            assert_eq!(db.get_tip_info().unwrap().1, chain[lost - 1], "lost {lost}");
            assert!(!db.has_block(&chain[lost]));
            let kept = &chain[lost + 1..];
            assert!(kept.iter().all(|h| db.has_block(h)), "lost {lost}: kept");

            let chain_db = Arc::new(SharedChainDb::new(db));
            let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
            tokio::spawn(runner);
            let b = &blocks[lost - 1];
            let (slot, number) = (SlotNo(b.slot), BlockNo(b.block_no));
            let result = handle
                .submit_block(b.hash, slot, number, chain[lost - 1], b.cbor.clone())
                .await
                .unwrap();
            let expected = AddBlockResult::TriggeredFork {
                intersection_hash: chain[lost - 1],
                intersection_slot: SlotNo(lost as u64 - 1),
                rollback: vec![],
                apply: chain[lost..].to_vec(),
            };
            assert_eq!(result, expected, "lost {lost}");
            let tip = chain_db.read().await.get_tip_info().unwrap();
            assert_eq!(tip, (SlotNo(13), chain[13], BlockNo(13)));
        }
    }

    /// After a refused chain the selection goes on with the candidates of the block that
    /// started it: they contain that block, and a stored chain without it is not looked
    /// at (`chainSelectionForBlock` builds its candidates once, `Impl/ChainSel.hs`
    /// L739-771, and `go` takes the next of them). Only a reprocess looks at all forks.
    #[test]
    fn after_a_refused_chain_only_those_with_the_added_block_are_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        // 1, then one fork of 2 and 3 and another of 12 and 13.
        for (n, block_no, prev) in [
            (1, 1, Hash32::ZERO),
            (2, 2, h(1)),
            (3, 3, h(2)),
            (12, 2, h(1)),
            (13, 3, h(12)),
        ] {
            let slot = SlotNo(u64::from(n) * 10);
            db.add_block(h(n), slot, BlockNo(block_no), prev, fake_cbor(&h(n)))
                .unwrap();
        }
        let tips = |trigger, invalid: Option<&HashSet<Hash32>>| {
            let failed = FailedSwitch {
                trigger,
                ..Default::default()
            };
            let mut tips = candidate_tips(&db, &Candidates::After(failed), invalid);
            tips.sort();
            tips
        };
        // 1, 2, 3 came first and is the current chain, which a reprocess leaves out
        // (`loePoints`, L388-399).
        assert_eq!(db.get_tip_info().unwrap().1, h(3), "control");
        assert_eq!(tips(None, None), [h(13)], "a reprocess");
        assert_eq!(tips(Some(h(2)), None), [h(3)]);
        assert_eq!(tips(Some(h(12)), None), [h(13)]);
        let refused = HashSet::from([h(3)]);
        assert_eq!(tips(Some(h(2)), Some(&refused)), [h(2)], "cut before it");
    }

    // -----------------------------------------------------------------------
    // 1. AlreadyKnown: duplicate block
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_add_block_already_known() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        let hash = Hash32::from_bytes([0x01; 32]);
        let slot = SlotNo(1000);
        let block_no = BlockNo(1);
        let prev = Hash32::ZERO;
        let cbor = fake_cbor(&hash);

        // First submission: new block extends chain → AddedAsTip
        let r1 = handle
            .submit_block(hash, slot, block_no, prev, cbor.clone())
            .await
            .expect("runner exited unexpectedly");
        assert!(
            matches!(r1, AddBlockResult::AddedAsTip { .. }),
            "first submission of a chain-extending block must return AddedAsTip, got {r1:?}"
        );

        // Second submission with the same hash → AlreadyKnown
        let r2 = handle
            .submit_block(hash, slot, block_no, prev, cbor.clone())
            .await
            .expect("runner exited unexpectedly");
        assert_eq!(r2, AddBlockResult::AlreadyKnown);
    }

    // -----------------------------------------------------------------------
    // 2. AddedAsTip: new block extends selected chain
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_add_block_added_as_tip() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        let hash = Hash32::from_bytes([0xAB; 32]);
        let slot = SlotNo(42);
        let block_no = BlockNo(1);
        let prev = Hash32::ZERO;
        let cbor = fake_cbor(&hash);

        let result = handle
            .submit_block(hash, slot, block_no, prev, cbor)
            .await
            .expect("runner exited unexpectedly");

        match result {
            AddBlockResult::AddedAsTip {
                tip_hash,
                tip_slot,
                tip_block_no,
            } => {
                assert_eq!(
                    tip_hash, hash,
                    "tip_hash must equal the submitted block hash"
                );
                assert_eq!(tip_slot, slot);
                assert_eq!(tip_block_no, block_no);
            }
            other => panic!("expected AddedAsTip, got {other:?}"),
        }

        // Verify the block actually landed in the VolatileDB.
        let db = chain_db.read().await;
        assert!(db.has_block(&hash), "block should be present in VolatileDB");
    }

    // -----------------------------------------------------------------------
    // 2b. Forge-path invariant: extending block becomes selected_chain tip
    // -----------------------------------------------------------------------
    //
    // Positive case for #439 follow-up: when the submitted block's `prev_hash`
    // matches the current selected_chain tip, the block MUST become the new tip
    // and `AddedAsTip` must be returned (no separate re-lookup needed).

    #[tokio::test]
    async fn test_forge_path_extending_block_becomes_tip() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        // Genesis block.
        let genesis = Hash32::from_bytes([0x01; 32]);
        handle
            .submit_block(
                genesis,
                SlotNo(1),
                BlockNo(0),
                Hash32::ZERO,
                fake_cbor(&genesis),
            )
            .await
            .unwrap();

        // Forged block extending genesis.
        let forged = Hash32::from_bytes([0x02; 32]);
        let result = handle
            .submit_block(forged, SlotNo(10), BlockNo(1), genesis, fake_cbor(&forged))
            .await
            .unwrap();

        match result {
            AddBlockResult::AddedAsTip {
                tip_hash,
                tip_slot,
                tip_block_no,
            } => {
                assert_eq!(
                    tip_hash, forged,
                    "AddedAsTip.tip_hash must equal the forged block hash"
                );
                assert_eq!(tip_slot, SlotNo(10));
                assert_eq!(tip_block_no, BlockNo(1));
            }
            other => panic!(
                "extending block on an unopposed chain should return AddedAsTip, got {other:?}"
            ),
        }

        // Critical invariant: VolatileDB's selected-chain tip MUST be the
        // forged block, because `insert_block_internal` advances the tip
        // whenever `prev_hash == selected_chain.last()`.
        let db = chain_db.read().await;
        let (_slot, tip_hash, tip_bn) = db
            .get_tip_info()
            .expect("tip info should exist after forge");
        assert_eq!(
            tip_hash, forged,
            "forge-path invariant: forged block MUST be selected-chain tip"
        );
        assert_eq!(tip_bn, BlockNo(1));
    }

    // -----------------------------------------------------------------------
    // 2c. Forge-path invariant: race-lost block is NOT selected_chain tip
    // -----------------------------------------------------------------------
    //
    // Models the sequence behind issue #439:
    //   1. BP starts forging against tip X at height H.
    //   2. Upstream delivers Y at H (also extending X), becoming tip.
    //   3. BP's forged block Z at height H+1 WITH prev_hash=X arrives at the
    //      queue AFTER Y — so Z's prev_hash no longer matches the
    //      selected_chain tip (which is now Y).
    //   4. `insert_block_internal` stores Z as a FORK block (not on
    //      selected_chain).  `forged_is_tip` must be false and the forge
    //      path must abort without ledger-applying or announcing Z.

    #[tokio::test]
    async fn test_forge_path_race_lost_block_is_not_tip() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        let x = Hash32::from_bytes([0xA0; 32]);
        handle
            .submit_block(x, SlotNo(1), BlockNo(0), Hash32::ZERO, fake_cbor(&x))
            .await
            .unwrap();

        // Upstream block Y lands first — Y extends X and becomes tip.
        let y = Hash32::from_bytes([0xB0; 32]);
        handle
            .submit_block(y, SlotNo(2), BlockNo(1), x, fake_cbor(&y))
            .await
            .unwrap();

        // BP's forged block Z arrives LATE — still claims prev_hash=X but
        // selected_chain tip is now Y. Z is stored as a fork block.
        let z = Hash32::from_bytes([0xC0; 32]);
        let result = handle
            .submit_block(z, SlotNo(3), BlockNo(1), x, fake_cbor(&z))
            .await
            .unwrap();

        assert_eq!(
            result,
            AddBlockResult::StoredAsFork,
            "race-lost block must return StoredAsFork (not AddedAsTip)"
        );

        // Forge-path invariant: the forged block must NOT be selected-chain tip.
        let db = chain_db.read().await;
        let (_slot, tip_hash, _tip_bn) = db.get_tip_info().expect("tip exists");
        assert_eq!(
            tip_hash, y,
            "selected-chain tip must remain at Y (the race winner) — Z lost"
        );
        assert_ne!(
            tip_hash, z,
            "forge-path invariant: race-lost Z MUST NOT be the tip; \
             forge-path `forged_is_tip` check must detect this and abort"
        );
        assert!(db.has_block(&z), "Z must still be stored as a fork block");
    }

    // -----------------------------------------------------------------------
    // 3. Chain selection: TriggeredFork returned for longer competing fork
    // -----------------------------------------------------------------------

    /// Verify that submitting two competing forks causes chain selection to
    /// return `TriggeredFork` for the block that makes the fork strictly longer.
    ///
    /// Chain layout:
    ///
    ///   common → a2 → a3          (selected chain, block_nos 2, 3)
    ///          ↘ b2 → b3 → b4    (fork, block_nos 2, 3, 4 — strictly longer)
    ///
    /// When b4 arrives, chain selection should switch to the b-fork and return
    /// `TriggeredFork { rollback: [a3, a2], apply: [b2, b3, b4] }`.
    #[tokio::test]
    async fn test_chain_selection_switches_to_longer_fork() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        // All hashes use a fixed high byte to stay far from ZERO.
        let common = Hash32::from_bytes([0xC0; 32]);
        let a2 = Hash32::from_bytes([0xA2; 32]);
        let a3 = Hash32::from_bytes([0xA3; 32]);
        let b2 = Hash32::from_bytes([0xB2; 32]);
        let b3 = Hash32::from_bytes([0xB3; 32]);
        let b4 = Hash32::from_bytes([0xB4; 32]);

        // Build main (a) chain.
        let r = handle
            .submit_block(
                common,
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&common),
            )
            .await
            .unwrap();
        assert!(
            matches!(r, AddBlockResult::AddedAsTip { .. }),
            "common: {r:?}"
        );

        let r = handle
            .submit_block(a2, SlotNo(200), BlockNo(2), common, fake_cbor(&a2))
            .await
            .unwrap();
        assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "a2: {r:?}");

        let r = handle
            .submit_block(a3, SlotNo(300), BlockNo(3), a2, fake_cbor(&a3))
            .await
            .unwrap();
        assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "a3: {r:?}");

        // Build competing (b) fork starting from common.
        // b2 and b3 have the same block_nos as a2/a3 — no switch yet.
        let r = handle
            .submit_block(b2, SlotNo(200), BlockNo(2), common, fake_cbor(&b2))
            .await
            .unwrap();
        // b2 is a fork tip with block_no=2, but selected chain tip is a3 at
        // block_no=3, so b2 does NOT trigger a switch.
        assert_eq!(r, AddBlockResult::StoredAsFork, "b2: {r:?}");

        let r = handle
            .submit_block(b3, SlotNo(300), BlockNo(3), b2, fake_cbor(&b3))
            .await
            .unwrap();
        // b3 block_no=3 == current tip a3 block_no=3.
        // Strictly-greater check: 3 > 3 is false → no switch.
        assert_eq!(r, AddBlockResult::StoredAsFork, "b3: {r:?}");

        // b4 extends the fork to block_no=4, strictly longer than a3 (3).
        let r = handle
            .submit_block(b4, SlotNo(400), BlockNo(4), b3, fake_cbor(&b4))
            .await
            .unwrap();

        match r {
            AddBlockResult::TriggeredFork {
                intersection_hash: _,
                intersection_slot: _,
                rollback,
                apply,
            } => {
                // Rollback should un-apply the a-chain blocks above common.
                assert!(
                    rollback.contains(&a3) && rollback.contains(&a2),
                    "rollback should include a3 and a2, got: {rollback:?}"
                );
                // Apply should bring in the b-chain blocks.
                assert!(
                    apply.contains(&b2) && apply.contains(&b3) && apply.contains(&b4),
                    "apply should include b2, b3, b4, got: {apply:?}"
                );
                // common should NOT appear in either list.
                assert!(
                    !rollback.contains(&common) && !apply.contains(&common),
                    "intersection block should not appear in rollback/apply"
                );
            }
            other => panic!("expected TriggeredFork but got: {other:?}"),
        }

        // After the switch, the VolatileDB tip should be b4.
        let db = chain_db.read().await;
        let tip = db.get_tip_info().expect("should have a tip");
        assert_eq!(tip.2 .0, 4, "tip block_no should be 4 (b4)");
    }

    /// A longer fork whose chain contains a KNOWN-INVALID block must NOT be
    /// adopted (Haskell `truncateRejectedBlocks`). Regression for the
    /// fork-replay-failure loop: after a bad fork block is marked invalid, a
    /// peer extending that fork must not make us re-adopt (and re-fail) it.
    #[tokio::test]
    async fn test_chain_selection_refuses_fork_with_invalid_block() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let common = Hash32::from_bytes([0xC0; 32]);
        let a2 = Hash32::from_bytes([0xA2; 32]);
        let a3 = Hash32::from_bytes([0xA3; 32]);
        let b2 = Hash32::from_bytes([0xB2; 32]);
        let b3 = Hash32::from_bytes([0xB3; 32]);
        let b4 = Hash32::from_bytes([0xB4; 32]);

        // Main chain common → a2 → a3 (tip block_no 3).
        for (h, slot, bn, prev) in [
            (common, 100u64, 1u64, Hash32::ZERO),
            (a2, 200, 2, common),
            (a3, 300, 3, a2),
        ] {
            handle
                .submit_block(h, SlotNo(slot), BlockNo(bn), prev, fake_cbor(&h))
                .await
                .unwrap();
        }
        // Competing fork common → b2 → b3 (stored, not yet longer).
        for (h, slot, bn, prev) in [(b2, 200u64, 2u64, common), (b3, 300, 3, b2)] {
            let r = handle
                .submit_block(h, SlotNo(slot), BlockNo(bn), prev, fake_cbor(&h))
                .await
                .unwrap();
            assert_eq!(r, AddBlockResult::StoredAsFork, "{h:?}");
        }

        // Mark b3 invalid (as if its replay had failed).
        handle.invalid_cache.write().await.insert(
            b3,
            SlotNo(70),
            "test: forced invalid".to_string(),
        );

        // b4 extends the fork to block_no 4 — strictly longer than a3 — so it
        // WOULD normally trigger a switch. But the fork's chain contains the
        // invalid b3, so chain selection must refuse it.
        let r = handle
            .submit_block(b4, SlotNo(400), BlockNo(4), b3, fake_cbor(&b4))
            .await
            .unwrap();
        assert_eq!(
            r,
            AddBlockResult::StoredAsFork,
            "fork containing invalid b3 must not be adopted, got: {r:?}"
        );

        // The selected tip must remain a3 (block_no 3) — no switch occurred.
        let db = chain_db.read().await;
        let tip = db.get_tip_info().expect("should have a tip");
        assert_eq!(tip.1, a3, "tip must remain a3 (poisoned fork rejected)");
        assert_eq!(tip.2 .0, 3, "tip block_no must remain 3");
    }

    /// A block that extends the selected chain is reported `AddedAsTip` even
    /// when a LONGER fork tip exists whose chain contains a known-invalid
    /// block. Reporting `StoredAsFork` made the node skip the ledger apply of
    /// a block that was already the ChainDB tip.
    #[tokio::test]
    async fn test_extension_is_added_as_tip_beside_a_poisoned_longer_fork() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let common = Hash32::from_bytes([0xC0; 32]);
        let a2 = Hash32::from_bytes([0xA2; 32]);
        let a3 = Hash32::from_bytes([0xA3; 32]);
        let b2 = Hash32::from_bytes([0xB2; 32]);
        let b3 = Hash32::from_bytes([0xB3; 32]);
        let b4 = Hash32::from_bytes([0xB4; 32]);
        for (h, slot, bn, prev) in [(common, 100u64, 1u64, Hash32::ZERO), (a2, 200, 2, common)] {
            handle
                .submit_block(h, SlotNo(slot), BlockNo(bn), prev, fake_cbor(&h))
                .await
                .unwrap();
        }
        // b2 is rejected; its descendants are stored on top of it.
        handle.invalid_cache.write().await.insert(
            b2,
            SlotNo(70),
            "test: forced invalid".to_string(),
        );
        {
            let mut db = chain_db.write().await;
            for (h, slot, bn, prev) in [
                (b2, 210u64, 2u64, common),
                (b3, 310, 3, b2),
                (b4, 410, 4, b3),
            ] {
                db.add_block(h, SlotNo(slot), BlockNo(bn), prev, fake_cbor(&h))
                    .unwrap();
            }
        }

        let r = handle
            .submit_block(a3, SlotNo(300), BlockNo(3), a2, fake_cbor(&a3))
            .await
            .unwrap();
        assert!(
            matches!(r, AddBlockResult::AddedAsTip { tip_hash, .. } if tip_hash == a3),
            "a3 extended the selected chain, got: {r:?}"
        );
        assert_eq!(chain_db.read().await.get_tip_info().unwrap().1, a3);
    }

    /// Scenario of the report: the selected tip is A; a rejected sibling B (same
    /// height, wins the Praos VRF tiebreak against the honest block) stays in the
    /// VolatileDB as a fork tip. An honest block C then extends A, and its child D
    /// extends C. Chain selection must report each as `AddedAsTip`, so the caller
    /// applies it to the ledger. Reporting `StoredAsFork` for C left the ChainDB
    /// tip ahead of the ledger, and every later block was skipped as out of order.
    ///
    /// Haskell `chainSelectionForBlock` / `truncateRejectedBlocks`: a candidate
    /// is cut back to the prefix before its oldest rejected block (here B is cut
    /// back to A, which is not preferred over the selected chain), so a rejected
    /// sibling cannot suppress a valid candidate.
    #[tokio::test]
    async fn test_rejected_sibling_winning_the_tiebreak_does_not_shadow_an_extension() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let (a, b, c, d) = ([0xC0u8; 32], [0xB2u8; 32], [0xC2u8; 32], [0xD3u8; 32]);
        let hh = |x: [u8; 32]| Hash32::from_bytes(x);
        let a_view = praos_view(a, [0u8; 32], 100, 1, vec![0xAA; 32], 0, vec![0xFF; 32], 9);
        handle
            .submit_block_with_view(
                hh(a),
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&hh(a)),
                a_view,
            )
            .await
            .unwrap();

        // B (lowest VRF, within the 5-slot window of C) is adopted, then rejected:
        // the selected chain rolls back to A and B stays as a fork tip.
        let b_view = praos_view(b, a, 110, 2, vec![0xBB; 32], 1, vec![0x00; 32], 9);
        let r = handle
            .submit_block_with_view(
                hh(b),
                SlotNo(110),
                BlockNo(2),
                hh(a),
                fake_cbor(&hh(b)),
                b_view,
            )
            .await
            .unwrap();
        assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "b: {r:?}");
        handle
            .invalid_cache
            .write()
            .await
            .insert(hh(b), SlotNo(70), "test: rejected".to_string());
        chain_db
            .write()
            .await
            .rollback_to_point(&Point::Specific(SlotNo(100), hh(a)))
            .unwrap();
        assert_eq!(chain_db.read().await.get_tip_info().unwrap().1, hh(a));

        // C: honest sibling of B, higher VRF, so B wins the tiebreak against it.
        let c_view = praos_view(c, a, 112, 2, vec![0xCC; 32], 1, vec![0xFF; 32], 9);
        let r = handle
            .submit_block_with_view(
                hh(c),
                SlotNo(112),
                BlockNo(2),
                hh(a),
                fake_cbor(&hh(c)),
                c_view,
            )
            .await
            .unwrap();
        assert!(
            matches!(r, AddBlockResult::AddedAsTip { tip_hash, .. } if tip_hash == hh(c)),
            "c extended the selected chain and must be reported AddedAsTip, got: {r:?}"
        );

        let d_view = praos_view(d, c, 120, 3, vec![0xCC; 32], 2, vec![0xFF; 32], 9);
        let r = handle
            .submit_block_with_view(
                hh(d),
                SlotNo(120),
                BlockNo(3),
                hh(c),
                fake_cbor(&hh(d)),
                d_view,
            )
            .await
            .unwrap();
        assert!(
            matches!(r, AddBlockResult::AddedAsTip { tip_hash, .. } if tip_hash == hh(d)),
            "d extended the selected chain and must be reported AddedAsTip, got: {r:?}"
        );
        assert_eq!(chain_db.read().await.get_tip_info().unwrap().1, hh(d));
    }

    /// Two forks of equal length off the selected chain A, both preferred over
    /// A. Haskell sorts candidates with `compareChainDiffs`, so the order
    /// between them is the Praos chain order (`comparePraos`: within the
    /// 5-slot window the lower VRF wins), never a property of their hashes.
    /// Run with the hashes both ways round, so a hash-order pick cannot pass.
    ///
    /// Returns the tip the selection pass chose, with `incumbent` named as the
    /// chain selected before a failed switch (`None` for a plain reprocess).
    async fn select_between_two_forks(
        slot_gap: u64,
        low_vrf_hash: u8,
        high_vrf_hash: u8,
        incumbent: Option<u8>,
    ) -> Hash32 {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let a = [0xC0u8; 32];
        handle
            .submit_block_with_view(
                Hash32::from_bytes(a),
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&Hash32::from_bytes(a)),
                praos_view(a, [0u8; 32], 100, 1, vec![0xAA; 32], 0, vec![0xFF; 32], 9),
            )
            .await
            .unwrap();
        let (lo, hi) = ([low_vrf_hash; 32], [high_vrf_hash; 32]);
        {
            let mut db = chain_db.write().await;
            // `hi` first, at the earlier slot; `lo` (lower VRF) a few slots later.
            for (h, slot, vrf, vkey) in [
                (hi, 110u64, 0xFFu8, 0xBBu8),
                (lo, 110 + slot_gap, 0x00, 0xCC),
            ] {
                db.add_block_with_view(
                    Hash32::from_bytes(h),
                    SlotNo(slot),
                    BlockNo(2),
                    Hash32::from_bytes(a),
                    fake_cbor(&Hash32::from_bytes(h)),
                    praos_view(h, a, slot, 2, vec![vkey; 32], 1, vec![vrf; 32], 9),
                )
                .unwrap();
            }
            // Both are fork tips off A, as after a failed switch.
            db.rollback_to_point(&Point::Specific(SlotNo(100), Hash32::from_bytes(a)))
                .unwrap();
        }
        let r = handle
            .reselect_after_failed_fork(FailedSwitch {
                incumbent: incumbent.map(|b| Hash32::from_bytes([b; 32])),
                ..Default::default()
            })
            .await
            .unwrap();
        match r {
            AddBlockResult::TriggeredFork { apply, .. } => {
                assert_eq!(apply.len(), 1);
                apply[0]
            }
            other => panic!("expected a switch, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_equal_length_candidates_are_ordered_by_the_praos_tiebreak_not_by_hash() {
        for (low_vrf_hash, high_vrf_hash) in [(0x11u8, 0x22u8), (0x22, 0x11)] {
            let chosen = select_between_two_forks(2, low_vrf_hash, high_vrf_hash, None).await;
            assert_eq!(
                chosen,
                Hash32::from_bytes([low_vrf_hash; 32]),
                "within the window the lower VRF is preferred (low-vrf hash {low_vrf_hash:#x})"
            );
        }
    }

    /// Outside the 5-slot window `RestrictedVRFTiebreaker` does not compare
    /// the VRFs, so the two forks are equal and the chain that was selected
    /// before the failed switch stays. Both hash orders, so neither a hash
    /// order nor an iteration order can pass.
    #[tokio::test]
    async fn test_incumbent_stays_over_an_equal_candidate() {
        for (a_hash, b_hash) in [(0x11u8, 0x22u8), (0x22, 0x11)] {
            // `hi` is the earlier fork; name each in turn as the incumbent.
            for incumbent in [a_hash, b_hash] {
                let chosen = select_between_two_forks(20, a_hash, b_hash, Some(incumbent)).await;
                assert_eq!(
                    chosen,
                    Hash32::from_bytes([incumbent; 32]),
                    "an equal candidate does not displace the incumbent"
                );
            }
        }
    }

    /// Equal-length forks off A, each `(hash byte, slot, vrf byte)`, all fork
    /// tips as after a failed switch. Returns the tip the selection pass chose
    /// with `incumbent` (a hash byte) naming the chain selected before.
    async fn select_among_forks(forks: &[(u8, u64, u8)], incumbent: Option<u8>) -> Hash32 {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let a = [0xC0u8; 32];
        handle
            .submit_block_with_view(
                Hash32::from_bytes(a),
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&Hash32::from_bytes(a)),
                praos_view(a, [0u8; 32], 100, 1, vec![0xAA; 32], 0, vec![0xFF; 32], 9),
            )
            .await
            .unwrap();
        {
            let mut db = chain_db.write().await;
            for (i, (hb, slot, vrf)) in forks.iter().enumerate() {
                let h = [*hb; 32];
                db.add_block_with_view(
                    Hash32::from_bytes(h),
                    SlotNo(*slot),
                    BlockNo(2),
                    Hash32::from_bytes(a),
                    fake_cbor(&Hash32::from_bytes(h)),
                    praos_view(
                        h,
                        a,
                        *slot,
                        2,
                        vec![0xB0 + i as u8; 32],
                        1,
                        vec![*vrf; 32],
                        9,
                    ),
                )
                .unwrap();
            }
            db.rollback_to_point(&Point::Specific(SlotNo(100), Hash32::from_bytes(a)))
                .unwrap();
        }
        let r = handle
            .reselect_after_failed_fork(FailedSwitch {
                incumbent: incumbent.map(|b| Hash32::from_bytes([b; 32])),
                ..Default::default()
            })
            .await
            .unwrap();
        match r {
            AddBlockResult::TriggeredFork { apply, .. } => {
                assert_eq!(apply.len(), 1);
                apply[0]
            }
            other => panic!("expected a switch, got {other:?}"),
        }
    }

    /// Order among eligible candidates is the TOTAL order (Haskell
    /// `sortCandidates` -> `compareAnchoredFragments` -> `Ord`, i.e.
    /// `comparePraos UnrestrictedVRFTiebreaker`), not the 5-slot-window
    /// relation used for eligibility against the current chain. With no
    /// incumbent, two equal-length candidates 20 slots apart: the lower VRF
    /// wins, in both hash orders.
    #[tokio::test]
    async fn test_candidates_20_slots_apart_are_ordered_by_vrf_not_by_hash() {
        for (hash_early, hash_late) in [(0x11u8, 0x22u8), (0x22, 0x11)] {
            // The later fork has the lower VRF.
            let chosen =
                select_among_forks(&[(hash_early, 110, 0xFF), (hash_late, 130, 0x00)], None).await;
            assert_eq!(chosen, Hash32::from_bytes([hash_late; 32]), "late wins");
            // And the other way round: the earlier fork has the lower VRF.
            let chosen =
                select_among_forks(&[(hash_early, 110, 0x00), (hash_late, 130, 0xFF)], None).await;
            assert_eq!(chosen, Hash32::from_bytes([hash_early; 32]), "early wins");
        }
    }

    /// Slots 0/3/6 with VRFs 3/2/1: the restricted window makes the pairwise
    /// relation non-transitive (3 beats 0, 6 beats 3, 0 and 6 are equal), so a
    /// scan with it depends on the order the candidates are visited. The total
    /// order picks the lowest VRF (slot 6) whatever the hashes are, in all six
    /// hash assignments.
    #[tokio::test]
    async fn test_three_way_tie_does_not_depend_on_hash_order() {
        let perms = [
            [0x11u8, 0x22, 0x33],
            [0x11, 0x33, 0x22],
            [0x22, 0x11, 0x33],
            [0x22, 0x33, 0x11],
            [0x33, 0x11, 0x22],
            [0x33, 0x22, 0x11],
        ];
        for p in perms {
            let chosen =
                select_among_forks(&[(p[0], 110, 3), (p[1], 113, 2), (p[2], 116, 1)], None).await;
            assert_eq!(chosen, Hash32::from_bytes([p[2]; 32]), "perm {p:x?}");
        }
    }

    /// With an incumbent, only candidates strictly preferred over it under the
    /// RESTRICTED window are eligible (Haskell `preferAnchoredCandidate`). The
    /// incumbent is slot 0 (VRF 3): slot 3 (VRF 2) is eligible, slot 6 (VRF 1)
    /// is 6 slots away so equal, not eligible; the answer is slot 3 although
    /// slot 6 is better in the total order.
    #[tokio::test]
    async fn test_incumbent_gates_eligibility_by_the_restricted_window() {
        for p in [[0x11u8, 0x22, 0x33], [0x33, 0x22, 0x11]] {
            let chosen = select_among_forks(
                &[(p[0], 110, 3), (p[1], 113, 2), (p[2], 116, 1)],
                Some(p[0]),
            )
            .await;
            assert_eq!(chosen, Hash32::from_bytes([p[1]; 32]), "perm {p:x?}");
        }
    }

    /// A poisoned best candidate does not hide a valid, preferred one: the
    /// poisoned candidate is dropped and selection goes on over the rest.
    #[tokio::test]
    async fn test_valid_fork_is_adopted_behind_a_poisoned_longer_fork() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let h = |b: u8| Hash32::from_bytes([b; 32]);
        let (common, a2) = (h(0xC0), h(0xA2));
        for (x, slot, bn, prev) in [(common, 100u64, 1u64, Hash32::ZERO), (a2, 200, 2, common)] {
            handle
                .submit_block(x, SlotNo(slot), BlockNo(bn), prev, fake_cbor(&x))
                .await
                .unwrap();
        }
        handle.invalid_cache.write().await.insert(
            h(0xB2),
            SlotNo(70),
            "test: forced invalid".to_string(),
        );
        {
            let mut db = chain_db.write().await;
            // Poisoned b-fork to block 5; valid c-fork to block 3.
            let mut prev = common;
            for (i, b) in [0xB2u8, 0xB3, 0xB4, 0xB5].into_iter().enumerate() {
                db.add_block(
                    h(b),
                    SlotNo(210 + 100 * i as u64),
                    BlockNo(2 + i as u64),
                    prev,
                    fake_cbor(&h(b)),
                )
                .unwrap();
                prev = h(b);
            }
            db.add_block(
                h(0xC2),
                SlotNo(220),
                BlockNo(2),
                common,
                fake_cbor(&h(0xC2)),
            )
            .unwrap();
        }
        let r = handle
            .submit_block(
                h(0xC3),
                SlotNo(320),
                BlockNo(3),
                h(0xC2),
                fake_cbor(&h(0xC3)),
            )
            .await
            .unwrap();
        assert!(
            matches!(r, AddBlockResult::TriggeredFork { .. }),
            "the valid, longer c-fork is adopted, got: {r:?}"
        );
        assert_eq!(chain_db.read().await.get_tip_info().unwrap().1, h(0xC3));
    }

    /// A stored fork with an invalid block in it is a candidate up to the parent
    /// of that block, for a pass over the stored chains
    /// (`ChainSelReprocessLoEBlocks` follows `ignoreInvalidSuc`, `ChainSel.hs`
    /// L377-418). A block ADDED above the invalid one brings nothing in: it is
    /// not reachable (`ignoreInvalid`, L728 and L771).
    #[tokio::test]
    async fn test_poisoned_fork_is_adopted_up_to_its_valid_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let h = |b: u8| Hash32::from_bytes([b; 32]);
        let (common, a2) = (h(0xC0), h(0xA2));
        for (x, slot, bn, prev) in [(common, 100u64, 1u64, Hash32::ZERO), (a2, 200, 2, common)] {
            handle
                .submit_block(x, SlotNo(slot), BlockNo(bn), prev, fake_cbor(&x))
                .await
                .unwrap();
        }
        // common -> b2 -> b3 -> b4 (invalid) -> b5
        handle.invalid_cache.write().await.insert(
            h(0xB4),
            SlotNo(70),
            "test: forced invalid".to_string(),
        );
        {
            let mut db = chain_db.write().await;
            let mut prev = common;
            for (i, b) in [0xB2u8, 0xB3, 0xB4].into_iter().enumerate() {
                db.add_block(
                    h(b),
                    SlotNo(210 + 100 * i as u64),
                    BlockNo(2 + i as u64),
                    prev,
                    fake_cbor(&h(b)),
                )
                .unwrap();
                prev = h(b);
            }
        }
        let r = handle
            .submit_block(
                h(0xB5),
                SlotNo(510),
                BlockNo(5),
                h(0xB4),
                fake_cbor(&h(0xB5)),
            )
            .await
            .unwrap();
        assert_eq!(r, AddBlockResult::StoredAsFork, "b5 is not reachable");
        assert_eq!(chain_db.read().await.get_tip_info().unwrap().1, a2);

        let r = handle.reprocess_loe().await.unwrap();
        match r {
            AddBlockResult::TriggeredFork { apply, .. } => {
                assert_eq!(
                    apply,
                    vec![h(0xB2), h(0xB3)],
                    "adopted up to b3, not through b4"
                );
            }
            other => panic!("the valid prefix b2 -> b3 is longer than a2, got: {other:?}"),
        }
        assert_eq!(chain_db.read().await.get_tip_info().unwrap().1, h(0xB3));
    }

    /// Verify that equal-length chains do NOT trigger a fork switch.
    ///
    /// Haskell invariant: chain selection only switches to a STRICTLY-preferred
    /// candidate (block_no > current tip). Equal block_no is not sufficient.
    #[tokio::test]
    async fn test_chain_selection_no_switch_equal_length() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let common = Hash32::from_bytes([0xC0; 32]);
        let a2 = Hash32::from_bytes([0xA2; 32]);
        let b2 = Hash32::from_bytes([0xB2; 32]);

        handle
            .submit_block(
                common,
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&common),
            )
            .await
            .unwrap();
        handle
            .submit_block(a2, SlotNo(200), BlockNo(2), common, fake_cbor(&a2))
            .await
            .unwrap();

        // b2 has the same block_no as a2 — no switch should occur.
        let r = handle
            .submit_block(b2, SlotNo(200), BlockNo(2), common, fake_cbor(&b2))
            .await
            .unwrap();
        assert_eq!(
            r,
            AddBlockResult::StoredAsFork,
            "equal-length fork must not trigger a switch (b2 is a fork block)"
        );

        // Selected chain tip is still a2.
        let db = chain_db.read().await;
        let tip = db.get_tip_info().expect("should have a tip");
        assert_eq!(tip.2 .0, 2, "selected-chain tip block_no should still be 2");
    }

    // -----------------------------------------------------------------------
    // 4. InvalidBlockCache: insert / lookup / forgetting
    // -----------------------------------------------------------------------

    #[test]
    fn test_invalid_block_cache_insert_and_lookup() {
        let mut cache = InvalidBlockCache::new();
        let hash = Hash32::from_bytes([0x11; 32]);

        // Initially absent.
        assert!(cache.get(&hash).is_none());

        cache.insert(hash, SlotNo(5), "bad VRF proof".to_string());

        // Now present.
        let reason = cache.get(&hash).expect("should be in cache");
        assert_eq!(reason, "bad VRF proof");
        assert_eq!(cache.len(), 1);
    }

    /// Every early block is held out of selection; only so many, and only so far
    /// ahead, are worth keeping in the store.
    #[test]
    fn early_blocks_kept_in_the_store_are_bounded() {
        let (max, far) = (
            InvalidBlockCache::MAX_KEPT_EARLY,
            InvalidBlockCache::MAX_KEPT_EARLY_SLOTS,
        );
        let hash = |n: usize| {
            let mut b = [0u8; 32];
            b[..8].copy_from_slice(&(n as u64).to_be_bytes());
            Hash32::from_bytes(b)
        };
        let mut cache = InvalidBlockCache::new();
        assert!(!cache.hold_early(hash(0), SlotNo(100 + far + 1), SlotNo(100)));
        assert!(cache.excluded().unwrap().contains(&hash(0)));
        for n in 1..max {
            assert!(cache.hold_early(hash(n), SlotNo(100 + far), SlotNo(100)));
        }
        assert!(!cache.hold_early(hash(max), SlotNo(101), SlotNo(100)));
        assert_eq!(cache.excluded().unwrap().len(), max + 1);
    }

    #[test]
    fn a_block_waits_until_its_endorser_block_is_complete() {
        // Not for a time only, as one that we could not judge.
        let mut cache = InvalidBlockCache::with_ttl(Duration::ZERO);
        let point = |slot| LeiosPoint {
            slot: SlotNo(slot),
            hash: Hash32::from_bytes([0xeb; 32]),
        };
        let mut wait = |n: u8, slot, of| {
            let cause = InvalidCause::Waits(point(of));
            cache.insert_for(h(n), SlotNo(slot), "waits".into(), cause);
        };
        wait(1, 20, 5);
        wait(2, 21, 5);
        wait(3, 30, 6);
        assert_eq!(cache.excluded().unwrap().len(), 3);
        assert_eq!(cache.get(&h(1)), None);
        assert_eq!(cache.refuted(&h(1)), None);
        assert!(!cache.release_waiting(|p| p == point(7)));
        assert!(cache.release_waiting(|p| p == point(5)));
        assert_eq!(cache.excluded().unwrap(), HashSet::from([h(3)]));
        cache.forget_before(SlotNo(30));
        assert_eq!(cache.waiting()[&h(3)], (SlotNo(30), point(6)));
        cache.forget_before(SlotNo(31));
        assert_eq!(cache.excluded(), None);
    }

    #[test]
    fn only_a_block_that_is_at_fault_itself_is_refuted() {
        let mut cache = InvalidBlockCache::new();
        let mut changes = cache.changes();
        let (bad, ours) = (Hash32::from_bytes([1; 32]), Hash32::from_bytes([2; 32]));
        cache.insert(bad, SlotNo(5), "bad".into());
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        cache.insert_for(ours, SlotNo(5), "store".into(), InvalidCause::Ours);
        assert!(changes.has_changed().unwrap());
        assert_eq!(
            (cache.refuted(&bad), cache.refuted(&ours)),
            (Some("bad"), None)
        );
        // Neither is selected.
        assert!(cache.get(&bad).is_some() && cache.get(&ours).is_some());
        // Judged again, it can turn out to be the block after all.
        cache.insert(ours, SlotNo(5), "bad too".into());
        assert_eq!(cache.refuted(&ours), Some("bad too"));
        // But not the other way round.
        changes.borrow_and_update();
        cache.insert_for(ours, SlotNo(5), "store".into(), InvalidCause::Ours);
        assert_eq!(cache.refuted(&ours), Some("bad too"));
        assert!(!changes.has_changed().unwrap());
    }

    /// Only what we could not judge ourselves is forgotten with time. An invalid
    /// block stays invalid.
    #[test]
    fn only_a_block_we_could_not_judge_is_forgotten_with_time() {
        let mut cache = InvalidBlockCache::new();
        let (bad, ours) = (Hash32::from_bytes([1; 32]), Hash32::from_bytes([2; 32]));
        cache.insert(bad, SlotNo(5), "bad".into());
        cache.insert_for(ours, SlotNo(5), "store".into(), InvalidCause::Ours);
        let end = cache.entries[&ours].inserted_at + InvalidBlockCache::DEFAULT_TTL;

        let just_before = end - Duration::from_nanos(1);
        assert_eq!(cache.get_at(&ours, just_before), Some("store"));
        assert_eq!(cache.get_at(&ours, end), None);
        assert_eq!(cache.len(), 1, "removed when it is looked up");

        let much_later = end + Duration::from_secs(86_400);
        assert_eq!(cache.get_at(&bad, much_later), Some("bad"));
        assert_eq!(cache.refuted(&bad), Some("bad"));
    }

    /// An entry stays until the immutable tip is past its slot, and nobody is woken
    /// when it goes. The room is free again.
    #[test]
    fn a_block_from_before_the_immutable_tip_is_forgotten() {
        let mut cache = InvalidBlockCache::new();
        let hash = |n: u8| Hash32::from_bytes([n; 32]);
        for n in 1..=3 {
            cache.insert(hash(n), SlotNo(u64::from(n) * 10), format!("{n}"));
        }
        let mut changes = cache.changes();
        changes.borrow_and_update();
        cache.forget_before(SlotNo(20));
        assert_eq!(
            [1, 2, 3].map(|n| cache.refuted(&hash(n)).is_some()),
            [false, true, true]
        );
        assert_eq!(cache.order, [hash(2), hash(3)]);
        assert!(!changes.has_changed().unwrap());
    }

    #[test]
    fn test_invalid_block_cache_refresh_existing() {
        let mut cache = InvalidBlockCache::new();
        let hash = Hash32::from_bytes([0x33; 32]);

        cache.insert(hash, SlotNo(5), "reason A".to_string());
        assert_eq!(cache.len(), 1);

        // Re-inserting the same hash updates reason, does not grow the cache.
        cache.insert(hash, SlotNo(5), "reason B".to_string());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&hash).unwrap(), "reason B");
    }

    #[test]
    fn test_invalid_block_cache_eviction_at_capacity() {
        let mut cache = InvalidBlockCache::new();

        // Fill to exactly MAX_ENTRIES.
        for i in 0..InvalidBlockCache::MAX_ENTRIES {
            let mut bytes = [0u8; 32];
            let idx_bytes = (i as u64).to_be_bytes();
            bytes[..8].copy_from_slice(&idx_bytes);
            cache.insert(Hash32::from_bytes(bytes), SlotNo(5), format!("reason {i}"));
        }
        assert_eq!(cache.len(), InvalidBlockCache::MAX_ENTRIES);

        // The first entry inserted (i=0).
        let mut first_bytes = [0u8; 32];
        first_bytes[..8].copy_from_slice(&0u64.to_be_bytes());
        let first_hash = Hash32::from_bytes(first_bytes);

        // Inserting one more entry should evict the oldest (i=0).
        let mut new_bytes = [0xFF; 32];
        new_bytes[0] = 0xFE; // make it unique
        cache.insert(
            Hash32::from_bytes(new_bytes),
            SlotNo(5),
            "new entry".to_string(),
        );

        // Cache size must stay bounded.
        assert_eq!(cache.len(), InvalidBlockCache::MAX_ENTRIES);

        // The oldest entry should be gone.
        assert!(
            cache.get(&first_hash).is_none(),
            "oldest entry should have been evicted"
        );
    }

    // -----------------------------------------------------------------------
    // 4. Invalid block cache wired into the runner
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_add_block_invalid_from_cache() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        let hash = Hash32::from_bytes([0x99; 32]);

        // Pre-seed the invalid cache.
        {
            let mut cache = handle.invalid_cache.write().await;
            cache.insert(hash, SlotNo(5), "pre-seeded invalid".to_string());
        }

        let result = handle
            .submit_block(hash, SlotNo(5), BlockNo(1), Hash32::ZERO, fake_cbor(&hash))
            .await
            .expect("runner exited unexpectedly");

        assert_eq!(
            result,
            AddBlockResult::Invalid("pre-seeded invalid".to_string())
        );

        // Verify the block was NOT written to storage.
        let db = chain_db.read().await;
        assert!(
            !db.has_block(&hash),
            "invalid block must not reach VolatileDB"
        );
    }

    // -----------------------------------------------------------------------
    // 5. Concurrent block submission
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_concurrent_block_submission() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        // Use a generous channel capacity for this burst test.
        let (handle, runner) = ChainSelHandle::with_capacity(Arc::clone(&chain_db), 256);
        let _runner_task = tokio::spawn(runner);

        const N: usize = 64;
        let mut tasks = Vec::with_capacity(N);

        for i in 0..N {
            let h = handle.clone();
            // Use i+1 so that no block hash collides with Hash32::ZERO
            // (which is used as prev_hash for all blocks).  If hash == ZERO
            // == prev_hash, walk_chain_back() would loop forever.
            let mut hash_bytes = [0u8; 32];
            hash_bytes[..8].copy_from_slice(&((i as u64) + 1).to_be_bytes());
            let hash = Hash32::from_bytes(hash_bytes);
            let cbor = fake_cbor(&hash);

            tasks.push(tokio::spawn(async move {
                h.submit_block(
                    hash,
                    SlotNo(i as u64),
                    BlockNo(i as u64),
                    Hash32::ZERO,
                    cbor,
                )
                .await
                .expect("runner exited")
            }));
        }

        let mut stored = 0usize;
        let mut switched = 0usize;
        let mut already_known = 0usize;

        for task in tasks {
            match task.await.unwrap() {
                AddBlockResult::AddedAsTip { .. } | AddBlockResult::StoredAsFork => stored += 1,
                AddBlockResult::AlreadyKnown => already_known += 1,
                // Each block has a unique block_no so chain selection may
                // switch to a longer fork as blocks arrive out of order.
                AddBlockResult::TriggeredFork { .. } => switched += 1,
                other => panic!("unexpected result: {other:?}"),
            }
        }

        // All N hashes are distinct; every block must be either stored or
        // trigger a fork switch (both outcomes mean the block is in storage).
        assert_eq!(
            stored + switched,
            N,
            "all unique blocks should be stored (stored={stored}, switched={switched})"
        );
        assert_eq!(already_known, 0, "no duplicates submitted");

        // Verify VolatileDB contains exactly N blocks.
        let db = chain_db.read().await;
        assert_eq!(
            db.volatile_block_count(),
            N,
            "VolatileDB should contain {N} blocks"
        );
    }

    // -----------------------------------------------------------------------
    // 6. AddedAsTip / StoredAsFork disambiguation (TDD for #439 follow-up)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_extending_block_returns_added_as_tip() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        let genesis = Hash32::from_bytes([0x01; 32]);
        handle
            .submit_block(
                genesis,
                SlotNo(1),
                BlockNo(0),
                Hash32::ZERO,
                fake_cbor(&genesis),
            )
            .await
            .unwrap();

        let extending = Hash32::from_bytes([0x02; 32]);
        let result = handle
            .submit_block(
                extending,
                SlotNo(10),
                BlockNo(1),
                genesis,
                fake_cbor(&extending),
            )
            .await
            .unwrap();

        match result {
            AddBlockResult::AddedAsTip {
                tip_hash,
                tip_slot,
                tip_block_no,
            } => {
                assert_eq!(tip_hash, extending);
                assert_eq!(tip_slot, SlotNo(10));
                assert_eq!(tip_block_no, BlockNo(1));
            }
            other => panic!(
                "Extending block must return AddedAsTip, got {other:?}. \
                 This disambiguates the normal forge path from StoredAsFork (race lost)."
            ),
        }
    }

    #[tokio::test]
    async fn test_race_lost_block_returns_stored_as_fork() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        let x = Hash32::from_bytes([0xA0; 32]);
        handle
            .submit_block(x, SlotNo(1), BlockNo(0), Hash32::ZERO, fake_cbor(&x))
            .await
            .unwrap();

        let y = Hash32::from_bytes([0xB0; 32]);
        handle
            .submit_block(y, SlotNo(2), BlockNo(1), x, fake_cbor(&y))
            .await
            .unwrap();

        // Z arrives late — still claims prev_hash = x, but selected_chain tip is Y now.
        let z = Hash32::from_bytes([0xC0; 32]);
        let result = handle
            .submit_block(z, SlotNo(3), BlockNo(1), x, fake_cbor(&z))
            .await
            .unwrap();

        assert_eq!(
            result,
            AddBlockResult::StoredAsFork,
            "Race-lost block is a fork block, must return StoredAsFork (not AddedAsTip)"
        );
    }

    // -----------------------------------------------------------------------
    // Adversarial tests for #439 correctness fixes (items 2.3 + 2.4)
    // -----------------------------------------------------------------------

    /// Submitting a strictly-longer fork tip must produce a `TriggeredFork`
    /// result whose `intersection_hash` maps to a block present in VolatileDB
    /// AND whose `intersection_slot` equals the slot stored for that block.
    ///
    /// This invariant prevents the cd3d03a92 regression where the intersection
    /// slot lookup via `get_block_location` failed and the code fell back to
    /// `Point::Origin`, causing the ledger to roll back all the way to genesis.
    ///
    /// Chain layout:
    ///
    ///   common (SlotNo 100, BlockNo 1)
    ///     ├── a2 (SlotNo 200, BlockNo 2) → a3 (SlotNo 300, BlockNo 3)
    ///     └── b2 (SlotNo 200, BlockNo 2) → b3 (SlotNo 300, BlockNo 3)
    ///                                         → b4 (SlotNo 400, BlockNo 4)  ← triggers fork
    ///
    /// When b4 arrives:
    ///   - result is `TriggeredFork`
    ///   - `intersection_hash` == common
    ///   - `intersection_slot` == SlotNo(100)
    ///   - `has_block(&intersection_hash)` is true (block is in ChainDB)
    #[tokio::test]
    async fn test_triggered_fork_intersection_slot_is_resolvable() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let common = Hash32::from_bytes([0xC0; 32]);
        let a2 = Hash32::from_bytes([0xA2; 32]);
        let a3 = Hash32::from_bytes([0xA3; 32]);
        let b2 = Hash32::from_bytes([0xB2; 32]);
        let b3 = Hash32::from_bytes([0xB3; 32]);
        let b4 = Hash32::from_bytes([0xB4; 32]);

        // Build the selected (a) chain.
        let r = handle
            .submit_block(
                common,
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&common),
            )
            .await
            .unwrap();
        assert!(
            matches!(r, AddBlockResult::AddedAsTip { .. }),
            "common must extend tip: {r:?}"
        );

        handle
            .submit_block(a2, SlotNo(200), BlockNo(2), common, fake_cbor(&a2))
            .await
            .unwrap();
        handle
            .submit_block(a3, SlotNo(300), BlockNo(3), a2, fake_cbor(&a3))
            .await
            .unwrap();

        // Build the competing (b) fork — b2 and b3 at same heights, no switch yet.
        let r = handle
            .submit_block(b2, SlotNo(200), BlockNo(2), common, fake_cbor(&b2))
            .await
            .unwrap();
        assert_eq!(
            r,
            AddBlockResult::StoredAsFork,
            "b2 must be stored as fork: {r:?}"
        );

        let r = handle
            .submit_block(b3, SlotNo(300), BlockNo(3), b2, fake_cbor(&b3))
            .await
            .unwrap();
        assert_eq!(
            r,
            AddBlockResult::StoredAsFork,
            "b3 must be stored as fork: {r:?}"
        );

        // b4 is strictly longer (BlockNo 4 > 3) — must trigger a fork switch.
        let r = handle
            .submit_block(b4, SlotNo(400), BlockNo(4), b3, fake_cbor(&b4))
            .await
            .unwrap();

        match r {
            AddBlockResult::TriggeredFork {
                intersection_hash,
                intersection_slot,
                ..
            } => {
                // Invariant 1: intersection must be the common ancestor.
                assert_eq!(
                    intersection_hash, common,
                    "intersection_hash must equal the common ancestor block (item 2.3)"
                );

                // Invariant 2: intersection slot must be resolved from the block
                // stored in VolatileDB, NOT fabricated or defaulted.
                assert_eq!(
                    intersection_slot,
                    SlotNo(100),
                    "intersection_slot must equal the slot stored for `common` \
                     (item 2.4: no Point::Origin fallback)"
                );

                // Invariant 3: the intersection block must be present in ChainDB
                // so any subsequent ledger rollback lookup will succeed.
                let db = chain_db.read().await;
                assert!(
                    db.has_block(&intersection_hash),
                    "intersection block must be present in ChainDB — \
                     a missing block would cause ledger rollback to fail (cd3d03a92 regression)"
                );
            }
            other => panic!("b4 (strictly longer fork) must return TriggeredFork; got: {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // Bug D (issue #497) — Praos tiebreaker regression tests
    // -----------------------------------------------------------------------
    //
    // The legacy tests in this module pass `None` for the header via
    // `submit_block`, so they exercise the strict-greater fallback unchanged.
    // The tests below pass synthesized `BlockHeader`s via the new
    // `submit_block_with_view` method, so they exercise the Praos
    // `comparePraos` tiebreaker imported from dugite-consensus.

    use dugite_primitives::block::{BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
    use dugite_primitives::era::Era;
    use dugite_primitives::time::{BlockNo as PrimBlockNo, SlotNo as PrimSlotNo};

    /// Construct a minimal BlockHeader for tiebreaker tests.
    ///
    /// `issuer_vkey` determines the pool ID (blake2b-224 of these bytes).
    /// `vrf_output` is the VRF output bytes used by the Praos cross-pool
    /// tiebreaker — lower lex wins.
    /// `opcert_seq` is the operational certificate sequence number — used by
    /// the same-pool-same-slot tiebreaker.
    /// `protocol_major` selects the era: 9..=11 → Conway (5-slot window),
    /// 12+ → Dijkstra, 7..=8 → Babbage (unrestricted), etc.
    #[allow(clippy::too_many_arguments)]
    fn praos_view(
        hash_bytes: [u8; 32],
        prev_hash_bytes: [u8; 32],
        slot: u64,
        block_no: u64,
        issuer_vkey: Vec<u8>,
        opcert_seq: u64,
        vrf_output: Vec<u8>,
        protocol_major: u64,
    ) -> SelectView {
        let header = BlockHeader {
            header_hash: Hash32::from_bytes(hash_bytes),
            prev_hash: Hash32::from_bytes(prev_hash_bytes),
            issuer_vkey,
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vrf_output,
                proof: vec![],
            },
            block_number: PrimBlockNo(block_no),
            slot: PrimSlotNo(slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: opcert_seq,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion {
                major: protocol_major,
                minor: 0,
            },
            kes_signature: vec![],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
        };
        // These tests name an era by its protocol major.
        SelectView::of_header(Era::from_protocol_major(protocol_major), &header, false)
    }

    /// Bug D regression: equal block_no + lower VRF on candidate + within the
    /// 5-slot Conway window → MUST trigger a fork switch.
    ///
    /// Mirrors the local-devnet scenario where two BPs slot-battle at f=0.2
    /// and never converged under the old strict-greater filter.
    #[tokio::test]
    async fn praos_tiebreaker_switches_on_equal_block_no_lower_vrf_in_window() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        // Common parent at slot 100, block_no 1 (Conway era, protocol_major 9).
        let common_bytes = [0xC0u8; 32];
        let common_view = praos_view(
            common_bytes,
            [0u8; 32],
            100,
            1,
            vec![0xAA; 32],
            0,
            vec![0xFF; 32],
            9,
        );
        handle
            .submit_block_with_view(
                Hash32::from_bytes(common_bytes),
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&Hash32::from_bytes(common_bytes)),
                common_view,
            )
            .await
            .expect("runner alive");

        // Current tip: pool A forges at slot 110, block_no 2, vrf=0xFF.
        let a_bytes = [0xA2u8; 32];
        let a_view = praos_view(
            a_bytes,
            common_bytes,
            110,
            2,
            vec![0xAA; 32], // pool A vkey
            1,
            vec![0xFFu8; 32], // high VRF
            9,
        );
        let r = handle
            .submit_block_with_view(
                Hash32::from_bytes(a_bytes),
                SlotNo(110),
                BlockNo(2),
                Hash32::from_bytes(common_bytes),
                fake_cbor(&Hash32::from_bytes(a_bytes)),
                a_view,
            )
            .await
            .expect("runner alive");
        assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "a: {r:?}");

        // Candidate: pool B forges at slot 112 (within 5-slot window),
        // block_no 2 (same as A), vrf=0x00 (strictly lower than A's 0xFF).
        // Praos tiebreaker: lower VRF wins → MUST switch to B.
        let b_bytes = [0xB2u8; 32];
        let b_view = praos_view(
            b_bytes,
            common_bytes,
            112,
            2,
            vec![0xBB; 32], // pool B vkey (different from A)
            1,
            vec![0x00u8; 32], // low VRF
            9,
        );
        let r = handle
            .submit_block_with_view(
                Hash32::from_bytes(b_bytes),
                SlotNo(112),
                BlockNo(2),
                Hash32::from_bytes(common_bytes),
                fake_cbor(&Hash32::from_bytes(b_bytes)),
                b_view,
            )
            .await
            .expect("runner alive");

        match r {
            AddBlockResult::TriggeredFork { .. } => {} // OK
            other => panic!(
                "expected TriggeredFork (Praos tiebreaker should switch on lower VRF \
                 within 5-slot window), got: {other:?}"
            ),
        }
    }

    /// Bug D regression: equal block_no + lower VRF on candidate but OUTSIDE
    /// the 5-slot Conway window → MUST NOT switch (RestrictedVRFTiebreaker).
    #[tokio::test]
    async fn praos_tiebreaker_does_not_switch_when_slot_gap_exceeds_window() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        // Same setup as above, but candidate slot is 120 vs current tip slot
        // 110 (gap of 10, exceeds the Conway window of 5).
        let common_bytes = [0xC0u8; 32];
        let common_view = praos_view(
            common_bytes,
            [0u8; 32],
            100,
            1,
            vec![0xAA; 32],
            0,
            vec![0xFF; 32],
            9,
        );
        handle
            .submit_block_with_view(
                Hash32::from_bytes(common_bytes),
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&Hash32::from_bytes(common_bytes)),
                common_view,
            )
            .await
            .unwrap();

        let a_bytes = [0xA2u8; 32];
        let a_view = praos_view(
            a_bytes,
            common_bytes,
            110,
            2,
            vec![0xAA; 32],
            1,
            vec![0xFFu8; 32],
            9,
        );
        handle
            .submit_block_with_view(
                Hash32::from_bytes(a_bytes),
                SlotNo(110),
                BlockNo(2),
                Hash32::from_bytes(common_bytes),
                fake_cbor(&Hash32::from_bytes(a_bytes)),
                a_view,
            )
            .await
            .unwrap();

        // Candidate B at slot 120 (>5 from A's slot 110), block_no 2, lower VRF.
        let b_bytes = [0xB2u8; 32];
        let b_view = praos_view(
            b_bytes,
            common_bytes,
            120,
            2,
            vec![0xBB; 32],
            1,
            vec![0x00u8; 32],
            9,
        );
        let r = handle
            .submit_block_with_view(
                Hash32::from_bytes(b_bytes),
                SlotNo(120),
                BlockNo(2),
                Hash32::from_bytes(common_bytes),
                fake_cbor(&Hash32::from_bytes(b_bytes)),
                b_view,
            )
            .await
            .unwrap();

        assert_eq!(
            r,
            AddBlockResult::StoredAsFork,
            "expected StoredAsFork: slot gap {} > Conway window {}, RestrictedVRFTiebreaker \
             must keep current selection",
            10,
            5
        );
    }

    /// Our tip A (pool 0xAA, slot 110, VRF output 0x80...) and a candidate of the
    /// same length from another pool, `slot_gap` slots later, in the era of
    /// `protocol_major`. Returns what the queue did with the candidate.
    async fn offer_an_equal_length_candidate(
        protocol_major: u64,
        slot_gap: u64,
        candidate_vrf: u8,
    ) -> AddBlockResult {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);

        let (common, a, b) = ([0xC0u8; 32], [0xA2u8; 32], [0xB2u8; 32]);
        let blocks = [
            (common, [0u8; 32], 100, 1, 0xAAu8, 0xFFu8),
            (a, common, 110, 2, 0xAA, 0x80),
            (b, common, 110 + slot_gap, 2, 0xBB, candidate_vrf),
        ];
        let mut last = None;
        for (hash, parent, slot, block_no, pool, vrf) in blocks {
            let view = praos_view(
                hash,
                parent,
                slot,
                block_no,
                vec![pool; 32],
                1,
                vec![vrf; 32],
                protocol_major,
            );
            let r = handle
                .submit_block_with_view(
                    Hash32::from_bytes(hash),
                    SlotNo(slot),
                    BlockNo(block_no),
                    Hash32::from_bytes(parent),
                    fake_cbor(&Hash32::from_bytes(hash)),
                    view,
                )
                .await
                .expect("runner alive");
            if hash != b {
                assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{r:?}");
            }
            last = Some(r);
        }
        last.unwrap()
    }

    /// Dijkstra restricts the VRF comparison to tips at most 5 slots apart, as
    /// Conway does (`RestrictedVRFTiebreaker 5`, `Shelley/Ledger/Config.hs`,
    /// ouroboros-consensus 5.5.0.0); Babbage does not restrict it. The same
    /// candidate, 10 slots after our tip with the lower VRF output, wins in
    /// Babbage only.
    #[tokio::test]
    async fn a_dijkstra_tip_restricts_the_vrf_comparison_as_conway_does() {
        for (major, era) in [(9u64, "Conway"), (12, "Dijkstra")] {
            let near = offer_an_equal_length_candidate(major, 2, 0x00).await;
            assert!(
                matches!(near, AddBlockResult::TriggeredFork { .. }),
                "{era}, 2 slots apart, lower VRF: {near:?}"
            );
            let far = offer_an_equal_length_candidate(major, 10, 0x00).await;
            assert_eq!(far, AddBlockResult::StoredAsFork, "{era}, 10 slots apart");
        }
        let babbage = offer_an_equal_length_candidate(8, 10, 0x00).await;
        assert!(
            matches!(babbage, AddBlockResult::TriggeredFork { .. }),
            "Babbage compares the VRF outputs at any distance: {babbage:?}"
        );
    }

    /// A candidate with the same VRF output as our tip is equally good and is
    /// not selected: `preferCandidate` asks for a strictly better chain
    /// (`comparePraos`, `Protocol/Praos/Common.hs`). One with a higher output
    /// loses. In every era, restricted or not.
    #[tokio::test]
    async fn a_candidate_with_an_equal_or_higher_vrf_output_is_not_selected() {
        for major in [8u64, 9, 12] {
            for (vrf, what) in [(0x80u8, "equal"), (0x81, "higher")] {
                let r = offer_an_equal_length_candidate(major, 2, vrf).await;
                assert_eq!(
                    r,
                    AddBlockResult::StoredAsFork,
                    "major {major}, {what} VRF output"
                );
            }
        }
    }

    /// With the origin as our tip, the first block of a chain is selected
    /// though its number, 0, is not above anything: Haskell switches from an
    /// empty fragment to any candidate that is not the anchor itself
    /// (`preferAnchoredCandidate`, `Util/AnchoredFragment.hs` L192-196,
    /// ouroboros-consensus 5.5.0.0).
    #[tokio::test]
    async fn from_the_origin_a_block_with_number_zero_is_selected() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner = tokio::spawn(runner);
        assert!(chain_db.read().await.get_tip_info().is_none());

        let first = [0x51u8; 32];
        let r = handle
            .submit_block_with_view(
                Hash32::from_bytes(first),
                SlotNo(3),
                BlockNo(0),
                Hash32::ZERO,
                fake_cbor(&Hash32::from_bytes(first)),
                praos_view(first, [0u8; 32], 3, 0, vec![0xAA; 32], 0, vec![0x80; 32], 9),
            )
            .await
            .expect("runner alive");
        assert!(
            matches!(
                r,
                AddBlockResult::AddedAsTip { tip_hash, tip_block_no, .. }
                    if tip_hash == Hash32::from_bytes(first) && tip_block_no == BlockNo(0)
            ),
            "{r:?}"
        );
        assert_eq!(
            chain_db.read().await.get_tip_info().unwrap().1,
            Hash32::from_bytes(first)
        );
    }

    /// Sanity regression: strictly-greater block_no still triggers a switch
    /// when full headers are present. (The existing strict-greater test uses
    /// `submit_block`; this twin confirms the Praos path agrees.)
    #[tokio::test]
    async fn praos_tiebreaker_switches_on_strictly_greater_block_no() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());

        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        let common_bytes = [0xC0u8; 32];
        let common_view = praos_view(
            common_bytes,
            [0u8; 32],
            100,
            1,
            vec![0xAA; 32],
            0,
            vec![0xFF; 32],
            9,
        );
        handle
            .submit_block_with_view(
                Hash32::from_bytes(common_bytes),
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                fake_cbor(&Hash32::from_bytes(common_bytes)),
                common_view,
            )
            .await
            .unwrap();

        let a_bytes = [0xA2u8; 32];
        let a_view = praos_view(
            a_bytes,
            common_bytes,
            110,
            2,
            vec![0xAA; 32],
            1,
            vec![0xFFu8; 32],
            9,
        );
        handle
            .submit_block_with_view(
                Hash32::from_bytes(a_bytes),
                SlotNo(110),
                BlockNo(2),
                Hash32::from_bytes(common_bytes),
                fake_cbor(&Hash32::from_bytes(a_bytes)),
                a_view,
            )
            .await
            .unwrap();

        // Sibling fork at block_no 2 with a VRF that is NOT lower than a's
        // (equal, so the praos tiebreaker says "no switch" — b2 stays as a
        // fork at the same height as the current tip).  Then extending to
        // block_no 3 (strictly greater) MUST trigger a switch under both
        // the legacy strict-greater rule and the Praos comparator path.
        let b2_bytes = [0xB2u8; 32];
        let b2_view = praos_view(
            b2_bytes,
            common_bytes,
            115,
            2,
            vec![0xBB; 32],
            1,
            vec![0xFFu8; 32], // equal to a's vrf — Praos tiebreaker = ShouldNotSwitch
            9,
        );
        let b2_result = handle
            .submit_block_with_view(
                Hash32::from_bytes(b2_bytes),
                SlotNo(115),
                BlockNo(2),
                Hash32::from_bytes(common_bytes),
                fake_cbor(&Hash32::from_bytes(b2_bytes)),
                b2_view,
            )
            .await
            .unwrap();
        // Pin the intermediate state: b2 has equal block_no AND equal VRF to
        // `a`, so Praos's comparePraos returns ShouldNotSwitch EQ and b2 must
        // remain a fork. Asserting this prevents a future regression that
        // would adopt equal-VRF candidates from passing this test on the
        // b3 step alone.
        assert_eq!(
            b2_result,
            AddBlockResult::StoredAsFork,
            "b2 (equal block_no, equal VRF) must stay a fork — Praos tiebreaker = ShouldNotSwitch EQ; got {b2_result:?}",
        );

        let b3_bytes = [0xB3u8; 32];
        let b3_view = praos_view(
            b3_bytes,
            b2_bytes,
            117,
            3,
            vec![0xBB; 32],
            2,
            vec![0x88; 32],
            9,
        );
        let r = handle
            .submit_block_with_view(
                Hash32::from_bytes(b3_bytes),
                SlotNo(117),
                BlockNo(3),
                Hash32::from_bytes(b2_bytes),
                fake_cbor(&Hash32::from_bytes(b3_bytes)),
                b3_view,
            )
            .await
            .unwrap();

        match r {
            AddBlockResult::TriggeredFork { .. } => {} // OK
            other => panic!(
                "strictly greater block_no MUST trigger switch under both legacy and Praos rules, got: {other:?}"
            ),
        }
    }

    // -----------------------------------------------------------------------
    // LoE (trimToLoE) behaviour — Ouroboros Genesis
    // -----------------------------------------------------------------------

    fn h(b: u8) -> Hash32 {
        Hash32::from_bytes([b; 32])
    }

    /// Install an LoE on the ChainDB and return the publisher.
    async fn install_loe(
        chain_db: &Arc<SharedChainDb>,
        initial: dugite_consensus::loe::LoeState,
    ) -> Arc<arc_swap::ArcSwap<dugite_consensus::loe::LoeState>> {
        let handle = Arc::new(arc_swap::ArcSwap::from_pointee(initial));
        chain_db.write().await.set_loe_handle(handle.clone());
        handle
    }

    fn loe_fragment(
        anchor: Option<(u64, u8)>,
        entries: &[(u64, u8)],
        k: u64,
    ) -> dugite_consensus::loe::LoeState {
        use dugite_consensus::loe::{LoePoint, LoeState};
        LoeState::Fragment {
            anchor: anchor.map(|(slot, b)| LoePoint {
                slot,
                hash: [b; 32],
            }),
            entries: entries
                .iter()
                .map(|(slot, b)| LoePoint {
                    slot: *slot,
                    hash: [*b; 32],
                })
                .collect(),
            k,
        }
    }

    #[tokio::test]
    async fn loe_disabled_is_identity_with_praos() {
        // Publishing LoeState::Disabled must behave exactly like no handle.
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let _loe = install_loe(&chain_db, dugite_consensus::loe::LoeState::Disabled).await;
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        for i in 1..=5u8 {
            let prev = if i == 1 { Hash32::ZERO } else { h(i - 1) };
            let r = handle
                .submit_block(
                    h(i),
                    SlotNo(i as u64 * 10),
                    BlockNo(i as u64),
                    prev,
                    vec![i],
                )
                .await
                .unwrap();
            assert!(
                matches!(r, AddBlockResult::AddedAsTip { .. }),
                "Disabled LoE must not defer extensions (block {i}): {r:?}"
            );
        }
    }

    #[tokio::test]
    async fn loe_defers_extension_beyond_k_then_adopts_on_advance() {
        // LoE = empty fragment at Origin, k = 2: blocks 1,2 adopt; block 3
        // is stored-not-adopted (deferred). When the LoE advances to cover
        // block 1, ReprocessLoE adopts block 3 (depth from new tip = 2 ≤ k).
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let loe = install_loe(&chain_db, loe_fragment(None, &[], 2)).await;
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        let r1 = handle
            .submit_block(h(1), SlotNo(10), BlockNo(1), Hash32::ZERO, vec![1])
            .await
            .unwrap();
        assert!(matches!(r1, AddBlockResult::AddedAsTip { .. }), "{r1:?}");
        let r2 = handle
            .submit_block(h(2), SlotNo(20), BlockNo(2), h(1), vec![2])
            .await
            .unwrap();
        assert!(matches!(r2, AddBlockResult::AddedAsTip { .. }), "{r2:?}");

        // Depth 3 past the LoE tip (Origin) → deferred.
        let r3 = handle
            .submit_block(h(3), SlotNo(30), BlockNo(3), h(2), vec![3])
            .await
            .unwrap();
        assert_eq!(
            r3,
            AddBlockResult::StoredAsFork,
            "extension beyond k past the LoE tip must be deferred"
        );
        // Selection unchanged.
        assert_eq!(
            chain_db.read().await.get_tip_info().map(|(_, h_, _)| h_),
            Some(h(2))
        );

        // LoE advances: tip = block 1 → block 3 is now depth 2 ≤ k.
        loe.store(Arc::new(loe_fragment(None, &[(10, 1)], 2)));
        let r = handle.reprocess_loe().await.unwrap();
        match r {
            AddBlockResult::TriggeredFork { apply, .. } => {
                assert_eq!(apply, vec![h(3)], "deferred block adopted on LoE advance");
            }
            other => panic!("expected TriggeredFork, got {other:?}"),
        }
        assert_eq!(
            chain_db.read().await.get_tip_info().map(|(_, h_, _)| h_),
            Some(h(3))
        );
    }

    #[tokio::test]
    async fn loe_rejects_fork_diverging_below_its_tip() {
        // Selection a1,a2 with LoE fragment [a1,a2] (the peers' common
        // prefix). A higher-block_no fork c2 child of a1 diverges from the
        // fragment BELOW its tip → candPrefix case → never adopted while the
        // LoE says peers agree on a2.
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let loe = install_loe(&chain_db, loe_fragment(None, &[(10, 1), (20, 2)], 10)).await;
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        handle
            .submit_block(h(1), SlotNo(10), BlockNo(1), Hash32::ZERO, vec![1])
            .await
            .unwrap();
        handle
            .submit_block(h(2), SlotNo(20), BlockNo(2), h(1), vec![2])
            .await
            .unwrap();

        // Competing fork: c3 (block_no 3!) child of a1 — longer than the
        // selection but diverging from the LoE fragment below its tip.
        let r = handle
            .submit_block(h(0xC3), SlotNo(25), BlockNo(3), h(1), vec![3])
            .await
            .unwrap();
        assert_eq!(r, AddBlockResult::StoredAsFork, "divergent fork deferred");
        assert_eq!(
            chain_db.read().await.get_tip_info().map(|(_, h_, _)| h_),
            Some(h(2)),
            "selection must hold while the LoE covers the honest chain"
        );

        // The peers switch: the LoE fragment now ends at a1 (the fork point).
        // The deferred fork (1 block past the new LoE tip) becomes adoptable.
        loe.store(Arc::new(loe_fragment(None, &[(10, 1)], 10)));
        let r = handle.reprocess_loe().await.unwrap();
        match r {
            AddBlockResult::TriggeredFork {
                apply, rollback, ..
            } => {
                assert_eq!(apply, vec![h(0xC3)]);
                assert_eq!(rollback, vec![h(2)], "a2 rolled back");
            }
            other => panic!("expected TriggeredFork, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn loe_trims_overlong_candidate_to_k_past_tip() {
        // k = 2, LoE tip = block 1. A 5-block chain is stored; selection may
        // only advance to block 3 (= LoE tip + k). After the LoE advances to
        // block 3, the rest follows.
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let loe = install_loe(&chain_db, loe_fragment(None, &[(10, 1)], 2)).await;
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        // b1..b2 extend within k of the tip; b3 hits depth 2 (allowed);
        // b4, b5 deferred.
        for i in 1..=5u8 {
            let prev = if i == 1 { Hash32::ZERO } else { h(i - 1) };
            let _ = handle
                .submit_block(
                    h(i),
                    SlotNo(i as u64 * 10),
                    BlockNo(i as u64),
                    prev,
                    vec![i],
                )
                .await
                .unwrap();
        }
        assert_eq!(
            chain_db.read().await.get_tip_info().map(|(_, h_, _)| h_),
            Some(h(3)),
            "selection holds at LoE tip + k"
        );

        // LoE advances to block 3 → the stored suffix (b4, b5) is adoptable:
        // the candidate b5 is depth 2 ≤ k past the new tip.
        loe.store(Arc::new(loe_fragment(
            None,
            &[(10, 1), (20, 2), (30, 3)],
            2,
        )));
        let r = handle.reprocess_loe().await.unwrap();
        match r {
            AddBlockResult::TriggeredFork { apply, .. } => {
                assert_eq!(apply, vec![h(4), h(5)]);
            }
            other => panic!("expected TriggeredFork, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn loe_trims_candidate_arbitrarily_deep_past_tip() {
        // The bulk-sync stall shape (mainnet Byron, 2026-07-28): BlockFetch
        // accumulates a volatile candidate chain far deeper past the LoE tip
        // than k + fragment length, while selection is pinned at the tip.
        // Haskell's trimToLoE has no depth limit — the candidate must be
        // TRIMMED to LoE tip + k, never deferred outright, no matter how deep
        // it is. (A walk cap of k + members + 2 turned deep candidates into
        // Deferred, freezing selection until the LoE jumped forward.)
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let loe = install_loe(&chain_db, loe_fragment(None, &[(10, 1)], 2)).await;
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        // 12-block chain: b2, b3 adopt (≤ k past LoE tip b1); b4..b12 stored
        // deferred, forming a candidate 9 blocks past the LoE tip — beyond
        // the old cap of k + members + 2 = 5.
        for i in 1..=12u8 {
            let prev = if i == 1 { Hash32::ZERO } else { h(i - 1) };
            let _ = handle
                .submit_block(
                    h(i),
                    SlotNo(i as u64 * 10),
                    BlockNo(i as u64),
                    prev,
                    vec![i],
                )
                .await
                .unwrap();
        }
        assert_eq!(
            chain_db.read().await.get_tip_info().map(|(_, h_, _)| h_),
            Some(h(3)),
            "selection holds at LoE tip + k"
        );

        // LoE advances to block 3. The candidate tip b12 is now 9 blocks
        // past the new LoE tip — still far beyond the old cap. Selection
        // must adopt exactly k more blocks (b4, b5), not defer.
        loe.store(Arc::new(loe_fragment(
            None,
            &[(10, 1), (20, 2), (30, 3)],
            2,
        )));
        let r = handle.reprocess_loe().await.unwrap();
        match r {
            AddBlockResult::TriggeredFork { apply, .. } => {
                assert_eq!(
                    apply,
                    vec![h(4), h(5)],
                    "deep candidate must be trimmed to LoE tip + k"
                );
            }
            other => panic!("expected TriggeredFork adopting the k-prefix, got {other:?}"),
        }
        assert_eq!(
            chain_db.read().await.get_tip_info().map(|(_, h_, _)| h_),
            Some(h(5))
        );
    }

    #[tokio::test]
    async fn header_carrying_blocks_obey_the_loe_like_any_other() {
        // The forge submits its own block through `submit_block_with_view`,
        // the call BlockFetch uses (Haskell: `addBlockAsync`, with no
        // exemption for the node's own block). LoE empty@Origin, k = 2:
        // blocks 1 and 2 are adopted, every later block is stored and not
        // adopted.
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let _loe = install_loe(&chain_db, loe_fragment(None, &[], 2)).await;
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);

        for i in 1..=6u8 {
            let prev = if i == 1 { Hash32::ZERO } else { h(i - 1) };
            let r = handle
                .submit_block_with_view(
                    h(i),
                    SlotNo(i as u64 * 10),
                    BlockNo(i as u64),
                    prev,
                    vec![i],
                    praos_view(
                        *h(i).as_bytes(),
                        if i == 1 {
                            [0u8; 32]
                        } else {
                            *h(i - 1).as_bytes()
                        },
                        i as u64 * 10,
                        i as u64,
                        vec![0xAA],
                        i as u64,
                        vec![i],
                        10,
                    ),
                )
                .await
                .unwrap();
            if i <= 2 {
                assert!(
                    matches!(r, AddBlockResult::AddedAsTip { .. }),
                    "block {i} is within k of the LoE tip: {r:?}"
                );
            } else {
                assert_eq!(
                    r,
                    AddBlockResult::StoredAsFork,
                    "block {i} is past k of the LoE tip: stored, not adopted"
                );
                assert!(
                    chain_db.read().await.has_block(&h(i)),
                    "block {i} is stored"
                );
            }
        }
        assert_eq!(
            chain_db.read().await.get_tip_info().map(|(_, _, bn)| bn.0),
            Some(2),
            "the selection stops at LoE tip + k"
        );
    }

    #[tokio::test]
    async fn loe_reprocess_noop_when_nothing_deferred() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        let _loe = install_loe(&chain_db, loe_fragment(None, &[], 10)).await;
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);
        handle
            .submit_block(h(1), SlotNo(10), BlockNo(1), Hash32::ZERO, vec![1])
            .await
            .unwrap();
        let r = handle.reprocess_loe().await.unwrap();
        assert_eq!(r, AddBlockResult::StoredAsFork, "no-op reprocess");
    }

    /// A new LoE is read even when it sits at the address of the one the last
    /// selection used. Two publications between two selections are enough: the
    /// first frees the old value, the second can be allocated in its place.
    /// Chain selection recognised its cached view by that address alone, went on
    /// with the old limit, and the reprocess of the new LoE did nothing.
    ///
    /// `Arc::make_mut` stands in for the allocator: it writes in place exactly
    /// when nothing else holds the old value.
    #[tokio::test]
    async fn loe_a_new_value_at_the_address_of_the_old_one_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = make_chain_db(dir.path());
        // k = 0: the selection may reach the LoE tip and no further.
        let old = loe_fragment(None, &[(10, 1)], 0);
        let new = loe_fragment(None, &[(10, 1), (20, 2)], 0);
        let loe = install_loe(&chain_db, old.clone()).await;
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        let _runner_task = tokio::spawn(runner);
        handle
            .submit_block(h(1), SlotNo(10), BlockNo(1), Hash32::ZERO, vec![1])
            .await
            .unwrap();
        let r = handle
            .submit_block(h(2), SlotNo(20), BlockNo(2), h(1), vec![2])
            .await
            .unwrap();
        assert_eq!(r, AddBlockResult::StoredAsFork, "past the old limit");

        let mut slot = loe.swap(Arc::new(old));
        *Arc::make_mut(&mut slot) = new;
        loe.store(slot);
        handle.reprocess_loe().await.unwrap();
        assert_eq!(
            chain_db.read().await.get_tip_info().map(|(_, h_, _)| h_),
            Some(h(2)),
            "within the new limit"
        );
    }

    // -----------------------------------------------------------------------
    // Blocks at or below the immutable tip (Haskell `olderThanImmTip`)
    // -----------------------------------------------------------------------

    /// Blocks 1..=7 are immutable (hash = number, slot = 10 * number), and with
    /// `volatile_to` above 7 the chain goes on in the VolatileDB.
    async fn immutable_to_7(dir: &Path, volatile_to: u8) -> (ChainSelHandle, Arc<SharedChainDb>) {
        let chain_db = make_chain_db(dir);
        {
            let mut db = chain_db.write().await;
            for n in 1..=7u8 {
                let hash = Hash32::from_bytes([n; 32]);
                let slot = SlotNo(u64::from(n) * 10);
                db.put_blocks_batch(&[(slot, &hash, BlockNo(n.into()), &[0x55, n][..], false)])
                    .unwrap();
            }
        }
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        tokio::spawn(runner);
        for n in 8..=volatile_to {
            let r = submit_old(&handle, n, u64::from(n) * 10, n, n - 1, vec![0x55]).await;
            assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{n}: {r:?}");
        }
        (handle, chain_db)
    }

    async fn submit_old(
        handle: &ChainSelHandle,
        hash: u8,
        slot: u64,
        block_no: u8,
        prev: u8,
        cbor: Vec<u8>,
    ) -> AddBlockResult {
        let [hash, prev] = [hash, prev].map(|b| Hash32::from_bytes([b; 32]));
        handle
            .submit_block(hash, SlotNo(slot), BlockNo(block_no.into()), prev, cbor)
            .await
            .expect("runner exited")
    }

    /// The limit is the immutable tip's number itself. What decides is the
    /// number, not the slot: these blocks are all later than the immutable tip.
    /// An ignored block leaves no trace, neither stored nor marked invalid.
    #[tokio::test]
    async fn a_block_at_or_below_the_immutable_tip_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (handle, chain_db) = immutable_to_7(dir.path(), 9).await;
        for (hash, number) in [(106, 6), (107, 7)] {
            let r = submit_old(&handle, hash, 95, number, number - 1, vec![0x55]).await;
            assert_eq!(r, AddBlockResult::OlderThanImmutableTip, "number {number}");
            let hash = Hash32::from_bytes([hash; 32]);
            assert!(!chain_db.read().await.has_block(&hash), "not stored");
        }
        assert!(handle.invalid_cache.read().await.is_empty());

        let r = submit_old(&handle, 108, 95, 8, 7, vec![0x55]).await;
        assert_eq!(r, AddBlockResult::StoredAsFork, "one above the limit");
        assert_eq!(chain_db.read().await.get_tip().block_number, BlockNo(9));
    }

    /// The cache follows the immutable tip, here at slot 70: the next block that comes
    /// in clears out what is from before it.
    #[tokio::test]
    async fn invalid_blocks_are_forgotten_when_the_immutable_tip_is_past_them() {
        let dir = tempfile::tempdir().unwrap();
        let (handle, chain_db) = immutable_to_7(dir.path(), 9).await;
        let tip = chain_db.read().await.get_immutable_tip_point();
        assert_eq!(tip.and_then(|tip| tip.slot()), Some(SlotNo(70)));
        let hash = |n: u8| Hash32::from_bytes([n; 32]);
        for (n, slot) in [(201, 69), (202, 70), (203, 95)] {
            let mut cache = handle.invalid_cache.write().await;
            cache.insert(hash(n), SlotNo(slot), "bad".into());
        }
        let r = submit_old(&handle, 108, 95, 8, 7, vec![0x55]).await;
        assert_eq!(r, AddBlockResult::StoredAsFork);
        let cache = handle.invalid_cache.read().await;
        assert_eq!(
            [201, 202, 203].map(|n| cache.refuted(&hash(n)).is_some()),
            [false, true, true]
        );
    }

    /// Age is asked first, as in Haskell's `chainSelSync`: an old block that is
    /// in the ImmutableDB, or known to be invalid, is only ignored.
    #[tokio::test]
    async fn the_age_of_a_block_is_asked_before_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let (handle, _db) = immutable_to_7(dir.path(), 9).await;
        let bad = Hash32::from_bytes([107; 32]);
        handle
            .invalid_cache
            .write()
            .await
            .insert(bad, SlotNo(70), "bad".to_string());
        for (hash, number) in [(5, 5), (7, 7), (107, 7)] {
            let r = submit_old(&handle, hash, 70, number, number - 1, vec![0x55]).await;
            assert_eq!(r, AddBlockResult::OlderThanImmutableTip, "block {hash}");
        }
        let r = submit_old(&handle, 8, 80, 8, 7, vec![0x55]).await;
        assert_eq!(r, AddBlockResult::AlreadyKnown);
    }

    /// An EBB has the number of the block before it. The one after the immutable
    /// tip therefore has the tip's number and must be taken, or the chain could
    /// not go on (Haskell's special case, for an empty VolatileDB). An EBB with a
    /// lower number is too old like any other block.
    #[tokio::test]
    async fn the_boundary_block_after_the_immutable_tip_is_not_too_old() {
        let dir = tempfile::tempdir().unwrap();
        let (handle, _db) = immutable_to_7(dir.path(), 7).await;
        let ebb = vec![0x82, 0x00, 0x55];
        let r = submit_old(&handle, 206, 80, 6, 5, ebb.clone()).await;
        assert_eq!(r, AddBlockResult::OlderThanImmutableTip);

        let r = submit_old(&handle, 207, 80, 7, 7, ebb).await;
        let ebb_hash = Hash32::from_bytes([207; 32]);
        assert!(
            matches!(r, AddBlockResult::AddedAsTip { tip_hash, .. } if tip_hash == ebb_hash),
            "{r:?}"
        );
        let r = submit_old(&handle, 8, 80, 8, 207, vec![0x55]).await;
        assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{r:?}");
    }

    /// Nothing is too old for an empty ImmutableDB, not even block 0.
    #[tokio::test]
    async fn no_block_is_too_old_without_an_immutable_tip() {
        let dir = tempfile::tempdir().unwrap();
        let (handle, runner) = ChainSelHandle::new(make_chain_db(dir.path()));
        tokio::spawn(runner);
        let r = submit_old(&handle, 1, 0, 0, 0, vec![0x55]).await;
        assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{r:?}");
    }
}
