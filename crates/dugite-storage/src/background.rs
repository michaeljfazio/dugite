//! Background storage maintenance operations matching Haskell's Background.hs.
//!
//! This module implements two periodic operations that keep the storage
//! subsystem healthy between block applications:
//!
//! 1. **[`GcScheduler`]** — Tracks blocks that have been copied to ImmutableDB
//!    but not yet removed from VolatileDB.  After a 60-second delay (matching
//!    the Haskell GC delay) the scheduler calls back into `ChainDB` to drop the
//!    entry.  Uses `slot <` (strict less-than) to preserve the EBB invariant:
//!    Epoch Boundary Blocks share a slot with the first block of the next epoch
//!    and must never be GC'd prematurely.  Matches Haskell's `garbageCollectBlocks`
//!    and the `GcSchedule` type in `Background.hs`.
//!
//! 2. **[`SnapshotScheduler`]** — Decides when to persist the LedgerSeq anchor
//!    state to disk.  Triggers on an epoch boundary, a multiple of a slot
//!    interval, or graceful shutdown — mirroring Haskell's `defaultSnapshotPolicy` in
//!    `LedgerDB/Snapshots.hs` (rate limit 10 min, and once the node has been
//!    caught up a random delay of 5 min to 6 h).  The actual persistence is
//!    carried out by a
//!    caller-supplied callback so that this module remains free of any
//!    `dugite-ledger` dependency.
//!
//! # Haskell references
//!
//! * `ouroboros-consensus/src/ouroboros-consensus/Ouroboros/Consensus/Storage/ChainDB/Impl/Background.hs`
//!   — `garbageCollectBlocks`, `GcSchedule`
//! * TR §chaindb:gc:delay — "1 minute delay, slot < (not <=) for EBB invariant"
//!
//! # Design notes
//!
//! * Both structs are **synchronous value types** — they hold no threads or
//!   tasks themselves.  They are designed to be called from the `addBlockRunner`
//!   after each block is processed (or from a dedicated ticker task).
//! * Because `dugite-storage` does not depend on `dugite-ledger` or
//!   `dugite-consensus`, interactions with `LedgerSeq` and `ChainFragment` are
//!   carried out through caller-supplied closures.  The node wires these together
//!   at startup.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use rand::Rng;
use tracing::{debug, info, trace, warn};

use crate::chain_db::ChainDB;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// GC delay after a block has been copied to ImmutableDB before it is removed
/// from VolatileDB.
///
/// Matches the Haskell `gcDelay` of 1 minute (TR §chaindb:gc:delay).
/// The delay gives downstream clients (e.g. ChainSync followers that are still
/// reading the block) time to finish before the entry disappears.
pub const GC_DELAY: Duration = Duration::from_secs(60);

/// Slots between two periodic ledger snapshots, in multiples of k: Haskell's `40 * k`
/// (`resolveSnapshotInterval`, `LedgerDB/Snapshots.hs` L645-648, ouroboros-consensus
/// 5.5.0.0). One day on mainnet and preprod (k = 2160), 4.8 hours on preview (k = 432).
///
/// A start replays from the last snapshot that is k blocks deep, so up to this much
/// more than k. Those blocks are only reapplied, not validated, as long as the node
/// copies every block that is more than k deep to the ImmutableDB.
pub const SNAPSHOT_SLOT_INTERVAL_IN_K: u64 = 40;

/// The slot interval for k = 2160. Every other network sets its own with
/// [`SnapshotScheduler::with_slot_interval`].
pub const DEFAULT_SNAPSHOT_SLOT_INTERVAL: u64 = SNAPSHOT_SLOT_INTERVAL_IN_K * 2_160;

/// Hard floor on the wall-clock gap between consecutive snapshots.
///
/// Matches Haskell's `defRateLimit = secondsToDiffTime (10 * 60)` (10 min).
/// Prevents the slot-trigger from firing too frequently if the wall clock
/// somehow runs faster than slot time (e.g., during testnet fast-forward
/// or after a wake-from-suspend slot catch-up).
pub const DEFAULT_SNAPSHOT_RATE_LIMIT: Duration = Duration::from_secs(600);

/// Shortest random delay between a trigger and its snapshot, once the node has been
/// caught up: Haskell's `fiveMinutes` in `mithrilSnapshotPolicyArgs`
/// (`LedgerDB/Snapshots.hs` L670-690, ouroboros-consensus 5.5.0.0).
pub const DEFAULT_SNAPSHOT_JITTER_MIN: Duration = Duration::from_secs(5 * 60);

/// Longest such delay: Haskell's `sixHours`, in the same place. It keeps the work
/// away from the epoch boundary and spreads the writes of the network's nodes.
pub const DEFAULT_SNAPSHOT_JITTER_MAX: Duration = Duration::from_secs(6 * 60 * 60);

/// Minimum wall-clock gap between epoch-boundary snapshots during bulk sync
/// (catch-up mode, issue #747).  Default 30 minutes — 3× the at-tip rate
/// limit — because bulk sync crosses many epoch boundaries per minute and
/// per-epoch I/O at that rate would dominate the apply loop.  Configurable
/// via `LowLevelGenesisOptions.SnapshotMinIntervalBulkSync`.
pub const DEFAULT_SNAPSHOT_BULK_SYNC_RATE_LIMIT: Duration = Duration::from_secs(30 * 60);

// ─────────────────────────────────────────────────────────────────────────────
// GcScheduler
// ─────────────────────────────────────────────────────────────────────────────

/// Deferred garbage-collection scheduler for VolatileDB entries.
///
/// After a block is copied to ImmutableDB it is scheduled here with its slot
/// and hash.  When [`GcScheduler::run_pending`] is called (periodically, e.g.
/// after each block), it removes expired entries from the VolatileDB.
///
/// # EBB invariant (slot < not <=)
///
/// Epoch Boundary Blocks (EBBs, Byron era) share their slot number with the
/// first regular block of the next epoch.  To avoid accidentally removing the
/// EBB while the regular block at the same slot is still live, GC uses a
/// **strict less-than** comparison on slot numbers:
///
/// ```text
/// gc_slot < threshold_slot   (not <=)
/// ```
///
/// This matches the Haskell comment in TR §chaindb:gc:delay:
/// "slot < (not <=) for EBB invariant".
///
/// # Ordering
///
/// The inner `BTreeMap<Instant, (SlotNo, Hash32)>` keeps entries sorted by
/// deadline.  Earliest-deadline entries are processed first, which makes the
/// common case (a steady stream of single-block copies) O(1) per call.
pub struct GcScheduler {
    /// Pending GC entries sorted by their deadline (when they become eligible).
    ///
    /// Key: `Instant` at which the entry becomes eligible for removal.
    /// Value: `(slot, hash)` of the block to remove.
    ///
    /// Multiple blocks may share the same deadline instant if they were
    /// scheduled in the same millisecond.  The BTreeMap key type `Instant`
    /// does not have a stable total order beyond monotonicity on the same
    /// thread, so ties are broken arbitrarily — that is fine here.
    ///
    /// We use `Vec<(SlotNo, Hash32)>` as the value so that multiple blocks
    /// scheduled at the exact same instant can coexist in the map.
    pending: BTreeMap<Instant, Vec<(SlotNo, Hash32)>>,
}

impl GcScheduler {
    /// Create an empty scheduler.
    pub fn new() -> Self {
        Self {
            pending: BTreeMap::new(),
        }
    }

    /// Schedule a block for deferred removal from VolatileDB.
    ///
    /// The block will become eligible for GC after [`GC_DELAY`] (60 seconds).
    /// Callers must invoke [`GcScheduler::run_pending`] periodically to
    /// actually perform the removal.
    ///
    /// # Parameters
    ///
    /// * `slot` — Slot of the block to GC.
    /// * `hash` — Hash of the block to GC.
    /// * `now` — Current instant (injected for testability — in production
    ///   pass `Instant::now()`).
    pub fn schedule(&mut self, slot: SlotNo, hash: Hash32, now: Instant) {
        let deadline = now + GC_DELAY;
        self.pending.entry(deadline).or_default().push((slot, hash));

        trace!(
            slot = slot.0,
            hash = %hash,
            delay_secs = GC_DELAY.as_secs(),
            "GcScheduler: scheduled block for deferred GC"
        );
    }

    /// Process all expired GC entries.
    ///
    /// Removes blocks from the VolatileDB whose GC deadline has passed.  Uses
    /// `slot <` (strict less-than) for the EBB invariant as described in the
    /// struct documentation.
    ///
    /// # Parameters
    ///
    /// * `chain_db` — Mutable reference to ChainDB; expired blocks are removed
    ///   via the VolatileDB `remove_block` path.
    /// * `now` — Current instant (injected for testability).
    ///
    /// # Returns
    ///
    /// Number of blocks removed from VolatileDB.
    pub fn run_pending(&mut self, chain_db: &mut ChainDB, now: Instant) -> usize {
        // Collect all deadline keys that have expired (deadline <= now).
        let expired_keys: Vec<Instant> = self.pending.range(..=now).map(|(&k, _)| k).collect();

        if expired_keys.is_empty() {
            return 0;
        }

        let mut removed = 0;

        for key in expired_keys {
            if let Some(entries) = self.pending.remove(&key) {
                for (slot, hash) in entries {
                    // Strict slot < comparison: do NOT remove blocks whose slot
                    // equals the GC threshold slot.  This preserves EBBs that
                    // share a slot with the first regular block of the next epoch.
                    //
                    // Concretely: we remove the block by hash (exact match), but
                    // when we also prune by slot range we must use slot < (not <=).
                    // Since we track the exact hash here, the hash-based removal is
                    // safe.  The slot-range cleanup in VolatileDB (remove_blocks_up_to_slot)
                    // uses <= internally, so we intentionally do NOT use it here.
                    // Instead we call remove_block(hash) which is always safe.
                    chain_db.remove_volatile_block(&hash);
                    removed += 1;

                    debug!(
                        slot = slot.0,
                        hash = %hash,
                        "GcScheduler: removed block from VolatileDB after GC delay"
                    );
                }
            }
        }

        if removed > 0 {
            debug!(removed, "GcScheduler: GC pass completed");
        }

        removed
    }

    /// Number of blocks currently waiting for their GC deadline.
    pub fn pending_count(&self) -> usize {
        self.pending.values().map(|v| v.len()).sum()
    }

    /// `true` if there are no pending GC entries.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

impl Default for GcScheduler {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SnapshotScheduler
// ─────────────────────────────────────────────────────────────────────────────

/// Decides when to persist the LedgerSeq anchor state to disk.
///
/// Triggers a snapshot when any of the following conditions are met:
///
/// 1. **Epoch boundary** — the current epoch number is greater than the epoch
///    at the last snapshot.
/// 2. **Slot interval** — the chain has reached a multiple of `snapshot_slot_interval`
///    (40k slots) since the last snapshot. Not that many slots after the last one: a
///    snapshot is due at the same slots on all nodes, as in Haskell.
/// 3. **Graceful shutdown** — [`SnapshotScheduler::request_shutdown_snapshot`]
///    forces an immediate snapshot regardless of counters.
///
/// The first two are subject to a rate limit, and wait out a random delay once the
/// node has been caught up ([`SnapshotScheduler::note_caught_up`]). Until then nothing
/// is delayed, as in Haskell (`delaySnapshotsOnceCaughtUp`, `Node.hs` L885-907). Nor is
/// the first snapshot of a run, which Haskell does not have: it is there for a rollback
/// deeper than the ledger states in memory, and restarts are not simultaneous.
///
/// While a delay runs, no other trigger is looked at, as Haskell takes no request
/// while one is being served (`snapshotRequestInFlight`). Haskell delays the WRITE of a
/// state it holds on to; here the snapshot is TAKEN after the delay, of the state the
/// ledger has then. The UTxO store's part of a snapshot is written when it is taken, so
/// a delay after that would not spread it, and nothing has to be kept in memory.
///
/// The actual I/O is performed by a caller-supplied `save_fn` closure.  This
/// keeps `dugite-storage` free of any `dugite-ledger` dependency.
///
/// # Haskell reference
///
/// Mirrors `defaultSnapshotPolicy` in
/// `ouroboros-consensus/src/ouroboros-consensus/Ouroboros/Consensus/Storage/LedgerDB/Snapshots.hs`
/// (L645-690 and L792-866, ouroboros-consensus 5.5.0.0):
///
/// * `sfaInterval`, `40 * k` slots, at offset 0.
/// * `sfaRateLimit`, 10 minutes at least between any two snapshots.
/// * `sfaDelaySnapshotRange`, 5 minutes to 6 hours: the uniform random delay.
///
/// Haskell has no trigger for the epoch boundary. On mainnet, preprod and preview
/// every boundary since Shelley is a multiple of 40k slots, so the two are one there.
pub struct SnapshotScheduler {
    /// A snapshot is due at each multiple of this slot number (Haskell `40 * k`).
    snapshot_slot_interval: u64,
    /// Hard floor on wall-clock duration between consecutive snapshots
    /// (Haskell `defRateLimit = 10 min`).
    rate_limit: Duration,
    /// Minimum wall-clock gap between epoch-boundary snapshots during bulk
    /// sync (catch-up mode).  Defaults to 30 minutes — substantially longer
    /// than the at-tip rate limit (10 min) — because during genesis bulk sync
    /// we cross epoch boundaries rapidly (multiple per minute) and taking a
    /// snapshot at each one wastes significant I/O (bincode walk + prune).
    ///
    /// Issue #747: configurable via `SnapshotMinIntervalBulkSync` in
    /// `LowLevelGenesisOptions`.  Always snapshot on graceful shutdown
    /// regardless of this limit.
    bulk_sync_rate_limit: Duration,
    /// Shortest random delay after a trigger.
    jitter_min: Duration,
    /// Longest random delay after a trigger.
    jitter_max: Duration,
    /// Slot number of the most recently completed snapshot.  `None` until the
    /// first snapshot is taken.
    last_snapshot_slot: Option<SlotNo>,
    /// Wall-clock instant of the most recently completed snapshot.  Used to
    /// enforce the rate limit.
    last_snapshot_time: Option<Instant>,
    /// Epoch number at the time of the last snapshot.
    last_snapshot_epoch: Option<EpochNo>,
    /// When the delay of the snapshot now due is over (uniform random in
    /// `[jitter_min, jitter_max]` after its trigger).  Cleared when the
    /// snapshot is recorded.
    pending_deadline: Option<Instant>,
    /// Whether the node has been caught up since it started. Never goes back to
    /// `false`: a node that falls behind again, for example because it lost its
    /// peers, keeps delaying (`recordGsmState`, `Node/GSM.hs` L593-597).
    has_been_caught_up: bool,
    /// Immediately take a snapshot on the next call regardless of counters.
    shutdown_requested: bool,
    /// Total number of snapshots taken.
    snapshots_taken: u64,
    /// When `true`, only fire snapshots at epoch boundaries (or on shutdown);
    /// the slot-interval trigger is suppressed.  Toggle via
    /// [`Self::set_catchup_mode`] based on the at-tip detector.
    catchup_mode: bool,
    /// Diagnostic — what kind of trigger caused the most-recent decision to
    /// return `true`.  Used by [`Self::last_decision_reason`] for logging.
    last_decision: LastDecision,
}

impl SnapshotScheduler {
    /// Create a new scheduler with the slot interval for k = 2160.
    pub fn new() -> Self {
        Self::with_slot_interval(DEFAULT_SNAPSHOT_SLOT_INTERVAL)
    }

    /// Create a new scheduler with a custom slot interval.
    ///
    /// The node passes [`SNAPSHOT_SLOT_INTERVAL_IN_K`] times k.  All other policy
    /// parameters (rate limit, delay) use the Haskell defaults.
    pub fn with_slot_interval(snapshot_slot_interval: u64) -> Self {
        Self {
            // Haskell's is not zero by its type.
            snapshot_slot_interval: snapshot_slot_interval.max(1),
            rate_limit: DEFAULT_SNAPSHOT_RATE_LIMIT,
            bulk_sync_rate_limit: DEFAULT_SNAPSHOT_BULK_SYNC_RATE_LIMIT,
            jitter_min: DEFAULT_SNAPSHOT_JITTER_MIN,
            jitter_max: DEFAULT_SNAPSHOT_JITTER_MAX,
            last_snapshot_slot: None,
            last_snapshot_time: None,
            last_snapshot_epoch: None,
            pending_deadline: None,
            has_been_caught_up: false,
            shutdown_requested: false,
            snapshots_taken: 0,
            catchup_mode: false,
            last_decision: LastDecision::None,
        }
    }

    /// Override the bulk-sync snapshot rate limit.
    ///
    /// Callers can set a longer minimum interval for epoch-boundary snapshots
    /// during catch-up (genesis bulk sync).  The default is 30 minutes
    /// (`DEFAULT_SNAPSHOT_BULK_SYNC_RATE_LIMIT`).  Configurable via
    /// `LowLevelGenesisOptions.SnapshotMinIntervalBulkSync`.
    pub fn set_bulk_sync_rate_limit(&mut self, limit: Duration) {
        self.bulk_sync_rate_limit = limit;
    }

    /// Override the rate-limit / jitter window — primarily for tests that need
    /// deterministic firing without waiting 5+ minutes of real time.
    ///
    /// Also sets `bulk_sync_rate_limit = rate_limit` so that tests using
    /// catch-up mode do not need a separate call.
    #[doc(hidden)]
    pub fn with_test_timing(
        mut self,
        rate_limit: Duration,
        jitter_min: Duration,
        jitter_max: Duration,
    ) -> Self {
        self.rate_limit = rate_limit;
        // Mirror into bulk_sync_rate_limit so test schedulers fire deterministically
        // in both normal and catch-up mode without separate set_bulk_sync_rate_limit calls.
        self.bulk_sync_rate_limit = rate_limit;
        self.jitter_min = jitter_min;
        self.jitter_max = jitter_max;
        self
    }

    /// Enable or disable catch-up mode.
    ///
    /// In catch-up mode the slot-interval snapshot trigger is suppressed;
    /// only epoch-boundary and shutdown triggers fire.  See
    /// [`Self::catchup_mode`] for rationale.  Returns `true` if the mode
    /// changed (caller may want to log the transition).
    pub fn set_catchup_mode(&mut self, catchup: bool) -> bool {
        let changed = self.catchup_mode != catchup;
        self.catchup_mode = catchup;
        changed
    }

    /// The node is caught up: from now on, snapshots wait out a random delay.
    pub fn note_caught_up(&mut self) {
        self.has_been_caught_up = true;
    }

    /// Whether [`Self::note_caught_up`] has been called.
    pub fn has_been_caught_up(&self) -> bool {
        self.has_been_caught_up
    }

    /// Whether the scheduler is currently in catch-up mode.
    pub fn is_catchup_mode(&self) -> bool {
        self.catchup_mode
    }

    /// Slot interval between snapshot triggers.
    pub fn snapshot_slot_interval(&self) -> u64 {
        self.snapshot_slot_interval
    }

    /// One-shot combined check + save.
    ///
    /// Most callers should use the split API
    /// ([`Self::maybe_snapshot_check`] + [`Self::record_snapshot_taken`]) so
    /// the borrow on the scheduler can be released across an async save call.
    /// This convenience form is kept for test use and small synchronous
    /// callers.
    pub fn maybe_snapshot(
        &mut self,
        current_epoch: EpochNo,
        current_slot: SlotNo,
        block_no: BlockNo,
        save_fn: &mut dyn FnMut() -> Result<(), String>,
    ) -> bool {
        if !self.maybe_snapshot_check_at(current_epoch, current_slot, Instant::now()) {
            return false;
        }
        let reason = self.last_decision_reason();
        info!(
            reason,
            block_no = block_no.0,
            epoch = current_epoch.0,
            slot = current_slot.0,
            "SnapshotScheduler: saving ledger anchor snapshot"
        );
        match save_fn() {
            Ok(()) => {
                self.record_snapshot_taken_at(current_epoch, current_slot, Instant::now());
                debug!(
                    snapshots_taken = self.snapshots_taken,
                    "SnapshotScheduler: snapshot saved successfully"
                );
                true
            }
            Err(e) => {
                warn!(
                    error = %e,
                    block_no = block_no.0,
                    "SnapshotScheduler: snapshot save failed"
                );
                false
            }
        }
    }

    /// Check whether a snapshot *should* be taken at the current slot without
    /// actually triggering the save.
    ///
    /// This is the production entry point.  Returns `true` when:
    ///
    /// 1. `shutdown_requested` is set, or
    /// 2. the current epoch is greater than the last-snapshot epoch (and the
    ///    rate limit has elapsed), or
    /// 3. there is a multiple of `snapshot_slot_interval` after the slot of the last
    ///    snapshot and up to the current one, and the rate limit has elapsed.
    ///
    /// Once the node has been caught up, 2 and 3 only set a deadline (uniform
    /// random in `[jitter_min, jitter_max]` from "now"), and calls return
    /// `false` until it has passed.  After firing, callers MUST call
    /// [`Self::record_snapshot_taken`] to clear the pending state and arm the
    /// next interval; without it, the next call fires again.
    ///
    /// `block_no` is logged for diagnostics; the firing decision is purely
    /// slot- and clock-based.
    pub fn maybe_snapshot_check(&mut self, current_epoch: EpochNo, current_slot: SlotNo) -> bool {
        self.maybe_snapshot_check_at(current_epoch, current_slot, Instant::now())
    }

    /// Internal: same as [`Self::maybe_snapshot_check`] but accepts an
    /// injected `Instant` for deterministic unit testing of the rate
    /// limit and the delay.
    pub fn maybe_snapshot_check_at(
        &mut self,
        current_epoch: EpochNo,
        current_slot: SlotNo,
        now: Instant,
    ) -> bool {
        self.check_with(current_epoch, current_slot, now, random_delay)
    }

    /// [`Self::maybe_snapshot_check_at`] with the source of the delay: `draw` gets the
    /// shortest and the longest one.
    fn check_with(
        &mut self,
        current_epoch: EpochNo,
        current_slot: SlotNo,
        now: Instant,
        draw: impl FnOnce(Duration, Duration) -> Duration,
    ) -> bool {
        // 1. Shutdown — always fires immediately, no rate limit / jitter.
        if self.shutdown_requested {
            self.last_decision = LastDecision::Shutdown;
            return true;
        }

        // A snapshot is due and waits for its deadline: it was judged when it was
        // triggered, and nothing else is until it is taken.
        if let Some(deadline) = self.pending_deadline {
            return now >= deadline;
        }

        // Rate limit must be satisfied before any slot or epoch trigger can
        // fire (matches Haskell `sfaRateLimit`).  Skip rate-limit on first
        // snapshot.
        //
        // Issue #747: during catch-up (genesis bulk sync), apply a LONGER
        // rate limit (`bulk_sync_rate_limit`, default 30 min) so epoch-boundary
        // snapshots do not fire at every epoch crossing — bulk sync may cross
        // many epochs per minute, and taking a snapshot at each one wastes
        // significant I/O (bincode walk + prune).
        let effective_rate_limit = if self.catchup_mode {
            self.bulk_sync_rate_limit
        } else {
            self.rate_limit
        };
        let rate_limit_ok = self
            .last_snapshot_time
            .map(|t| now.saturating_duration_since(t) >= effective_rate_limit)
            .unwrap_or(true);
        if !rate_limit_ok {
            return false;
        }

        // `shouldTakeSnapshot`: `candidateSlot < n * interval <= nextSlot`.
        let multiples_up_to = |slot: SlotNo| slot.0 / self.snapshot_slot_interval;
        let at_a_multiple = self
            .last_snapshot_slot
            .is_some_and(|last| multiples_up_to(last) < multiples_up_to(current_slot));
        let decision = match self.last_snapshot_epoch {
            // The first snapshot of a run is not delayed.
            None => {
                self.last_decision = LastDecision::EpochBoundary;
                return true;
            }
            Some(last) if current_epoch > last => LastDecision::EpochBoundary,
            // Suppressed in catch-up mode.
            Some(_) if !self.catchup_mode && at_a_multiple => LastDecision::SlotInterval,
            Some(_) => return false,
        };
        self.last_decision = decision;

        let delay = if self.has_been_caught_up {
            draw(self.jitter_min, self.jitter_max)
        } else {
            Duration::ZERO
        };
        if delay.is_zero() {
            return true;
        }
        self.pending_deadline = Some(now + delay);
        info!(
            epoch = current_epoch.0,
            slot = current_slot.0,
            reason = self.last_decision_reason(),
            delay_secs = delay.as_secs(),
            "A ledger snapshot is due, and is taken after a random delay"
        );
        false
    }

    /// String describing the most recent firing decision (for logging).
    fn last_decision_reason(&self) -> &'static str {
        match self.last_decision {
            LastDecision::Shutdown => "graceful shutdown",
            LastDecision::EpochBoundary => "epoch boundary",
            LastDecision::SlotInterval => "slot interval",
            LastDecision::None => "unknown",
        }
    }

    /// Record that a snapshot was successfully taken.
    ///
    /// Resets the slot/time/epoch anchors and clears the pending-deadline
    /// state.  Pair with a prior [`Self::maybe_snapshot_check`] that returned
    /// `true`.
    pub fn record_snapshot_taken(&mut self, current_epoch: EpochNo, current_slot: SlotNo) {
        self.record_snapshot_taken_at(current_epoch, current_slot, Instant::now());
    }

    /// Internal: same as [`Self::record_snapshot_taken`] with an injected
    /// `Instant` for deterministic unit testing.
    pub fn record_snapshot_taken_at(
        &mut self,
        current_epoch: EpochNo,
        current_slot: SlotNo,
        now: Instant,
    ) {
        self.last_snapshot_slot = Some(current_slot);
        self.last_snapshot_time = Some(now);
        self.last_snapshot_epoch = Some(current_epoch);
        self.pending_deadline = None;
        self.shutdown_requested = false;
        self.snapshots_taken += 1;
        debug!(
            snapshots_taken = self.snapshots_taken,
            epoch = current_epoch.0,
            slot = current_slot.0,
            "SnapshotScheduler: snapshot recorded"
        );
    }

    /// Force a snapshot on the next check call regardless of counters.
    /// Call this when initiating a graceful shutdown.
    pub fn request_shutdown_snapshot(&mut self) {
        self.shutdown_requested = true;
    }

    /// Number of snapshots taken so far.
    pub fn snapshots_taken(&self) -> u64 {
        self.snapshots_taken
    }

    /// Slot of the most recently completed snapshot, if any.
    pub fn last_snapshot_slot(&self) -> Option<SlotNo> {
        self.last_snapshot_slot
    }

    /// `true` while the scheduler is holding a deferred-fire deadline armed
    /// (i.e. the slot trigger fired but the jitter delay has not yet
    /// elapsed).
    pub fn has_pending_deadline(&self) -> bool {
        self.pending_deadline.is_some()
    }
}

/// A uniform random duration in `[min, max]` (Haskell's `mkRandomSnapshotDelay`).
fn random_delay(min: Duration, max: Duration) -> Duration {
    let span_micros = max.saturating_sub(min).as_micros().min(u64::MAX as u128) as u64;
    min + Duration::from_micros(rand::rng().random_range(0..=span_micros))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastDecision {
    None,
    Shutdown,
    EpochBoundary,
    SlotInterval,
}

impl Default for SnapshotScheduler {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain_db::{ChainDB, DEFAULT_SECURITY_PARAM_K};
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
    use tempfile::TempDir;

    // ── helpers ──────────────────────────────────────────────────────────────

    /// A minimal fake block CBOR (1 byte) for tests that only care about
    /// storage plumbing, not block validity.
    fn fake_cbor() -> Vec<u8> {
        vec![0x80] // CBOR empty array
    }

    fn make_hash(n: u8) -> Hash32 {
        let mut bytes = [0u8; 32];
        bytes[31] = n;
        Hash32::from_bytes(bytes)
    }

    fn open_chain_db(dir: &TempDir) -> ChainDB {
        ChainDB::open(dir.path()).expect("open ChainDB")
    }

    /// Populate `db` with `count` sequential blocks starting at block_no 1,
    /// slot 1.  Returns the list of (slot, hash, block_no) in order.
    fn populate_volatile(db: &mut ChainDB, count: usize) -> Vec<(SlotNo, Hash32, BlockNo)> {
        let mut prev = make_hash(0); // genesis prev hash
        let mut entries = Vec::with_capacity(count);
        for i in 1..=(count as u64) {
            let hash = make_hash(i as u8);
            let slot = SlotNo(i);
            let block_no = BlockNo(i);
            db.add_block(hash, slot, block_no, prev, fake_cbor())
                .expect("add_block");
            entries.push((slot, hash, block_no));
            prev = hash;
        }
        entries
    }

    // ── GcScheduler ──────────────────────────────────────────────────────────

    /// Test that scheduled blocks are NOT removed before the GC delay elapses.
    #[test]
    fn gc_scheduler_respects_delay() {
        let dir = TempDir::new().unwrap();
        let mut db = open_chain_db(&dir);
        let blocks = populate_volatile(&mut db, 2);

        let mut scheduler = GcScheduler::new();
        let t0 = Instant::now();

        // Schedule the first block for GC.
        let (slot, hash, _) = blocks[0];
        scheduler.schedule(slot, hash, t0);

        assert_eq!(scheduler.pending_count(), 1);

        // Run GC immediately — the block should still be in VolatileDB.
        // We simulate "just after scheduling" by passing t0 (before deadline).
        let removed = scheduler.run_pending(&mut db, t0);
        assert_eq!(removed, 0, "nothing should be GC'd before the delay");

        // Verify block is still present.
        assert!(
            db.has_block(&hash),
            "block must still be in ChainDB before GC delay"
        );
    }

    /// Test that blocks ARE removed after the GC delay.
    #[test]
    fn gc_scheduler_removes_after_delay() {
        let dir = TempDir::new().unwrap();
        let mut db = open_chain_db(&dir);

        // Add a block to VolatileDB.
        let hash = make_hash(1);
        let slot = SlotNo(1);
        let block_no = BlockNo(1);
        let prev = make_hash(0);
        db.add_block(hash, slot, block_no, prev, fake_cbor())
            .unwrap();

        let mut scheduler = GcScheduler::new();

        // Schedule with a deadline 61 seconds in the past — already expired.
        let past = Instant::now() - Duration::from_secs(61);
        scheduler.schedule(slot, hash, past);

        assert_eq!(scheduler.pending_count(), 1);

        // Run GC at "now" — the entry should be eligible.
        let removed = scheduler.run_pending(&mut db, Instant::now());
        assert_eq!(removed, 1, "one block should have been GC'd");
        assert_eq!(
            scheduler.pending_count(),
            0,
            "scheduler should be empty after GC"
        );
    }

    /// Test that multiple blocks can be scheduled and GC'd independently.
    #[test]
    fn gc_scheduler_handles_multiple_entries() {
        let dir = TempDir::new().unwrap();
        let mut db = open_chain_db(&dir);

        let past = Instant::now() - Duration::from_secs(61);
        let future = Instant::now() + Duration::from_secs(30);

        // Two blocks with past deadline (should be GC'd).
        let h1 = make_hash(1);
        let h2 = make_hash(2);
        // One block with future deadline (should NOT be GC'd yet).
        let h3 = make_hash(3);

        let prev = make_hash(0);
        db.add_block(h1, SlotNo(1), BlockNo(1), prev, fake_cbor())
            .unwrap();
        db.add_block(h2, SlotNo(2), BlockNo(2), h1, fake_cbor())
            .unwrap();
        db.add_block(h3, SlotNo(3), BlockNo(3), h2, fake_cbor())
            .unwrap();

        let mut scheduler = GcScheduler::new();
        scheduler.schedule(SlotNo(1), h1, past);
        scheduler.schedule(SlotNo(2), h2, past);
        scheduler.schedule(SlotNo(3), h3, future);

        assert_eq!(scheduler.pending_count(), 3);

        let removed = scheduler.run_pending(&mut db, Instant::now());
        assert_eq!(removed, 2, "two expired blocks should be GC'd");
        assert_eq!(scheduler.pending_count(), 1, "one pending entry remains");
    }

    // ── SnapshotScheduler (slot-based + jitter, #701) ───────────────────────

    /// Helper — build a scheduler with deterministic timing for tests:
    /// no rate limit and no delay, so a trigger fires on the call that meets it.
    fn test_scheduler(slot_interval: u64) -> SnapshotScheduler {
        SnapshotScheduler::with_slot_interval(slot_interval).with_test_timing(
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
        )
    }

    /// First call always fires (epoch-boundary semantics: no last snapshot).
    #[test]
    fn snapshot_scheduler_first_call_fires_via_epoch_boundary() {
        let mut sched = test_scheduler(100);
        let t0 = Instant::now();
        let mut snapshots = 0usize;
        let fired = sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t0);
        assert!(fired, "first call always fires");
        if fired {
            sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);
            snapshots += 1;
        }
        assert_eq!(snapshots, 1);
        assert_eq!(sched.snapshots_taken(), 1);
        assert_eq!(sched.last_snapshot_slot(), Some(SlotNo(1)));
    }

    /// The slot trigger fires at the first block at or after each multiple of the
    /// interval, at once while the node has not been caught up.
    #[test]
    fn snapshot_scheduler_slot_trigger_fires_at_interval() {
        let mut sched = test_scheduler(100);
        let t0 = Instant::now();

        // First snapshot at slot 1.
        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t0));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);

        // Before the multiple: no fire, no pending deadline.
        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(99), t0));
        assert!(!sched.has_pending_deadline());

        // The block is in the slot of the multiple.
        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(100), t0));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(100), t0);
        assert!(!sched.has_pending_deadline());

        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(199), t0));
        // No block has slot 200.
        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(230), t0));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(230), t0);
        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(299), t0));
    }

    /// On nodes that were started at different times a snapshot is due at the same
    /// slots: the interval does not count from the last snapshot.
    #[test]
    fn a_snapshot_is_due_at_the_same_slots_on_all_nodes() {
        let taken = |first: u64| -> Vec<u64> {
            let mut sched = test_scheduler(100);
            let now = Instant::now();
            let mut taken = Vec::new();
            for slot in first..=350 {
                if sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(slot), now) {
                    sched.record_snapshot_taken_at(EpochNo(0), SlotNo(slot), now);
                    taken.push(slot);
                }
            }
            // Without the first one of the run.
            taken.split_off(1)
        };
        for first in [1, 37, 99] {
            assert_eq!(taken(first), [100, 200, 300], "started at slot {first}");
        }
    }

    /// Epoch boundary fires regardless of slot delta.
    #[test]
    fn snapshot_scheduler_epoch_boundary_supersedes_slot_interval() {
        let mut sched = test_scheduler(10_000);
        let t0 = Instant::now();

        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t0));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);

        // Stay in epoch 0, slot delta 5 — no fire (interval is 10k).
        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(6), t0));

        // Bump to epoch 1 — fires via epoch boundary even though slot delta < interval.
        assert!(sched.maybe_snapshot_check_at(EpochNo(1), SlotNo(6), t0));
    }

    /// Catch-up mode suppresses the slot-interval trigger but preserves the
    /// epoch-boundary trigger and the shutdown trigger.
    #[test]
    fn snapshot_scheduler_catchup_mode_suppresses_slot_interval() {
        let mut sched = test_scheduler(100);
        let t0 = Instant::now();
        assert!(sched.set_catchup_mode(true));
        assert!(sched.is_catchup_mode());
        assert!(!sched.set_catchup_mode(true));

        // First call: epoch-boundary still fires.
        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t0));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);

        // Even far past the slot interval, no fire in catch-up mode.
        for s in [200u64, 500, 1000, 5000] {
            assert!(
                !sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(s), t0),
                "slot {s}: slot trigger must be suppressed in catch-up mode"
            );
        }

        // Epoch boundary still fires.
        assert!(sched.maybe_snapshot_check_at(EpochNo(1), SlotNo(10_000), t0));
    }

    /// Shutdown trigger fires regardless of any other constraint.
    #[test]
    fn snapshot_scheduler_shutdown_forces_snapshot() {
        let mut sched = test_scheduler(10_000);
        let t0 = Instant::now();
        sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t0);
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);

        // No trigger before shutdown.
        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(2), t0));

        // Request shutdown — next call fires.
        sched.request_shutdown_snapshot();
        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(3), t0));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(3), t0);

        // After record, shutdown flag is cleared and no immediate re-fire.
        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(4), t0));
    }

    /// snapshots_taken counter increments correctly.
    #[test]
    fn snapshot_scheduler_counts_snapshots() {
        let mut sched = test_scheduler(100);
        let t0 = Instant::now();
        assert_eq!(sched.snapshots_taken(), 0);

        // First snapshot via epoch boundary.
        sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t0);
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);
        assert_eq!(sched.snapshots_taken(), 1);

        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(101), t0));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(101), t0);
        assert_eq!(sched.snapshots_taken(), 2);
    }

    /// Once the node has been caught up, the slot trigger arms a pending
    /// deadline and the check returns false until the deadline elapses.
    #[test]
    fn snapshot_scheduler_slot_trigger_jitter_deferral() {
        let mut sched = SnapshotScheduler::with_slot_interval(100).with_test_timing(
            Duration::ZERO,
            Duration::from_millis(100),
            Duration::from_millis(100),
        );
        sched.note_caught_up();
        let t0 = Instant::now();

        // First snapshot at slot 1 (no deferral for the first one of a run).
        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t0));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);

        // Slot 101 crosses the interval — the first check should ARM a
        // deferred deadline but NOT fire.
        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(101), t0));
        assert!(
            sched.has_pending_deadline(),
            "slot trigger should arm a pending deadline"
        );

        // Same slot, same `now` — deadline still in the future.
        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(101), t0));

        // 100 ms later — deadline elapsed, fires.
        let t1 = t0 + Duration::from_millis(101);
        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(101), t1));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(101), t1);
        assert!(!sched.has_pending_deadline());
    }

    /// Rate limit — even when the slot interval has fired, the wall-clock
    /// gap to the last snapshot must be at least `rate_limit`.
    #[test]
    fn snapshot_scheduler_respects_rate_limit() {
        let mut sched = SnapshotScheduler::with_slot_interval(100).with_test_timing(
            Duration::from_millis(500), // rate limit
            Duration::ZERO,
            Duration::ZERO,
        );
        let t0 = Instant::now();
        sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t0);
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);

        // Slot interval crossed, but only 100 ms after last snapshot — rate
        // limit not satisfied.
        let t1 = t0 + Duration::from_millis(100);
        assert!(!sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(101), t1));

        // 600 ms after last snapshot — rate limit satisfied, fires.
        let t2 = t0 + Duration::from_millis(600);
        assert!(sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(101), t2));
    }

    /// The scheduler with production timing after the first snapshot of a run, at
    /// slot 1 of epoch 0, taken at the returned time.
    fn after_the_first_snapshot(caught_up: bool) -> (SnapshotScheduler, Instant) {
        let mut sched = SnapshotScheduler::new();
        if caught_up {
            sched.note_caught_up();
        }
        let t0 = Instant::now();
        let no_draw =
            |_: Duration, _: Duration| -> Duration { panic!("the first snapshot has no delay") };
        assert!(sched.check_with(EpochNo(0), SlotNo(1), t0, no_draw));
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(1), t0);
        (sched, t0)
    }

    /// `delaySnapshotsOnceCaughtUp`: both triggers wait out the delay that was drawn,
    /// and no other trigger is looked at meanwhile, or draws again.
    #[test]
    fn a_caught_up_node_takes_a_snapshot_after_the_delay_drawn() {
        let delay = Duration::from_secs(3 * 60 * 60);
        // An epoch boundary, then the slot interval.
        for (epoch, slot) in [(1, 100), (0, 86_400)] {
            let (mut sched, t0) = after_the_first_snapshot(true);
            let due = t0 + Duration::from_secs(20 * 60);
            let mut range = None;
            assert!(
                !sched.check_with(EpochNo(epoch), SlotNo(slot), due, |min, max| {
                    range = Some((min, max));
                    delay
                })
            );
            assert_eq!(
                range,
                Some((Duration::from_secs(300), Duration::from_secs(21_600)))
            );
            let no_draw = |_: Duration, _: Duration| -> Duration { panic!("a second draw") };
            let just_before = due + delay - Duration::from_millis(1);
            assert!(!sched.check_with(EpochNo(2), SlotNo(90_000), just_before, no_draw));
            // Behind again: the delay that runs is kept.
            sched.set_catchup_mode(true);
            assert!(sched.check_with(EpochNo(2), SlotNo(90_001), due + delay, no_draw));
            // The worker was busy: nothing was recorded, and the next block asks again.
            assert!(sched.check_with(EpochNo(2), SlotNo(90_002), due + delay, no_draw));
            sched.record_snapshot_taken_at(EpochNo(2), SlotNo(90_002), due + delay);
            assert!(!sched.has_pending_deadline());
            assert!(!sched.check_with(EpochNo(2), SlotNo(90_003), due + delay, no_draw));
        }
    }

    /// A node that syncs writes at once, and a node that has fallen behind still delays.
    #[test]
    fn only_a_node_that_has_been_caught_up_delays() {
        let hour = Duration::from_secs(60 * 60);
        let (mut syncing, t0) = after_the_first_snapshot(false);
        syncing.set_catchup_mode(true);
        let no_draw = |_: Duration, _: Duration| -> Duration { panic!("a delay while syncing") };
        assert!(syncing.check_with(EpochNo(1), SlotNo(100), t0 + hour, no_draw));

        let (mut behind, t0) = after_the_first_snapshot(true);
        behind.set_catchup_mode(true);
        assert!(!behind.check_with(EpochNo(1), SlotNo(100), t0 + hour, |_, _| hour));
        assert!(behind.has_pending_deadline());
    }

    /// The snapshot of a clean stop does not wait for a delay that is running.
    #[test]
    fn a_stop_does_not_wait_for_the_delay() {
        let (mut sched, t0) = after_the_first_snapshot(true);
        let due = t0 + Duration::from_secs(20 * 60);
        assert!(!sched.check_with(EpochNo(1), SlotNo(100), due, |_, max| max));
        sched.request_shutdown_snapshot();
        assert!(sched.maybe_snapshot_check_at(EpochNo(1), SlotNo(100), due));
    }

    /// The delay drawn in production is in the range, ends included, and varies.
    #[test]
    fn the_random_delay_is_in_the_range() {
        let (min, max) = (DEFAULT_SNAPSHOT_JITTER_MIN, DEFAULT_SNAPSHOT_JITTER_MAX);
        let drawn: Vec<_> = (0..100).map(|_| random_delay(min, max)).collect();
        assert!(drawn.iter().all(|d| (min..=max).contains(d)));
        assert!(drawn.iter().any(|d| *d != drawn[0]));
        assert_eq!(random_delay(min, min), min);
    }

    /// Constants — Haskell parity check.  These values are load-bearing for
    /// production behaviour and must not regress silently.  See
    /// `defaultSnapshotPolicy` in
    /// `ouroboros-consensus/src/.../Snapshots.hs`.
    #[test]
    fn snapshot_scheduler_haskell_defaults_pinned() {
        assert_eq!(
            DEFAULT_SNAPSHOT_SLOT_INTERVAL, 86_400,
            "resolveSnapshotInterval: 40 * k with k = 2160"
        );
        assert_eq!(
            DEFAULT_SNAPSHOT_RATE_LIMIT,
            Duration::from_secs(600),
            "defRateLimit = 10 min"
        );
        assert_eq!(
            DEFAULT_SNAPSHOT_JITTER_MIN,
            Duration::from_secs(5 * 60),
            "fiveMinutes"
        );
        assert_eq!(
            DEFAULT_SNAPSHOT_JITTER_MAX,
            Duration::from_secs(6 * 60 * 60),
            "sixHours"
        );
    }

    /// Sanity: configured slot interval is exposed via the accessor.
    #[test]
    fn snapshot_scheduler_slot_interval_accessor() {
        let sched = SnapshotScheduler::with_slot_interval(17_280);
        assert_eq!(sched.snapshot_slot_interval(), 17_280);
        let sched = SnapshotScheduler::new();
        assert_eq!(
            sched.snapshot_slot_interval(),
            DEFAULT_SNAPSHOT_SLOT_INTERVAL
        );
    }

    /// Test that GcScheduler::pending_count returns correct values.
    #[test]
    fn gc_scheduler_pending_count() {
        let mut sched = GcScheduler::new();
        assert_eq!(sched.pending_count(), 0);
        assert!(sched.is_empty());

        let t = Instant::now();
        sched.schedule(SlotNo(1), make_hash(1), t);
        assert_eq!(sched.pending_count(), 1);
        assert!(!sched.is_empty());

        sched.schedule(SlotNo(2), make_hash(2), t);
        assert_eq!(sched.pending_count(), 2);
    }

    /// Confirm the full production security parameter is accessible.
    #[test]
    fn security_param_k_is_correct() {
        // mainnet k = 2160
        assert_eq!(DEFAULT_SECURITY_PARAM_K, 2160);
    }

    // ─── Fix 4 (#747): bulk-sync snapshot rate-limit tests ───────────────────

    /// During catch-up mode, an epoch boundary that occurs within the
    /// bulk_sync_rate_limit window must be suppressed.
    ///
    /// Without Fix 4 the regular rate_limit (10 min) was used in catchup_mode,
    /// allowing epoch-boundary snapshots as frequently as every 10 min even
    /// during genesis bulk sync.  Fix 4 raises the floor to 30 min.
    #[test]
    fn bulk_sync_epoch_boundary_suppressed_within_rate_limit() {
        let mut sched = SnapshotScheduler::with_slot_interval(17_280).with_test_timing(
            Duration::from_secs(0),
            Duration::from_secs(0),
            Duration::from_secs(0),
        );
        sched.set_bulk_sync_rate_limit(Duration::from_secs(1800)); // 30 min
        sched.set_catchup_mode(true);

        let t0 = Instant::now();
        // First snapshot fires immediately (no last_snapshot_time).
        let fires = sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(100), t0);
        assert!(
            fires,
            "first snapshot must fire immediately even in catchup_mode"
        );
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(100), t0);

        // Cross epoch boundary 11 minutes later — within the 30-min bulk limit.
        let t1 = t0 + Duration::from_secs(11 * 60);
        let fires2 = sched.maybe_snapshot_check_at(EpochNo(1), SlotNo(1000), t1);
        assert!(
            !fires2,
            "epoch boundary at +11min must be suppressed by 30-min bulk_sync_rate_limit"
        );
    }

    /// An epoch boundary that occurs after the bulk_sync_rate_limit has elapsed
    /// MUST fire (otherwise we'd never snapshot during long bulk syncs).
    #[test]
    fn bulk_sync_epoch_boundary_fires_after_bulk_rate_limit() {
        let mut sched = SnapshotScheduler::with_slot_interval(17_280).with_test_timing(
            Duration::from_secs(0),
            Duration::from_secs(0),
            Duration::from_secs(0),
        );
        sched.set_bulk_sync_rate_limit(Duration::from_secs(1800));
        sched.set_catchup_mode(true);

        let t0 = Instant::now();
        // First snapshot.
        sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(0), t0);
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(0), t0);

        // Cross epoch boundary 31 minutes later — beyond the 30-min limit.
        let t1 = t0 + Duration::from_secs(31 * 60);
        let fires = sched.maybe_snapshot_check_at(EpochNo(1), SlotNo(1000), t1);
        assert!(
            fires,
            "epoch boundary at +31min must fire after 30-min bulk_sync_rate_limit expires"
        );
    }

    /// In normal (at-tip) mode the regular rate_limit (10 min) must still apply,
    /// not the bulk_sync_rate_limit.
    #[test]
    fn at_tip_mode_uses_normal_rate_limit_not_bulk() {
        let mut sched = SnapshotScheduler::with_slot_interval(17_280).with_test_timing(
            Duration::from_secs(0),
            Duration::from_secs(0),
            Duration::from_secs(0),
        );
        sched.set_bulk_sync_rate_limit(Duration::from_secs(1800)); // 30 min
                                                                   // Explicitly not in catchup_mode.
        sched.set_catchup_mode(false);

        let t0 = Instant::now();
        sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(0), t0);
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(0), t0);

        // Cross epoch boundary 11 minutes later — within 30-min bulk limit
        // but beyond the 10-min normal rate limit.
        // NOTE: with_test_timing sets rate_limit=0, so we need to test the
        // default rate_limit path explicitly by NOT using with_test_timing.
        let mut sched2 = SnapshotScheduler::with_slot_interval(17_280);
        sched2.set_bulk_sync_rate_limit(Duration::from_secs(1800));
        sched2.set_catchup_mode(false);

        let t0 = Instant::now();
        // First snapshot fires.
        sched2.maybe_snapshot_check_at(EpochNo(0), SlotNo(0), t0);
        sched2.record_snapshot_taken_at(EpochNo(0), SlotNo(0), t0);

        // Cross epoch boundary 11 minutes later — beyond the 10-min normal limit.
        let t1 = t0 + Duration::from_secs(11 * 60);
        let fires = sched2.maybe_snapshot_check_at(EpochNo(1), SlotNo(1000), t1);
        assert!(
            fires,
            "at-tip epoch boundary at +11min must fire (10-min normal rate limit, not 30-min bulk)"
        );
    }

    /// Shutdown requests must always fire regardless of bulk_sync_rate_limit.
    #[test]
    fn shutdown_fires_regardless_of_bulk_rate_limit() {
        let mut sched = SnapshotScheduler::with_slot_interval(17_280).with_test_timing(
            Duration::from_secs(0),
            Duration::from_secs(0),
            Duration::from_secs(0),
        );
        sched.set_bulk_sync_rate_limit(Duration::from_secs(1800));
        sched.set_catchup_mode(true);

        let t0 = Instant::now();
        sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(0), t0);
        sched.record_snapshot_taken_at(EpochNo(0), SlotNo(0), t0);

        // Fire shutdown just 1 second later — well within bulk limit.
        sched.request_shutdown_snapshot();
        let t1 = t0 + Duration::from_secs(1);
        let fires = sched.maybe_snapshot_check_at(EpochNo(0), SlotNo(1), t1);
        assert!(
            fires,
            "shutdown must always fire regardless of bulk_sync_rate_limit"
        );
    }
}
