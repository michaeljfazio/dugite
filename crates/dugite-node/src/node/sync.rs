//! Block sync loop, forward-block processing, rollback handling, and ledger replay.
//!
//! This module contains the core pipelined ChainSync state machine that drives
//! block ingestion from upstream peers, as well as the ledger replay path used
//! after a Mithril snapshot import.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::{watch, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::connection_lifecycle::{CandidateChainState, PendingHeader};
use dugite_ledger::BlockValidationMode;
use dugite_network::codec::Point as CodecPoint;
use dugite_network::protocol::chainsync::{
    decode_message as cs_decode, encode_message as cs_encode, ChainSyncMessage,
};
use dugite_network::MuxChannel;
use dugite_network::RollbackAnnouncement;
use dugite_primitives::block::Point;

use super::Node;

#[cfg(test)]
tokio::task_local! {
    /// A test's `DUGITE_REPLAY_LIMIT`, scoped to the task that replays.
    pub(crate) static REPLAY_LIMIT_FOR_TEST: u64;
    /// Called for every block of a startup replay, with the source of the block.
    pub(crate) static REPLAY_STEP_FOR_TEST: std::sync::Arc<dyn Fn(&'static str) + Send + Sync>;
}

// ─── Genesis block validation (free function, used by tests) ─────────────────

/// Validate genesis blocks against expected hashes from the configuration.
///
/// When syncing from genesis (Origin), the first blocks received are the genesis
/// blocks for the chain. For Byron-era networks (mainnet, preprod), the first
/// block is a Byron Epoch Boundary Block (EBB) whose hash must match the
/// expected Byron genesis hash. For networks that start directly in the Shelley
/// era (preview), the first block's prev_hash should match the expected Shelley
/// genesis hash.
///
/// This validation is crucial to ensure we are syncing the correct chain and
/// not connecting to a peer serving a different network's blocks.
#[allow(dead_code)] // retained for networking rewrite; also used in tests
pub fn validate_genesis_blocks(
    blocks: &[dugite_primitives::block::Block],
    expected_byron_hash: Option<&dugite_primitives::hash::Hash32>,
    expected_shelley_hash: Option<&dugite_primitives::hash::Hash32>,
) -> Result<()> {
    if blocks.is_empty() {
        return Ok(());
    }

    let first_block = &blocks[0];

    // Only validate if we're starting from genesis (block 0 at slot 0).
    // If ChainDB already has blocks, genesis was validated on a prior run.
    if first_block.block_number().0 != 0 {
        debug!(
            "Skipping genesis validation — not syncing from genesis (block={})",
            first_block.block_number().0,
        );
        return Ok(());
    }

    // For Byron-era chains, the first block is the Byron EBB (block 0, slot 0).
    // Its hash must match the expected Byron genesis hash.
    if first_block.era == dugite_primitives::era::Era::Byron {
        if let Some(expected) = expected_byron_hash {
            let actual = first_block.hash();
            if actual != expected {
                return Err(anyhow::anyhow!(
                    "Byron genesis block hash mismatch: expected {}, got {} — \
                     this chain does not match the configured genesis. \
                     Check that you are connecting to the correct network.",
                    expected.to_hex(),
                    actual.to_hex()
                ));
            }
            debug!("Byron genesis block validated: {}", actual.to_hex());
        } else {
            warn!("No Byron genesis hash configured — skipping Byron genesis block validation");
        }
    }

    // For Shelley-first chains (e.g., preview testnet), the first block may be
    // a Shelley-era block. Its prev_hash points to the Shelley genesis hash.
    if first_block.era.is_shelley_based() && first_block.block_number().0 == 0 {
        if let Some(expected) = expected_shelley_hash {
            let prev_hash = first_block.prev_hash();
            if prev_hash != expected {
                return Err(anyhow::anyhow!(
                    "Shelley genesis hash mismatch: expected {}, but first block's \
                     prev_hash is {} — this chain does not match the configured genesis. \
                     Check that you are connecting to the correct network.",
                    expected.to_hex(),
                    prev_hash.to_hex()
                ));
            }
            debug!("Shelley genesis ref validated: {}", expected.to_hex());
        } else {
            warn!("No Shelley genesis hash configured — skipping Shelley genesis block validation");
        }
    }

    Ok(())
}

/// Outcome of [`Node::adopt_paired_snapshot`].
pub(crate) enum PairedSnapshot {
    /// The ledger and the UTxO store are now at this snapshot's tip.
    Adopted { path: std::path::PathBuf },
    /// No canonical ledger snapshot at or before the target has a UTxO store
    /// snapshot saved with it. Nothing was changed.
    NoPair,
    /// Restoring the UTxO store or adopting the snapshot failed part-way.
    /// The store's contents are unknown: the caller must not go on.
    Failed(String),
}

/// What the startup chunk replay did: [`Node::replay_from_chunk_files`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ChunkReplayCounts {
    /// Blocks applied to the ledger. A block that failed to apply is not
    /// counted.
    pub applied: u64,
    /// Blocks passed over because they are at or before the ledger tip.
    pub skipped: u64,
}

/// Where the startup chunk replay starts: just after the ledger tip's POINT.
///
/// cardano-node streams the ImmutableDB from the snapshot's point,
/// exclusive (`streamAfterPoint` with `StreamFromExclusive`,
/// ouroboros-consensus `release-ouroboros-consensus-5.4.0.1`
/// `Storage/ImmutableDB/API.hs` L542-576). Its iterator finds the start block
/// by slot and hash (`Impl/Iterator.hs` `getSlotInfo` L296-345, which reads
/// both the EBB and the regular block of a boundary slot and keeps the one
/// with the hash) and steps past it (L189-195). The chunk files are read in
/// chain order from a chunk at or before the tip's, so the same start is:
/// pass over blocks until the tip's hash is seen, pass over that block too,
/// and apply every block after it. Matching the slot alone is wrong both
/// ways in Byron, where an EBB and the next main block share a slot.
#[derive(Debug, Clone)]
pub(crate) enum ChunkReplayStart {
    /// Apply every block from here on. A ledger at `Origin` starts here.
    Found,
    /// Passing over blocks up to the ledger tip.
    Seeking { tip: dugite_primitives::block::Tip },
}

impl ChunkReplayStart {
    pub(crate) fn new(tip: &dugite_primitives::block::Tip) -> Self {
        match tip.point {
            Point::Origin => ChunkReplayStart::Found,
            Point::Specific(..) => ChunkReplayStart::Seeking { tip: tip.clone() },
        }
    }

    /// Whether `block` is applied (`true`) or passed over (`false`).
    ///
    /// The block whose PARENT is the ledger tip also starts the replay
    /// (applied): an ImmutableDB written before EBBs were kept through the
    /// flush lacks some EBBs, and a ledger tip at one of those is then not in
    /// the chunk files though its successor names it. A block past the tip's
    /// slot reached before the tip means the tip is not in the chunk files
    /// at all: cardano-node treats a missing start block as a critical
    /// invariant violation (`Storage/LedgerDB/API.hs` L689-693), and so does
    /// this, rather than apply the rest to a ledger they do not extend.
    pub(crate) fn admits(
        &mut self,
        block: &dugite_primitives::block::Block,
    ) -> std::result::Result<bool, ChunkReplayHalt> {
        let ChunkReplayStart::Seeking { tip } = self else {
            return Ok(true);
        };
        let Point::Specific(tip_slot, tip_hash) = tip.point else {
            *self = ChunkReplayStart::Found;
            return Ok(true);
        };
        if *block.hash() == tip_hash {
            *self = ChunkReplayStart::Found;
            return Ok(false);
        }
        if *block.prev_hash() == tip_hash {
            *self = ChunkReplayStart::Found;
            return Ok(true);
        }
        if block.slot() > tip_slot {
            return Err(ChunkReplayHalt::StartNotFound {
                ledger_tip: tip.to_string(),
                slot: block.slot().0,
                hash: block.hash().to_hex(),
            });
        }
        Ok(false)
    }
}

/// Why the startup chunk replay stops the node.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ChunkReplayHalt {
    /// A stored block did not apply on top of the ledger.
    #[error(
        "the block at slot {slot} (hash {hash}, block number {block_no}) does not apply on top \
         of the ledger tip {ledger_tip}: {error}"
    )]
    ApplyFailed {
        slot: u64,
        hash: String,
        block_no: u64,
        ledger_tip: String,
        error: String,
    },
    /// The chunk files went past the ledger tip's slot without holding it.
    #[error(
        "the chunk files do not hold the ledger tip {ledger_tip}: the replay reached the block \
         at slot {slot} (hash {hash}) without passing it"
    )]
    StartNotFound {
        ledger_tip: String,
        slot: u64,
        hash: String,
    },
}

impl ChunkReplayHalt {
    /// What the operator should do about it.
    pub(crate) fn remedy(&self) -> &'static str {
        match self {
            ChunkReplayHalt::ApplyFailed { .. } => {
                "No ledger snapshot was written. The ledger snapshot and the stored chain \
                 disagree, or a stored block is damaged: re-import the database with \
                 `dugite-node mithril-import`, or restore it from a good copy."
            }
            ChunkReplayHalt::StartNotFound { .. } => {
                "No ledger snapshot was written. The ledger snapshot is not on the chain the \
                 ImmutableDB holds: re-import the database with `dugite-node mithril-import`, \
                 or restore it from a good copy."
            }
        }
    }
}

// ─── Node impl: sync loop ─────────────────────────────────────────────────────

/// (slot, hash) of `point` as ChainSync names it; Origin is slot 0 and zeros.
fn wire_point(point: &Point) -> (u64, [u8; 32]) {
    match (point.slot(), point.hash()) {
        (Some(slot), Some(hash)) => (slot.0, *hash.as_bytes()),
        _ => (0, [0; 32]),
    }
}

impl Node {
    /// Validate genesis blocks against expected hashes from the configuration.
    #[allow(dead_code)] // retained for networking rewrite
    pub(crate) fn validate_genesis_blocks(
        &self,
        blocks: &[dugite_primitives::block::Block],
    ) -> Result<()> {
        validate_genesis_blocks(
            blocks,
            self.expected_byron_genesis_hash.as_ref(),
            self.expected_shelley_genesis_hash.as_ref(),
        )
    }

    /// The wall-clock slot as Haskell's `getCurrentSlot` sees it: `None` when the
    /// wall clock is past the horizon of the ledger tip's summary
    /// (`CurrentSlotUnknown`), before the system start, or no system start is
    /// configured. See [`Self::wall_clock_slot_for_tip_judgement`].
    pub async fn current_wall_clock_slot(&self) -> Option<dugite_primitives::time::SlotNo> {
        match self.wall_clock_slot_for_tip_judgement().await {
            super::WallClockSlot::At(slot) => Some(dugite_primitives::time::SlotNo(slot)),
            super::WallClockSlot::PastHorizon | super::WallClockSlot::NoSystemStart => None,
        }
    }

    /// The system start from the Shelley genesis, when one is configured.
    fn system_start_from_genesis(&self) -> Option<dugite_primitives::time::SystemStart> {
        let genesis = self.shelley_genesis.as_ref()?;
        let start = chrono::DateTime::parse_from_rfc3339(&genesis.system_start).ok()?;
        Some(dugite_primitives::time::SystemStart {
            utc_time: start.with_timezone(&chrono::Utc),
        })
    }

    /// The slot of the ledger tip, `None` at Origin. Read from the watch the
    /// block-apply path publishes after every block, in both its at-tip and
    /// catch-up branches: no lock, so nothing the apply path holds can delay it.
    /// The watch carries Origin as slot 0.
    fn ledger_tip_slot(&self) -> Option<dugite_primitives::time::SlotNo> {
        match *self.ledger_tip_slot_tx.borrow() {
            0 => None,
            slot => Some(dugite_primitives::time::SlotNo(slot)),
        }
    }

    /// The wall-clock slot, saying WHY there is none: no system start is
    /// configured, or the wall clock is past the horizon of the ledger tip's era
    /// summary (or before system start).
    ///
    /// This is Haskell's `getCurrentSlot'` on `hardForkSummary` of the current
    /// ledger: the open era ends at the safe-zone horizon from the ledger tip,
    /// so a node whose tip is far behind has no current slot at all. The "at tip"
    /// judgement treats the two reasons differently: past the horizon the tip is
    /// too old (Haskell `realDurationUntilTooOld` returns `Already` on
    /// `PastHorizon`), while with no system start there is nothing to judge by.
    pub(crate) async fn wall_clock_slot_for_tip_judgement(&self) -> super::WallClockSlot {
        #[cfg(test)]
        if let Some(slot) = self.wall_clock_slot_for_test {
            return super::WallClockSlot::At(slot);
        }
        let Some(system_start) = self.system_start_from_genesis() else {
            return super::WallClockSlot::NoSystemStart;
        };
        let tip = self.ledger_tip_slot();
        let eh = self.era_history.read().await;
        super::wall_clock_slot_at(&eh, &system_start, chrono::Utc::now(), tip)
    }

    /// The wall-clock slot a header that has just ARRIVED is compared with, for
    /// the future-block guard. Not Haskell's `getCurrentSlot`: Haskell's
    /// `InFutureCheck` converts the HEADER's slot to a time (its own era, inside
    /// the forecast range) and compares that with the arrival time. Here the
    /// comparison is by slot, so the arrival time must have a slot even when the
    /// node is far behind and the clock has none: this extrapolates the open era
    /// to `now`, as `EraHistory::wallclock_to_slot` does.
    pub(crate) async fn wall_clock_slot_for_header_arrival(
        &self,
    ) -> Option<dugite_primitives::time::SlotNo> {
        #[cfg(test)]
        if let Some(slot) = self.wall_clock_slot_for_test {
            return Some(dugite_primitives::time::SlotNo(slot));
        }
        let system_start = self.system_start_from_genesis()?;
        let eh = self.era_history.read().await;
        eh.wallclock_to_slot(chrono::Utc::now(), &system_start).ok()
    }

    /// Compute the POSIX wall-clock time (in ms) of an absolute slot.
    ///
    /// Era-aware: uses the HFC era history so Byron's 20-sec slots are
    /// correctly distinguished from Shelley+'s 1-sec slots. Without this,
    /// the naive `zero_time + slot * 1s` formula under-counts wall time
    /// on networks with non-zero `shelley_transition_epoch` (e.g. preprod
    /// has 4 Byron epochs = 86400 Byron slots × 20s = 1,728,000 sec
    /// = 20 days of wall time that the naive formula misses), causing
    /// `dugite_tip_age_seconds` to be off by exactly that gap — most
    /// visibly the "tip 19d 0h 0m" display in dugite-monitor.
    ///
    /// Falls back to the naive `slot_config` formula only when the
    /// Shelley genesis isn't loaded yet or `slot_to_wallclock` returns
    /// `PastHorizonError` (shouldn't happen for already-applied slots).
    pub async fn slot_to_wallclock_ms(
        &self,
        slot: u64,
        ledger_slot_config: &dugite_ledger::plutus::SlotConfig,
    ) -> u64 {
        let fallback = || {
            ledger_slot_config.zero_time
                + slot.saturating_sub(ledger_slot_config.zero_slot)
                    * ledger_slot_config.slot_length as u64
        };
        let Some(genesis) = self.shelley_genesis.as_ref() else {
            return fallback();
        };
        let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&genesis.system_start) else {
            return fallback();
        };
        let system_start = dugite_primitives::time::SystemStart {
            utc_time: parsed.with_timezone(&chrono::Utc),
        };
        let eh = self.era_history.read().await;
        match eh.slot_to_wallclock(dugite_primitives::time::SlotNo(slot), &system_start) {
            Ok(utc) => utc.timestamp_millis().max(0) as u64,
            Err(_) => fallback(),
        }
    }

    /// Update the time-based sync-progress metric.
    ///
    /// Progress = `(tip wall-clock time − genesis) / (now − genesis)`, the
    /// cardano-node definition. The tip time is computed era-aware via
    /// `slot_to_wallclock_ms` (Byron 20 s slots vs Shelley+ 1 s slots), so this
    /// does NOT undercount Byron the way a raw `applied_slot / peer_tip_slot`
    /// ratio did (which read ~1% at ~18% of the chain). `genesis` is the chain
    /// system start (the shelley-genesis `system_start`, which on mainnet is the
    /// Byron genesis time).
    pub async fn update_sync_progress(
        &self,
        tip_slot: u64,
        slot_config: &dugite_ledger::plutus::SlotConfig,
    ) {
        let Some(genesis_ms) = self
            .shelley_genesis
            .as_ref()
            .and_then(|g| chrono::DateTime::parse_from_rfc3339(&g.system_start).ok())
            .map(|t| t.timestamp_millis())
        else {
            // Genesis time unknown — leave the previous value rather than show a
            // bogus percentage.
            return;
        };
        let tip_ms = self.slot_to_wallclock_ms(tip_slot, slot_config).await as i64;
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.metrics
            .set_sync_progress(crate::metrics::compute_sync_progress(
                tip_ms, genesis_ms, now_ms,
            ));
    }

    /// Tell the followers that the selected chain was cut back to `point`, and
    /// which blocks left it. Call it with the store still locked for the cut: a
    /// ChainSync server that finds its follower's block gone looks for the reason
    /// in its queue.
    ///
    /// A block is on the selected chain, and so served, from its storage until
    /// the ledger refuses it. A follower that was sent one must go back to the
    /// intersection at once, as Haskell's does: `switchFork` (Follower.hs
    /// L543-564, ouroboros-consensus 5.5.0.0) sets every follower on the old
    /// suffix to `RollBackTo` the intersection point, in the transaction that
    /// changes the chain (ChainSel.hs L957, and L1216-1223 for a tentative
    /// header whose block is refused).
    pub(super) fn announce_cut(&self, dropped: &[dugite_primitives::hash::Hash32], point: &Point) {
        if dropped.is_empty() {
            return;
        }
        if let Some(ref tx) = self.rollback_announcement_tx {
            let (slot, hash) = wire_point(point);
            let _ = tx.send(RollbackAnnouncement {
                slot,
                hash,
                dropped: dropped.iter().map(|h| *h.as_bytes()).collect(),
            });
        }
        self.announce_tip_reset(point);
    }

    /// Tell the tip feed (RPC `FollowTip`) that the chain goes on from `point`.
    ///
    /// The feed names applied blocks only, so a client may never have heard of the
    /// blocks that were dropped. The reset is right for it all the same: either
    /// `point` is the last block it was sent, or the blocks it was sent after
    /// `point` are off the chain, and are sent again if they come back.
    fn announce_tip_reset(&self, point: &Point) {
        if let Some(ref tb) = self.tip_broadcaster {
            let (slot, hash) = wire_point(point);
            tb.announce_rollback(crate::node::tip_broadcast::TipRollback { slot, hash });
        }
    }

    /// Roll back LEDGER state to the rollback point.
    ///
    /// The caller must have already committed the VolatileDB chain switch via
    /// `ChainSelQueue::switch_chain()`; this function only realigns the ledger,
    /// fragment, and mempool to the intersection. It does NOT rewind ChainDB —
    /// doing so would undo the fork switch and leave the volatile tip stuck at
    /// the intersection slot, producing an O(N) per-block cascade.
    ///
    /// # Strategy (Subsystem 4)
    ///
    /// 1. Try the [`LedgerState::rollback_via_seq`] fast path: if the rollback
    ///    target is in the live `LedgerSeq` volatile window, restore the
    ///    entire ledger in O(n) by reverse-applying the trailing UTxO diffs
    ///    and replacing non-UTxO state from the seq.
    /// 2. Otherwise, fall back to snapshot reload + replay (handles deep
    ///    rollbacks past the volatile window and post-restart cases where the
    ///    seq is empty).
    ///
    /// # Return value
    ///
    /// Returns `true` if the rollback succeeded (including benign no-ops like
    /// "already at target" or "immutable-tip guard skipped").  Returns `false`
    /// only when the rollback could not be completed — i.e. the target is
    /// outside both the LedgerSeq volatile window AND no canonical snapshot is
    /// available (or the snapshot was corrupt).  Callers MUST check the return
    /// value and skip fork replay when it is `false`; attempting replay against
    /// a misaligned ledger will always fail and clearing VolatileDB as a
    /// recovery action produces the permanent `StoreButDontChange` cascade
    /// described in the Bug-B design doc (2026-05-16).
    ///
    /// Matches Haskell's `LedgerDB.V2` rollback flow: try the in-memory
    /// `LedgerSeq` first, fall back to snapshot-driven recovery.
    ///
    /// # Architecture note — peer rollbacks
    ///
    /// Peer `MsgRollBackward` does NOT call this function. A single peer's
    /// rollback only means that peer trimmed its candidate fragment; chain
    /// selection (`ChainSelQueue::TriggeredFork`) owns the global ledger
    /// rollback decision (Haskell parity with `ChainSync.Client::rollBackward`).
    /// See the 2026-04-21 fix for the original cascade bug this guards against.
    pub fn handle_ledger_rollback<'a>(
        &'a self,
        rollback_point: &'a Point,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        // Boxed: the gap-bridge rejects a stored block through
        // `reject_stored_block`, which rolls back through here again.
        Box::pin(self.handle_ledger_rollback_boxed(rollback_point))
    }

    /// As [`Self::handle_ledger_rollback`], and logs when the target was not
    /// reached. Callers that cannot act on the result use this rather than
    /// discarding it.
    pub(crate) async fn rollback_ledger_logged(&self, rollback_point: &Point, context: &str) {
        if !self.handle_ledger_rollback(rollback_point).await {
            warn!(
                context,
                target = ?rollback_point,
                "Ledger rollback did not reach its target: the ledger and the selected \
                 chain may disagree"
            );
        }
    }

    async fn handle_ledger_rollback_boxed(&self, rollback_point: &Point) -> bool {
        let tip_before = self.ledger_state.read().await.tip.point.clone();
        // The generation before the rollback. The inner rollback's slow path runs the atomic
        // revalidation (`Mempool::revalidate_atomically`), which ADVANCES the generation under
        // the admission locks it holds (a submitter parked on them must not insert a tx the
        // pass never saw). Between this read and the inner rollback's return the generation is
        // advanced by that pass and by nothing else that runs:
        //  * block apply (`observe_phase2_basis`) cannot run concurrently: it is reached only
        //    through `sync_mempool_with_ledger` and `Node::run`, which take `&mut self`, so
        //    the borrow checker excludes it while this `&self` rollback runs. (The ledger
        //    lock does NOT give this: the rollback drops it several times.)
        //  * a NESTED rollback through the gap-bridge (`reject_stored*` ->
        //    `rollback_ledger_logged`) is the one other advancer, and it advances at most once.
        //    It cannot add to the outer rollback's own advance: the outer reaches the bridge
        //    only from the "target ahead of the ledger" branch of `handle_rollback_inner`, which
        //    RETURNS the bridge's result before the revalidation pass (step 3) that advances.
        //    So an outer that nests has run no pass, and the pair of them advance once. (The
        //    sync window of step 3 is opened after that branch too, so the nested rollback's
        //    window is not taken under the outer's: a window is not re-entrant.)
        //  * the submit paths only read the generation.
        // A future `&self` apply path would break this invariant in release builds, where the
        // `debug_assert!` below is compiled out.
        let generation_before = self.mempool.phase2_generation();
        let rolled_back = self.handle_rollback_inner(rollback_point).await;
        let generation_after = self.mempool.phase2_generation();
        // At most the one pass advance (the fast path runs no pass: none).
        debug_assert!(
            generation_after.wrapping_sub(generation_before) <= 1,
            "only the rollback's own revalidation pass advances the generation during a rollback"
        );
        // EVERY rollback path that MOVES the ledger (the LedgerSeq fast path included)
        // forgets the Phase-2 basis: the next applied block re-runs Phase-2 once for what is
        // pooled. A rollback to the tip the ledger already has (a future-block rejection
        // rolls back to the current tip, with no penalty for the peer) changes nothing the
        // Phase-2 verdicts stand on, and must not cost a whole-pool re-run or refuse the
        // validations in flight.
        let tip_after = self.ledger_state.read().await.tip.point.clone();
        if tip_after != tip_before {
            let mut recorded = self
                .mempool_phase2_basis
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // The pass above already advanced the generation for this switch. Advancing again
            // would spend a second of a submitter's `MAX_STALE_BASIS_RETRIES` on one event: a
            // slow-path switch would then cost three advances (pass, forget, the next block's
            // re-run) against three attempts, and an honest tx would be refused. The fast path
            // ran no pass, so it advances here.
            super::forget_phase2_basis(
                &mut recorded,
                &self.mempool,
                generation_after == generation_before,
            );
            self.phase2_basis_forgotten_by_rollback
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // The re-apply after a rollback can cross era transitions (#1238).
        self.reconcile_era_history_with_ledger().await;
        // A rollback across a protocol-parameter change changes the mempool's capacity.
        self.refresh_mempool_capacity().await;
        rolled_back
    }

    /// Set the mempool's capacity from the ledger's protocol parameters and era
    /// (`computeMempoolCapacity`, which Haskell evaluates on every ledger state the mempool
    /// syncs with). Called at startup and after every block applied and every rollback. The
    /// era history and the ledger are read one after the other, never nested.
    ///
    /// Haskell computes it on the ledger state TICKED to the next slot; dugite reads the
    /// ledger at its tip, so a parameter change that takes effect at an epoch boundary is seen
    /// at the first block of the new epoch, not from the last slot of the old one.
    pub(crate) async fn refresh_mempool_capacity(&self) {
        // One snapshot: the era is read under the ledger guard (the lock order is ledger, then
        // era history), so the parameters and the era the capacity is computed from belong
        // together.
        let ls = self.ledger_state.read().await;
        let era = self.era_history.read().await.current_era();
        self.mempool
            .update_capacity_from_params(&ls.epochs.protocol_params, era);
    }

    /// Bring the HFC era history up to the ledger: record every era the ledger
    /// has crossed and the history has not (see
    /// [`epoch::reconcile_era_history`]). A no-op, behind two read locks, when
    /// the history is already current.
    pub(crate) async fn reconcile_era_history_with_ledger(&self) {
        {
            let ls = self.ledger_state.read().await;
            let eh = self.era_history.read().await;
            if !super::epoch::era_history_is_behind(&eh, &ls) {
                return;
            }
        }
        let mut ls = self.ledger_state.write().await;
        let mut eh = self.era_history.write().await;
        super::epoch::reconcile_era_history(&mut eh, self.network_magic, &mut ls);
    }

    /// Mark an unpaired UTxO store paired once it and the ledger have both
    /// reached the ChainDB tip.
    ///
    /// An unpaired store at startup is ahead of the ledger snapshot, at a
    /// point on the stored chain: every block it applied was stored first.
    /// Re-applying the chain from the ledger snapshot with `ApplyOnly`
    /// re-inserts outputs it already holds and spends them again in the same
    /// blocks, so once the replay passes the store's own position (the
    /// ChainDB tip is at or after it) the two agree. Until then nothing may
    /// label a store snapshot with the ledger tip.
    ///
    /// Not covered: a power loss that keeps store writes but loses the
    /// ChainDB's, which leaves the store ahead of every stored block.
    pub(crate) async fn pair_utxo_store_at_chain_tip(&self, chain_tip: &Point) {
        let mut ls = self.ledger_state.write().await;
        if ls.utxo.utxo_set.store_is_paired() || ls.tip.point != *chain_tip {
            return;
        }
        ls.utxo.utxo_set.set_store_paired(true);
        info!(
            tip = %dugite_ledger::state::utxo_snapshot_label(chain_tip),
            "UTxO store and ledger have both reached the ChainDB tip; the store \
             holds the UTxO set at the ledger tip again"
        );
    }

    /// Put the ledger, and the UTxO store with it, at the newest canonical
    /// ledger snapshot at or before `target_slot` that has a UTxO store
    /// snapshot saved at the same tip.
    ///
    /// An LSM-mode ledger snapshot holds no UTxOs, so it is usable only with
    /// the store snapshot that pairs with it; any other store state would
    /// leave UTxOs of blocks the ledger no longer has, or lose ones it needs.
    /// With the in-memory backend every snapshot carries its own UTxO set.
    /// The ledger is not changed unless `Adopted` is returned.
    pub(crate) async fn adopt_paired_snapshot(&self, target_slot: u64) -> PairedSnapshot {
        // Every snapshot on the selected chain at or before the target,
        // newest first, with its store snapshot when it needs one. Decided
        // from the ChainDB and the file names; nothing is loaded until a
        // candidate is tried.
        let candidates = {
            let has_store = self.ledger_state.read().await.utxo.utxo_set.has_store();
            let db = self.chain_db.read().await;
            let pairing = super::start_point::StorePairing::for_backend(
                has_store,
                &self.database_path.join("utxo-store"),
            );
            super::start_point::candidates(
                &self.database_path,
                &db,
                self.consensus.security_param,
                &pairing,
                &mut |_| None,
            )
        };
        for candidate in candidates.into_iter().filter(|c| c.slot <= target_slot) {
            let mut snapshot = match dugite_ledger::LedgerState::load_snapshot(&candidate.path) {
                Ok(snapshot) => snapshot,
                Err(e) => {
                    warn!(snapshot = %candidate.path.display(), "Failed to load ledger snapshot: {e}");
                    continue;
                }
            };
            // The loader leaves a missing pool deposit missing (only the
            // genesis tells a genesis pool from an imported zero); a snapshot
            // written before every pool recorded one must be repaired here as
            // it is at startup, or the next retirement of that pool fails
            // closed in the middle of a fork switch.
            Self::repair_missing_pool_deposits(&mut snapshot, self.shelley_genesis.as_ref());
            if !candidate.matches(&snapshot.tip.point) {
                warn!(
                    snapshot = %candidate.path.display(),
                    snapshot_tip = %snapshot.tip,
                    "Ledger snapshot's tip is not the selected chain's block at its slot — \
                     skipping for rollback"
                );
                continue;
            }
            let path = candidate.path;
            let mut ls = self.ledger_state.write().await;
            match tokio::task::block_in_place(|| ls.adopt_snapshot_with_utxo_store(snapshot)) {
                Ok(true) => return PairedSnapshot::Adopted { path },
                Ok(false) => debug!(
                    snapshot = %path.display(),
                    "Ledger snapshot has no UTxO store snapshot saved with it; trying an older one"
                ),
                Err(e) => return PairedSnapshot::Failed(e.to_string()),
            }
        }
        PairedSnapshot::NoPair
    }

    /// Re-anchor the `LedgerSeq` on the live ledger state, discarding the
    /// volatile delta window.
    ///
    /// # The invariant this exists to maintain (#985)
    ///
    /// `LedgerSeq` is an anchor state plus a window of per-block deltas, and
    /// `tip_state()` reconstructs the volatile tip as *anchor + deltas*. That
    /// reconstruction is only meaningful when the anchor is the state at
    /// `anchor_point` and the deltas chain forward from it — the same
    /// structural guarantee Haskell gets from `AnchoredSeq`.
    ///
    /// dugite advances the anchor implicitly (`push` → `advance_anchor` once
    /// the window reaches `k`), so the invariant holds automatically for the
    /// normal path: apply a block, push its delta. It does **not** hold for
    /// any path that moves `ledger_state` in bulk without pushing deltas —
    /// startup replay, the rollback snapshot slow path, the gap-bridge. Those
    /// leave the anchor at a state the deltas were never computed against.
    ///
    /// The consequence is not a crash but a silent chimera: a reconstructed
    /// state whose delta-tracked fields (tip, slot) are current while every
    /// field no delta touched — protocol params above all — is stale. On the
    /// first v2.5.0 boot over an existing DB, the SNAPSHOT 31→32 quarantine
    /// made that stale state *genesis*, and the first at-tip fork switch
    /// installed preview-genesis pparams (PV6, d=1) into the live ledger. A
    /// canonical Conway block was then judged against the TPraos overlay
    /// schedule, rejected, and cached as invalid — wedging chain selection for
    /// the process lifetime.
    ///
    /// So: **every bulk mutation of `ledger_state` outside
    /// `apply_block_with_delta` + `seq.push` must call this.** Dropping the
    /// window is correct rather than wasteful — those blocks are already
    /// folded into the state being anchored, and a rollback below the new
    /// anchor falls through to the snapshot slow path, which is exactly the
    /// safe behaviour.
    ///
    /// # Relationship to Haskell (oracle-verified against
    /// ouroboros-consensus `release-ouroboros-consensus-3.0.1.0`)
    ///
    /// Upstream re-anchors *per replayed block*: `initReapplyBlock` is
    /// `reapplyThenPush`, which is `extend` followed by `pruneToImmTipOnly`,
    /// collapsing the sequence to the block just applied. Blocks streamed
    /// from the ImmutableDB are immutable by definition, so there is nothing
    /// to keep in a rollback window.
    ///
    /// Calling this once when replay finishes reaches the identical end state
    /// — anchor at the post-replay tip, window empty — because dugite's
    /// replay pushes no deltas at all. The window is empty for the whole
    /// replay, so there is no intermediate reconstruction that could differ.
    /// Per-block collapsing would only add work.
    ///
    /// Note the *live* path deliberately does not collapse: upstream lets the
    /// sequence grow under `extend` and prunes only on the k-bounded
    /// `implGarbageCollect` from `copyToImmutableDB`, which is what dugite's
    /// `push` → `advance_anchor` already mirrors.
    pub(crate) async fn reanchor_ledger_seq(&self, reason: &str) {
        // Lock order: ledger_state before ledger_seq (per Node docs).
        let ls = self.ledger_state.read().await;
        let mut seq = self.ledger_seq.write().await;
        let old_anchor_slot = seq.anchor_point().slot().map(|s| s.0).unwrap_or(0);
        let dropped = seq.deltas().len();
        seq.reset_anchor(ls.clone_without_utxos());
        info!(
            reason,
            old_anchor_slot,
            new_anchor_slot = seq.anchor_point().slot().map(|s| s.0).unwrap_or(0),
            dropped_deltas = dropped,
            "LedgerSeq re-anchored on the live ledger state"
        );
        drop(seq);
        drop(ls);
        // #1057: the anchor just moved, so the "can this ledger roll back to Origin"
        // answer may have flipped in either direction. Published HERE — one of only
        // two places the anchor changes — rather than recomputed on every tip change.
        self.publish_ledger_can_reach_origin().await;
    }

    /// [`Self::reanchor_ledger_seq`] for a caller that already holds the
    /// ledger guard (taking the read lock again under a write guard would
    /// deadlock). Lock order: ledger before seq.
    pub(crate) async fn reanchor_ledger_seq_on(
        &self,
        ls: &dugite_ledger::LedgerState,
        reason: &str,
    ) {
        let mut seq = self.ledger_seq.write().await;
        let dropped = seq.deltas().len();
        seq.reset_anchor(ls.clone_without_utxos());
        info!(
            reason,
            dropped_deltas = dropped,
            "LedgerSeq re-anchored on the live ledger state"
        );
        drop(seq);
        self.publish_ledger_can_reach_origin().await;
    }

    /// Advance a ledger that is BEHIND `target` (a point on the stored chain) by
    /// replaying the stored blocks between its tip and `target` onto it.
    ///
    /// Blocks above the immutable tip were not applied by this ledger: they are
    /// VolatileDB blocks, stored before they were applied, that a peer sent and
    /// that may have been rejected or never reached. Haskell applies a block it
    /// has not applied before with `ValidateAll`; only a block it re-applies from
    /// its own ImmutableDB uses `ValidateNone` (ouroboros-consensus 5.4.0.1
    /// `Ledger/Abstract.hs` `applyBlockLedgerResult` / `reapplyBlockLedgerResult`;
    /// `Storage/LedgerDB/Forker.hs` `validate` picks `ApplyVal` for a block not
    /// applied before). So VolatileDB blocks get the ledger rules in full here and
    /// ImmutableDB ones are re-applied, as the startup replay does (#1216).
    /// An unpaired UTxO store may be ahead of the ledger and validating would
    /// reject honest blocks; the startup replay makes the same exception, and
    /// `DUGITE_TRUSTED_CATCHUP` opts out as it does on the other apply paths.
    ///
    /// The Praos header checks (VRF, KES, opcert, leader, block number, era
    /// tag) run first, per block, against the state of its parent
    /// (`Node::validate_stored_header`): Haskell's `ApplyVal` validates the
    /// header inside `applyHelper` (`Ledger/Extended.hs` L296-302). A rejection
    /// is handled like a ledger one.
    ///
    /// A block the ledger rejects is handled as `ChainSel.validateCandidate`
    /// does (ouroboros-consensus 5.4.0.1 `ChainSel.hs:1318-1337`): the chain is
    /// truncated at the last valid block, the block is recorded invalid and its
    /// peer is punished, by the same three-way split as `reject_stored_block`,
    /// run after every lock is released.
    ///
    /// Returns whether the ledger tip is `target`. Locks are taken per block, so
    /// the apply path is not starved over a long window.
    pub(super) async fn bridge_ledger_to_point(
        &self,
        target: &Point,
        rollback_slot: u64,
        ledger_slot: u64,
        ledger_hash: dugite_primitives::hash::Hash32,
    ) -> bool {
        use dugite_primitives::hash::Hash32;

        /// What the bridge stopped on, to be acted on once no lock is held.
        enum Rejected {
            /// The stored body is not the one its header commits to.
            Unbound {
                hash: Hash32,
                cbor: Vec<u8>,
                parent: Point,
            },
            /// The Praos header checks (VRF, KES, opcert, leader, block number,
            /// era tag) rejected the block.
            Header {
                block: Box<dugite_primitives::block::Block>,
                cbor: Vec<u8>,
                error: dugite_consensus::ConsensusError,
                parent: Point,
            },
            /// The ledger rules rejected the block.
            Ledger {
                block: Box<dugite_primitives::block::Block>,
                cbor: Vec<u8>,
                error: dugite_ledger::state::LedgerError,
                parent: Point,
            },
        }

        let trusted = std::env::var("DUGITE_TRUSTED_CATCHUP")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let can_validate_volatile = !trusted
            && self
                .ledger_state
                .read()
                .await
                .utxo
                .utxo_set
                .store_is_paired();
        let mut current_slot = ledger_slot;
        // Point cursor: a Byron EBB shares its slot with the first main block of
        // the epoch, so the walk must step by (slot, hash) — a slot-only step
        // would skip the main block right after applying the EBB.  An
        // Origin/unknown hash falls back to the slot-based lookup inside ChainDB.
        let mut current_hash = ledger_hash;
        let mut replayed = 0u64;
        // A validated apply that fails is undone from the LedgerSeq, whose tip
        // must be the state before that block: anchored at the first validated
        // block, then one delta per validated block.
        let mut seq_anchored = false;
        let mut rejected: Option<Rejected> = None;

        while current_slot < rollback_slot {
            let (next, volatile) = {
                let db = self.chain_db.read().await;
                let next = db.get_next_block_after_point(
                    dugite_primitives::time::SlotNo(current_slot),
                    &current_hash,
                );
                let volatile = matches!(
                    &next,
                    Ok(Some((_, h, _))) if db.get_volatile_block_meta(h).is_some()
                );
                (next, volatile)
            };
            let (next_slot, next_hash, cbor) = match next {
                Ok(Some(n)) => n,
                Ok(None) => break,
                Err(e) => {
                    if !self.halt_if_unreadable(&e) {
                        warn!("Gap-bridge: ChainDB read error: {e}");
                    }
                    break;
                }
            };
            if next_slot.0 > rollback_slot {
                break;
            }
            let validate = can_validate_volatile && volatile;
            // The header check reads nothing from the UTxO store, so it does not
            // wait for the store to be paired: a store that is ahead of the
            // ledger only makes the LEDGER rules unusable.
            let check_header = !trusted && volatile;
            // ApplyOnly never reads the witness set, so it decodes minimally;
            // ValidateAll needs the full block.
            let decoded = if validate {
                dugite_serialization::decode_block_with_byron_epoch_length(
                    &cbor,
                    self.byron_epoch_length,
                )
            } else {
                dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                    &cbor,
                    self.byron_epoch_length,
                )
            };
            let block = match decoded {
                Ok(b) => b,
                Err(e) => {
                    warn!(
                        "Gap-bridge: failed to decode block at slot {}: {e}",
                        next_slot.0
                    );
                    break;
                }
            };
            // Looked up before the ledger lock is taken.
            let tip_is_ebb = volatile && self.tip_is_byron_ebb_for(&block).await;
            let mut ls = self.ledger_state.write().await;
            if validate {
                // The locks are released between blocks so the apply path is not
                // starved over a long window (the alternative, holding the ledger
                // lock across the whole walk, would block live applies and queries
                // for as long as the validation of the window takes). So the ledger
                // may have been moved by another writer since the cursor was set:
                // check, under the write lock taken for the apply, that it still
                // sits where the walk believes it does. If not, stop; nothing is
                // rejected, because the block was never judged against its parent.
                let tip_hash = ls.tip.point.hash().copied().unwrap_or(Hash32::ZERO);
                if tip_hash != current_hash {
                    warn!(
                        slot = next_slot.0,
                        "Gap-bridge: the ledger tip moved during the advance — stopping, \
                         nothing rejected"
                    );
                    break;
                }
                // A block that does not extend the ledger tip fails for the tip it
                // was applied to, not for what it contains: never a reason to
                // blacklist its hash or punish its peer.
                // At Origin the first block extends genesis, not a block: the ledger
                // exempts it too (`apply_block`).
                if ls.tip.point != Point::Origin && *block.prev_hash() != tip_hash {
                    warn!(
                        slot = next_slot.0,
                        "Gap-bridge: stored block does not extend the ledger tip — \
                         stopping, nothing rejected"
                    );
                    break;
                }
                // A VolatileDB body is stored before its hash is checked against
                // the header.
                if block.era.is_shelley_based()
                    && !crate::node::stored_body_bound_to_header(&block, &cbor)
                {
                    rejected = Some(Rejected::Unbound {
                        hash: next_hash,
                        cbor,
                        parent: ls.tip.point.clone(),
                    });
                    break;
                }
                // Full header validation against the parent state, as Haskell's
                // `ApplyVal` does for a block applied for the first time
                // (`Ledger/Extended.hs` L296-302). Nothing is applied yet, so a
                // rejection has nothing to undo.
                if let Err(error) = self.validate_stored_header(&ls, &block, tip_is_ebb) {
                    let parent = ls.tip.point.clone();
                    rejected = Some(Rejected::Header {
                        block: Box::new(block),
                        cbor,
                        error,
                        parent,
                    });
                    break;
                }
                if !seq_anchored {
                    // Blocks re-applied so far (if any) pushed no deltas; start
                    // the window at the state this block is applied to.
                    let mut seq = self.ledger_seq.write().await;
                    seq.reset_anchor(ls.clone_without_utxos());
                    seq_anchored = true;
                }
                ls.phase2_apply_horizon = if block.era >= dugite_primitives::era::Era::Babbage {
                    let pre_tip = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
                    self.era_history
                        .read()
                        .await
                        .phase2_apply_horizon_slot(dugite_primitives::time::SlotNo(pre_tip))
                } else {
                    None
                };
                match tokio::task::block_in_place(|| {
                    ls.apply_block_with_delta(&block, BlockValidationMode::ValidateAll)
                }) {
                    Ok(delta) => {
                        self.ledger_seq.write().await.push(delta);
                    }
                    Err(error) => {
                        {
                            let seq = self.ledger_seq.read().await;
                            crate::node::undo_failed_block_apply(
                                &mut ls, &seq, next_slot, &next_hash,
                            );
                        }
                        if is_context_dependent_failure(&error) {
                            warn!(
                                slot = next_slot.0,
                                "Gap-bridge: block failed for the state it was applied to \
                                 ({error}) — stopping, nothing rejected"
                            );
                            break;
                        }
                        let parent = ls.tip.point.clone();
                        rejected = Some(Rejected::Ledger {
                            block: Box::new(block),
                            cbor,
                            error,
                            parent,
                        });
                        break;
                    }
                }
            } else {
                if volatile {
                    // The ledger rules cannot be used here (the UTxO store is not
                    // known to be at the ledger tip), but the header check is
                    // independent of the store. Same preconditions as above: the
                    // parent state must be the one the walk believes it is.
                    let tip_hash = ls.tip.point.hash().copied().unwrap_or(Hash32::ZERO);
                    if tip_hash != current_hash
                        || (ls.tip.point != Point::Origin && *block.prev_hash() != tip_hash)
                    {
                        warn!(
                            slot = next_slot.0,
                            "Gap-bridge: the stored block does not extend the ledger tip — \
                             stopping, nothing rejected"
                        );
                        break;
                    }
                    if check_header {
                        if let Err(error) = self.validate_stored_header(&ls, &block, tip_is_ebb) {
                            let parent = ls.tip.point.clone();
                            rejected = Some(Rejected::Header {
                                block: Box::new(block),
                                cbor,
                                error,
                                parent,
                            });
                            break;
                        }
                    } else if let Err(error) = ls.check_block_no(&block, tip_is_ebb) {
                        // `DUGITE_TRUSTED_CATCHUP` opts out of the header crypto,
                        // never of block-number continuity (as in the startup
                        // replay).
                        let parent = ls.tip.point.clone();
                        rejected = Some(Rejected::Ledger {
                            block: Box::new(block),
                            cbor,
                            error,
                            parent,
                        });
                        break;
                    } else if let Err(error) = self
                        .consensus
                        .validate_if_checkpoint(block.block_number().0, block.hash())
                    {
                        // Nor of the checkpoints, the next envelope check.
                        let parent = ls.tip.point.clone();
                        rejected = Some(Rejected::Header {
                            block: Box::new(block),
                            cbor,
                            error,
                            parent,
                        });
                        break;
                    }
                }
                if let Err(e) = ls.apply_block(&block, BlockValidationMode::ApplyOnly) {
                    warn!(
                        slot = next_slot.0,
                        "Gap-bridge: ledger apply failed: {e} — stopping advance"
                    );
                    break;
                }
                // No delta was pushed: the window no longer ends at this state.
                seq_anchored = false;
            }
            drop(ls);
            replayed += 1;
            current_slot = next_slot.0;
            current_hash = next_hash;
        }

        // Publish view after gap-bridge replay (#651 P2 / #652 P0).
        let reached = {
            let ls = self.ledger_state.read().await;
            if replayed > 0 {
                self.publish_ledger_view(&ls);
            }
            ls.tip.point == *target
        };
        info!(
            ledger_slot,
            rollback_slot, replayed, reached, "Gap-bridge: advanced ledger toward rollback target"
        );
        // #985: the gap-bridge replays blocks straight into `ledger_state`
        // without (all) LedgerSeq deltas, so the seq's anchor and window now
        // describe a chain the ledger has moved off. Re-anchor before returning.
        self.reanchor_ledger_seq("gap-bridge replay").await;

        match rejected {
            None => reached,
            Some(Rejected::Unbound { hash, cbor, parent }) => {
                error!(
                    slot = current_slot,
                    hash = %hash.to_hex(),
                    "Gap-bridge: stored block body does not match its header — discarding \
                     the stored copy, chain kept at its parent"
                );
                self.discard_unbound_copy(
                    hash,
                    &parent,
                    super::WrongEraCulprit::StoredBytes(&cbor),
                )
                .await;
                false
            }
            // No `is_context_dependent_failure` exemption here, unlike the ledger
            // arm: that exemption exists because a ledger failure can come from
            // applying the block to a state that is not its parent's. Both
            // places that build this variant first check, under the same write
            // lock the header check runs under, that the ledger tip IS the walk's
            // parent and that the block's `prev_hash` is that tip, and the header
            // check reads only that state (counters, stake, nonce), so a header
            // failure is a property of the block.
            Some(Rejected::Header {
                block,
                cbor,
                error,
                parent,
            }) => {
                error!(
                    hash = %block.header.header_hash.to_hex(),
                    "Gap-bridge: VolatileDB block failed header validation: {error} — \
                     chain truncated at its parent"
                );
                self.reject_stored_block_header(
                    &block,
                    &cbor,
                    &error,
                    &parent,
                    "gap-bridge: header validation failed",
                )
                .await;
                // As for a ledger rejection below.
                if let Some(peer) = self
                    .stored_block_peers
                    .lock()
                    .take(&block.header.header_hash, &cbor)
                {
                    self.report_peer_fault(peer);
                }
                false
            }
            Some(Rejected::Ledger {
                block,
                cbor,
                error,
                parent,
            }) => {
                error!(
                    hash = %block.header.header_hash.to_hex(),
                    "Gap-bridge: VolatileDB block failed ledger validation: {error} — \
                     chain truncated at its parent"
                );
                self.reject_stored_block(
                    &block,
                    &cbor,
                    &error,
                    &parent,
                    "gap-bridge: ledger apply failed",
                )
                .await;
                // A body proven bound to its header is the block the hash names:
                // punish whoever served these bytes, as Haskell's
                // `InvalidBlockPunishment` does. The discard arms of
                // `reject_stored_block` have already taken the peer.
                if let Some(peer) = self
                    .stored_block_peers
                    .lock()
                    .take(&block.header.header_hash, &cbor)
                {
                    self.report_peer_fault(peer);
                }
                false
            }
        }
    }

    async fn handle_rollback_inner(&self, rollback_point: &Point) -> bool {
        let rollback_slot = rollback_point.slot().map(|s| s.0).unwrap_or(0);

        // This function is reached ONLY via `handle_ledger_rollback`, which
        // is called ONLY from a real ledger-level chain switch (TriggeredFork)
        // or a failed-fork revert (abandon_failed_fork) — never from a peer's
        // ChainSync `MsgRollBackward` (see `handle_ledger_rollback`'s doc
        // comment). So every call here IS a real reorg event; count every one
        // for observability, even no-ops (#1098: this metric was previously
        // conflated with per-peer ChainSync protocol chatter under the name
        // `dugite_rollback_count_total` — that name now counts ONLY the
        // ChainSync messages, at the `MsgRollBackward` handling site).
        self.metrics
            .ledger_reorg_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // Guard: reject rollback targets older than our ImmutableDB tip.
        //
        // A rollback beyond the immutable tip is protocol-impossible on the
        // honest chain (Ouroboros k-block finality). Such an event is produced
        // by a stale peer advertising an old chain tip, or by a divergent
        // peer on a different network. Acting on it would be a no-op at best
        // and state-corrupting at worst — ignoring preserves node state and
        // lets the offending ChainSync session tear down on its next mismatch
        // (connection_lifecycle will drop the peer automatically, no operator
        // restart required).
        {
            let db = self.chain_db.read().await;
            if let Some(imm_point) = db.get_immutable_tip_point() {
                let imm_slot = imm_point.slot().map(|s| s.0).unwrap_or(0);
                if rollback_slot < imm_slot {
                    warn!(
                        rollback_slot,
                        immutable_slot = imm_slot,
                        "Ignoring rollback to point older than immutable tip; \
                         peer is stale or on a divergent chain. Node state preserved."
                    );
                    return true;
                }
            }
        }

        // Classify the rollback event relative to the current ledger tip.
        {
            let ls = self.ledger_state.read().await;
            let ledger_slot = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);

            if rollback_slot == ledger_slot {
                // Already at the rollback point — genuine no-op.
                debug!(
                    rollback_slot,
                    ledger_slot, "Rollback point equals ledger tip, skipping"
                );
                return true;
            }

            if rollback_slot > ledger_slot {
                // The rollback target is AHEAD of the ledger (a restart whose replay
                // stopped short, or a ledger left behind by a rejected block): advance
                // it by replaying the stored blocks, see `bridge_ledger_to_point`.
                let ledger_hash = ls
                    .tip
                    .point
                    .hash()
                    .copied()
                    .unwrap_or(dugite_primitives::hash::Hash32::ZERO);
                drop(ls);
                return self
                    .bridge_ledger_to_point(rollback_point, rollback_slot, ledger_slot, ledger_hash)
                    .await;
            }
        }

        // 1. LedgerSeq fast path (Subsystem 4).
        //
        // If the rollback target is in the live `LedgerSeq` volatile window,
        // restore the entire ledger state in O(n) by reverse-applying the
        // trailing UTxO diffs and replacing non-UTxO state with
        // `seq.tip_state()`.  No snapshot reload, no replay — matches
        // Haskell `LedgerDB.V2.LedgerSeq.rollbackToPoint`.
        //
        // Lock order: ledger_state before ledger_seq (per Node docs).
        {
            let mut ls = self.ledger_state.write().await;
            let mut seq = self.ledger_seq.write().await;
            if let Some(n) = ls.rollback_via_seq(&mut seq, rollback_point) {
                // Publish view after rollback (#651 P2 / #652 P0).
                self.publish_ledger_view(&ls);
                info!(
                    rollback_slot,
                    rolled_back_blocks = n,
                    new_tip_slot = ls.tip.point.slot().map(|s| s.0).unwrap_or(0),
                    "LedgerSeq rollback: restored ledger via in-memory volatile window"
                );
                // Stale fork-tracking ratchet: if we just rolled past where the
                // mempool/forge tip thought we were, the live tip is now correct
                // and downstream callers (mempool TTL sweep, BlockFetch decision)
                // will pick up the new tip on their next iteration.
                return true;
            }
            // Else: fall through to the snapshot-reload slow path.  This
            // happens when:
            //   * The target is older than the seq's anchor (deep rollback
            //     beyond k blocks — protocol-impossible on the honest chain
            //     but already guarded above).
            //   * The seq was just rebuilt from a snapshot at startup and
            //     hasn't accumulated deltas yet (volatile window empty).
            //   * The target hash isn't in the seq (peer is on a divergent
            //     chain — caller's chain selection should reject it).
        }

        // 2. Full-state rollback via snapshot + replay (slow path).
        //
        // Used when the LedgerSeq fast path can't satisfy the rollback (target
        // outside the volatile window).  Restores ALL state fields — nonce
        // accumulators, delegations, rewards, governance, etc. — by loading
        // the best snapshot at or before the rollback point and replaying
        // forward.  O(snapshot_interval).
        {
            // 3. Slow path: reload from snapshot and replay to rollback point.
            //
            // Find the best ledger snapshot at or before the rollback point.
            // Try epoch-numbered snapshots first (newest that's <= rollback_slot),
            // then fall back to the latest snapshot.
            // Pass the ChainDB to verify that candidate snapshots are on the
            // canonical chain — fork snapshots must not be used as rollback
            // base states (they would corrupt UTxO state permanently).
            let adopted = self.adopt_paired_snapshot(rollback_slot).await;
            let best_snapshot = match &adopted {
                PairedSnapshot::Adopted { path, .. } => Some(path.clone()),
                _ => None,
            };
            // The rollback is below the in-memory window (which reaches back
            // to the immutable tip once it has filled) and below every
            // ledger snapshot that has the UTxO set at its tip. Nothing in
            // this process can put the ledger on the selected chain; staying
            // up would leave it on a tip the ChainDB has left, for good.
            if let PairedSnapshot::NoPair = adopted {
                if self.ledger_state.read().await.utxo.utxo_set.has_store() {
                    if !self.drop_refused_blocks().await {
                        return false;
                    }
                    self.halt_for_a_restart(
                        &format!(
                            "Rollback to slot {rollback_slot} is below the in-memory rollback \
                             window, and no ledger snapshot at or before it has a UTxO store \
                             snapshot saved with it."
                        ),
                        "Restart the node: it resumes from the newest ledger snapshot on the \
                         selected chain that pairs with a UTxO store snapshot, or replays from \
                         genesis if there is none (slow; re-importing via \
                         `dugite-node mithril-import` is faster).",
                    );
                    return false;
                }
            }
            if let PairedSnapshot::Failed(e) = &adopted {
                // The store may be part-way through a restore: never label it.
                self.ledger_state
                    .write()
                    .await
                    .utxo
                    .utxo_set
                    .set_store_paired(false);
                self.halt_ledger(
                    &format!(
                        "Restoring the ledger for a rollback to slot {rollback_slot} failed: {e}."
                    ),
                    "The UTxO store's contents are unknown. The next start restores it from \
                     its newest snapshot pair; if that fails too, delete the database and \
                     re-import via `dugite-node mithril-import`.",
                );
                return false;
            }

            if let Some(snapshot_path) = best_snapshot {
                {
                    {
                        let mut ls = self.ledger_state.write().await;
                        let snapshot_slot = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
                        info!(
                            snapshot_slot,
                            utxos = ls.utxo.utxo_set.len(),
                            "Ledger and UTxO store restored to a paired snapshot for rollback"
                        );

                        let replay_from = snapshot_slot;

                        // Replay blocks from snapshot tip to rollback point.
                        // In-memory UTxOs from the snapshot are correct at snapshot_slot;
                        // LSM store has been restored from its matching snapshot.
                        // ApplyOnly mode correctly inserts all outputs without re-running
                        // validation, ensuring the UTxO set is canonical at rollback_slot.
                        let db = self.chain_db.read().await;
                        let mut current_slot = replay_from;
                        let mut replayed = 0u64;
                        // An `ApplyOnly` failure leaves the ledger partially
                        // applied: it is then a state of no chain.
                        let mut apply_failed = false;
                        // Point cursor (slot, hash): steps through same-slot
                        // Byron EBB/main pairs that a slot-only walk skips.
                        let mut current_hash = ls
                            .tip
                            .point
                            .hash()
                            .copied()
                            .unwrap_or(dugite_primitives::hash::Hash32::ZERO);
                        while current_slot < rollback_slot {
                            match db.get_next_block_after_point(
                                dugite_primitives::time::SlotNo(current_slot),
                                &current_hash,
                            ) {
                                Ok(Some((next_slot, next_hash, cbor))) => {
                                    if next_slot.0 > rollback_slot {
                                        break;
                                    }
                                    // Minimal decode: rollback replay uses ApplyOnly
                                    // mode, so witness-set data is never read.
                                    match dugite_serialization::decode_block_minimal_with_byron_epoch_length(&cbor, self.byron_epoch_length) {
                                        Ok(block) => {
                                            if let Err(e) = ls.apply_block(&block, BlockValidationMode::ApplyOnly) {
                                                error!(
                                                    slot = next_slot.0,
                                                    "Ledger apply failed during rollback replay: {e} — aborting replay"
                                                );
                                                apply_failed = true;
                                                break;
                                            }
                                            replayed += 1;
                                            current_slot = next_slot.0;
                                            current_hash = next_hash;
                                        }
                                        Err(e) => {
                                            warn!("Failed to decode block during replay: {e}");
                                            break;
                                        }
                                    }
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    if !self.halt_if_unreadable(&e) {
                                        warn!("Failed to read block during replay: {e}");
                                    }
                                    break;
                                }
                            }
                        }
                        // Defense-in-depth (2026-05-29): the replay loop above
                        // breaks early on the first apply/decode error, which
                        // can leave the ledger far below `rollback_slot` (worst
                        // case: an epoch-0 snapshot whose replay broke
                        // immediately leaves the ledger at genesis).  Returning
                        // `true` here would tell the caller the ledger is at the
                        // rollback point when it is not — the TriggeredFork
                        // caller then applies fork blocks onto a wrong-tip ledger
                        // ("does not connect to tip") and clears the VolatileDB,
                        // an unrecoverable stall.  The primary defence is the
                        // `k`-cap in `VolatileDB::switch_chain` (this snapshot
                        // path is unreachable for in-window forks), but if we
                        // ever land here without reaching the target, report
                        // failure: the ledger now trails the chain, which the
                        // `rollback_slot > ledger_slot` gap-bridge above replays
                        // forward on the next event — recoverable, unlike
                        // `clear_volatile`.
                        let final_slot = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
                        if apply_failed {
                            // The snapshot replaced the ledger wholesale and a
                            // stored block then failed to apply, with no undo:
                            // this ledger is partially applied and the seq
                            // describes another chain. Nothing here can repair
                            // it; the next start recovers from a snapshot.
                            drop(ls);
                            self.halt_ledger(
                                &format!(
                                    "Replaying the stored chain after restoring a snapshot for a \
                                     rollback to slot {rollback_slot} failed to apply a block \
                                     (ledger reached slot {final_slot})."
                                ),
                                "Restart the node: it resumes from the newest ledger snapshot \
                                 on the selected chain.",
                            );
                            return false;
                        }
                        if final_slot < rollback_slot {
                            // The ledger was replaced wholesale and stopped short
                            // (a decode or read error, no partial apply): it is
                            // a state of the chain, but the seq describes the
                            // chain it replaced.
                            self.reanchor_ledger_seq_on(
                                &ls,
                                "rollback via snapshot slow path (incomplete)",
                            )
                            .await;
                            // Publish whatever state we reached so downstream
                            // views are consistent with the ledger.
                            self.publish_ledger_view(&ls);
                            warn!(
                                snapshot_slot,
                                rollback_slot,
                                replayed,
                                final_slot,
                                "Snapshot rollback incomplete: ledger did not reach the \
                                 rollback target (replay broke early). Reporting failure so \
                                 the caller skips fork replay; the ledger trails the chain and \
                                 will be replayed forward on the next event."
                            );
                            return false;
                        }
                        // Publish view after snapshot-load + replay (#651 P2 / #652 P0).
                        self.publish_ledger_view(&ls);
                        info!(
                            snapshot_slot,
                            rollback_slot,
                            replayed,
                            snapshot = %snapshot_path.display(),
                            "Ledger state restored from snapshot and replayed to rollback point"
                        );
                    }
                }
            } else {
                // No canonical ledger snapshot found at or before the rollback
                // target.  Reachable only when:
                //   * No snapshots have been written yet (very early in a
                //     fresh sync), AND
                //   * The rollback target is outside the LedgerSeq volatile
                //     window (the seq fast path above didn't match).
                //
                // Both conditions together imply ChainDB integrity violation
                // or a peer advertising an off-chain target — neither is
                // recoverable by genesis replay (which historically masked
                // these conditions for hours).  Surface the error and let
                // the operator restart from a known-good Mithril import.
                let ledger_slot = self
                    .ledger_state
                    .read()
                    .await
                    .tip
                    .point
                    .slot()
                    .map(|s| s.0)
                    .unwrap_or(0);
                if !self.drop_refused_blocks().await {
                    return false;
                }
                self.halt_for_a_restart(
                    &format!(
                        "Rollback to slot {rollback_slot} (ledger at slot {ledger_slot}) is \
                         below the in-memory rollback window, and no canonical ledger \
                         snapshot is at or before it."
                    ),
                    "Restart the node: it resumes from the newest ledger snapshot on the \
                     selected chain, or replays from genesis if there is none (slow; \
                     re-importing via `dugite-node mithril-import` is faster).",
                );
                return false;
            }
        }

        // #985: reaching here means the snapshot slow path ran — it replaced
        // `ledger_state` wholesale from a snapshot and replayed forward, with
        // no LedgerSeq deltas produced. The seq's anchor and its entire window
        // now describe a chain the ledger is no longer on, so anything
        // reconstructed from them would be a chimera. Re-anchor on the state
        // we actually landed at.
        //
        // Placed after the slow-path block rather than inside it because every
        // failure mode in there returns early; falling through to this point
        // is exactly the "snapshot restored and replayed successfully" case.
        self.reanchor_ledger_seq("rollback via snapshot slow path")
            .await;

        // ── Phase 3: Update chain fragment on rollback ───────────────────────
        //
        // Roll back the chain fragment to the rollback point so that the
        // fragment stays in sync with the ChainDB.  Downstream ChainSync peers
        // that follow our chain are told by the store's own cut
        // (`announce_cut`), or by the next block of the chain switched to.
        {
            let mut fragment = self.chain_fragment.write().await;
            fragment.rollback_to(rollback_point);
        }

        // 3. Re-validate mempool transactions against the rolled-back ledger state.
        //
        // Every INSERT is excluded for the pass (`Mempool::revalidate_atomically`, which follows
        // ouroboros-consensus release-5.4.0.1 `implSyncWithLedger`, `Mempool/Update.hs`
        // L529-692, committing under the state lock at L651-681): the pool goes straight from
        // its old set to the revalidated one. Only the insert is excluded, so a submission
        // validated before the pass and inserted after it is not judged against this ledger
        // (the per-block sweep catches it), and the LedgerSeq fast path above returns without
        // revalidating at all. Draining it first and re-adding afterwards left
        // it empty and open to submissions in between; those filled it to capacity and the
        // re-add, which keeps every valid tx whatever the capacity, then took it past it, again
        // on every slow-path rollback.
        //
        // The pass is one sync window (`Mempool::begin_sync`), opened BEFORE the ledger read it
        // judges against: no submitter judges against the pool, or inserts into it, while the
        // pass prunes it, and the parked ones are woken once, when it ends. The window is not
        // opened for the rollback as a whole (this function can be re-entered for a nested
        // rollback, and a window is not re-entrant): only here, where nothing below re-enters.
        // Lock order: the window, then the ledger read.
        let window = self.mempool.begin_sync().await;
        let pending_count = self.mempool.len();
        // An empty pool needs no pass: its window closes here.
        let window = (pending_count > 0).then_some(window);
        if pending_count > 0 {
            let window = window.expect("opened for a non-empty pool");
            // Owned, so the pass can run on the blocking pool.
            let ledger = self.ledger_state.clone().read_owned().await;
            let ledger_era = self.era_history.read().await.current_era();
            let current_slot = ledger.tip.point.slot().map(|s| s.0).unwrap_or(0);
            // Inject the live safe-zone horizon into the SlotConfig so the
            // post-rollback re-admission path also rejects past-horizon
            // Plutus txs (mirrors Haskell `TimeTranslationPastHorizon`).
            // Without this, a tx admitted before a rollback would silently
            // be re-admitted to the mempool even if its validity bound now
            // crosses the new horizon.
            let slot_config = {
                let mut sc = ledger.slot_config;
                let eh = self.era_history.read().await;
                if let Some(h) =
                    eh.safe_zone_horizon_slot(dugite_primitives::time::SlotNo(current_slot))
                {
                    sc.safe_zone_horizon_slot = Some(h);
                }
                sc
            };
            // A REAPPLY, as Haskell's revalidation is (`revalidateTxsFor'` calls `reapplyTxs`,
            // ouroboros-consensus 5.4.0.1 `Mempool/Impl/Common.hs` L494; the ledger reapplies
            // with `ValidateSuchThat (notElem lblStatic)`, cardano-ledger `Shelley/API/
            // Mempool.hs` L313-318, and Plutus evaluation is `lblStatic`, `Alonzo/Rules/
            // Utxos.hs` L180-182, L418): every state-dependent predicate, Phase-2 only when the
            // Phase-2 basis changed across the rollback (the same rule the post-block sweep
            // follows). The rolled-back ledger's basis is the one the pool stands on from here.
            let rerun_phase2 = {
                let mut recorded = self
                    .mempool_phase2_basis
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                super::record_phase2_basis(&mut recorded, &ledger.epochs.protocol_params)
            };
            let pool = self.mempool.clone();

            // The capacity is recomputed from the rolled-back ledger in the same critical
            // section. Every valid tx is kept whatever it is (`Mempool/Impl/Common.hs`
            // L108-115); a tx rejected here leaves with its in-pool descendants. The pass runs
            // on the blocking pool, so the admission locks it holds never occupy a runtime
            // worker.
            let pass = tokio::task::spawn_blocking(move || {
                let removed = super::forge_snapshot::revalidate_pool_after_rollback(
                    &pool,
                    &window,
                    &ledger,
                    ledger_era,
                    current_slot,
                    &slot_config,
                    rerun_phase2,
                );
                // The pass is over: submitters judge the pool it left, and the parked ones wake.
                drop(window);
                removed
            });
            match pass.await {
                Ok(removed) => {
                    // The pass's own list, cascaded descendants included: a submission
                    // admitted after it must not be counted as a tx it replaced, and a
                    // spending chain that falls with its first tx counts in full.
                    let evicted = removed.len();
                    info!(
                        total = pending_count,
                        revalidated = pending_count.saturating_sub(evicted),
                        evicted,
                        rerun_phase2,
                        "Re-validated mempool txs after rollback"
                    );
                    // The pool changed: the gauges follow now, not at the next block.
                    self.metrics.set_mempool_count(self.mempool.len() as u64);
                    self.metrics.mempool_bytes.store(
                        self.mempool.total_bytes() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                Err(e) => match e.try_into_panic() {
                    Ok(panic) => std::panic::resume_unwind(panic),
                    // Only a runtime shutting down cancels a blocking task.
                    Err(_) => warn!(
                        total = pending_count,
                        "Rollback re-validation of the mempool cancelled (shutdown)"
                    ),
                },
            }
            // The basis stays RECORDED above (its return value is `rerun_phase2` of this pass):
            // `handle_ledger_rollback_boxed` forgets it AFTER this returns, this slow path
            // included, so the next applied block's sweep re-runs Phase-2 once.
        }

        // 4. The tip feed follows the ledger. ChainSync followers follow the store,
        //    which the caller has changed already: a cut announced itself, and after
        //    a switch each follower finds its place when the first block is announced
        //    (the LedgerSeq fast path above tells them nothing either). To roll them
        //    back here would move followers of the current chain for a fork that may
        //    yet be refused.
        self.announce_tip_reset(rollback_point);

        true
    }

    // NOTE: chain_sync_loop and its helper methods (Node::validate_genesis_blocks,
    // Node::extract_slot_from_wrapped_header) were deleted as part of the networking
    // layer rewrite. enable_strict_verification() logic now lives in Node::run()
    // (after replay) and the epoch transition path in apply_blocks_batch().
    // The new connection lifecycle manager (connection_lifecycle.rs) handles
    // per-peer ChainSync/BlockFetch tasks.
    // The free function validate_genesis_blocks() is retained for tests.
    // process_forward_blocks() (the batch application entry point) was deleted: it
    // had no callers and carried a stale copy of the issuer-view selection.

    /// Replay blocks from local storage to catch the ledger up to the chain tip.
    ///
    /// After a Mithril snapshot import, ChainDB contains millions of blocks
    /// but the ledger state starts from genesis. This replays blocks locally
    /// (no network needed).
    ///
    /// Two replay modes:
    /// 1. **Chunk file replay** (fast path): If `immutable/` exists in the
    ///    database directory (left by Mithril import), reads blocks sequentially
    ///    from chunk files. This is ~100x faster than LSM lookups because chunk
    ///    files are laid out sequentially on disk.
    /// 2. **LSM replay** (fallback): Reads blocks by block number from the LSM tree.
    ///    Slower due to random I/O but works when chunk files aren't available.
    ///
    /// Returns `true` when replay pushed LedgerSeq deltas, meaning the caller must
    /// NOT re-anchor afterwards — `reset_anchor` clears the volatile window, which
    /// would throw away the rollback capability the delta replay exists to build
    /// (#1057).
    pub async fn replay_ledger_from_storage(&mut self, shutdown_rx: watch::Receiver<bool>) -> bool {
        let replayed = self.replay_ledger_from_storage_inner(shutdown_rx).await;
        // Replayed blocks cross era transitions without a consumer (#1238).
        self.reconcile_era_history_with_ledger().await;
        replayed
    }

    async fn replay_ledger_from_storage_inner(
        &mut self,
        shutdown_rx: watch::Receiver<bool>,
    ) -> bool {
        // Migrate legacy immutable-replay/ to immutable/ (backwards compat)
        let legacy_dir = self.database_path.join("immutable-replay");
        let immutable_dir = self.database_path.join("immutable");
        if legacy_dir.is_dir() && !immutable_dir.is_dir() {
            debug!("Migrating legacy immutable-replay/ to immutable/");
            if let Err(e) = std::fs::rename(&legacy_dir, &immutable_dir) {
                warn!("Failed to migrate immutable-replay/ to immutable/: {e}");
            }
        }

        // Check for chunk files — ImmutableDB provides permanent historical
        // block storage from Mithril. Chunk files are NOT deleted after replay.
        let chunk_dir = if immutable_dir.is_dir() {
            Some(immutable_dir)
        } else if legacy_dir.is_dir() {
            Some(legacy_dir)
        } else {
            None
        };
        if let Some(ref dir) = chunk_dir {
            let ledger_slot = {
                let ls = self.ledger_state.read().await;
                ls.tip.point.slot().map(|s| s.0).unwrap_or(0)
            };
            // Only replay if the ledger hasn't caught up to the ChainDB's
            // selected tip (the chunk files hold its immutable part).
            let (chaindb_tip_slot, immutable_tip_slot) = {
                let db = self.chain_db.read().await;
                let slot_of =
                    |tip: dugite_primitives::block::Tip| tip.point.slot().map(|s| s.0).unwrap_or(0);
                (slot_of(db.get_tip()), slot_of(db.get_immutable_tip()))
            };
            if ledger_slot < chaindb_tip_slot {
                info!(
                    ledger_slot,
                    chaindb_tip_slot, immutable_tip_slot, "Replaying ledger from chunk files",
                );
                self.replay_from_chunk_files(dir, shutdown_rx.clone()).await;
                if self.ledger_halted().is_some() {
                    // Do not fall through to the LSM replay: it would apply
                    // the blocks past the one the chunk replay stopped at.
                    return false;
                }
                // Don't return — fall through to LSM replay check below.
                // Chunk files from Mithril may not cover blocks that were
                // previously synced by Dugite and flushed to ImmutableDB.
                // The LSM replay path handles those remaining blocks.
            }
        }

        let db_tip = self.chain_db.read().await.get_tip();
        // Lock-free tip-slot read via the published view (#651 P2).
        let ledger_slot = self.view().tip_slot();
        let db_tip_slot = db_tip.point.slot().map(|s| s.0).unwrap_or(0);

        if db_tip_slot <= ledger_slot {
            // #768: ledger tip STRICTLY ahead of the ChainDB tip = the ledger
            // snapshot is ahead of stored blocks (a Mithril import gap, or a
            // pre-#762 stranded DB). Normal (gap fills as peers deliver) — but if
            // it does NOT fill, the apply-stall watchdog (run loop) detects the
            // wedge and exits with an actionable error. Surface the gap at
            // startup so the condition is visible without waiting for the watchdog.
            if ledger_slot > db_tip_slot {
                warn!(
                    ledger_slot,
                    chaindb_tip_slot = db_tip_slot,
                    gap_slots = ledger_slot - db_tip_slot,
                    "Ledger tip is ahead of the ChainDB tip — sync will not advance \
                     until peers backfill the gap. If this persists (no apply progress), \
                     the database is stranded; re-import via `dugite-node mithril-import` (#768)."
                );
            }
            if ledger_slot == db_tip_slot {
                self.pair_utxo_store_at_chain_tip(&db_tip.point).await;
            }
            return false; // Ledger is already caught up (or ahead — see warning above)
        }

        let blocks_behind = db_tip.block_number.0.saturating_sub({
            let ls = self.ledger_state.read().await;
            ls.tip.block_number.0
        });

        // Development only: cap the startup replay. The stored blocks it
        // skips are later applied by the gap-bridge with `ApplyOnly`, without
        // validation, so a node started with this set must not be trusted to
        // judge blocks or produce them.
        let replay_limit: u64 = std::env::var("DUGITE_REPLAY_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(u64::MAX);
        // Tests set the limit for their own task only. Setting the process
        // environment from a test leaked the limit into every other test
        // replaying concurrently in the same `cargo test` process.
        #[cfg(test)]
        let replay_limit = REPLAY_LIMIT_FOR_TEST
            .try_with(|limit| *limit)
            .unwrap_or(replay_limit);
        if blocks_behind > replay_limit {
            warn!(
                blocks_behind,
                replay_limit,
                db_tip_slot,
                ledger_slot,
                "Skipping ledger replay: gap exceeds DUGITE_REPLAY_LIMIT (development \
                 only). The skipped stored blocks will be applied WITHOUT validation; \
                 unset DUGITE_REPLAY_LIMIT for a node that judges or produces blocks."
            );
            return false;
        }

        if blocks_behind > 100_000 {
            info!(blocks_behind, "Replaying blocks (time-based snapshots)",);
        }

        info!(
            ledger_slot,
            db_tip_slot, blocks_behind, "Replaying ledger from ChainDB (LSM mode)",
        );
        self.replay_from_lsm(db_tip, shutdown_rx).await
    }

    /// Fast replay: read blocks sequentially from chunk files.
    ///
    /// Runs in a blocking thread since chunk file I/O and ledger application
    /// are CPU-bound synchronous work.
    ///
    /// The replay starts AFTER the ledger tip's POINT, as cardano-node's
    /// `replayStartingWith` streams the ImmutableDB from the snapshot's point
    /// (`streamAfterPoint`, `StreamFromExclusive`): ouroboros-consensus
    /// `release-ouroboros-consensus-5.4.0.1`, `Storage/LedgerDB/API.hs`
    /// L678-693 and `Storage/ImmutableDB/API.hs` L542-576. The iterator opens
    /// at the start block, found by slot AND hash so a same-slot Byron
    /// EBB/main pair is told apart (`Impl/Iterator.hs` `getSlotInfo`
    /// L296-345), and steps past it (L189-195). A slot alone cannot do that:
    /// with the tip at an EBB at slot S, the main block at S must be applied,
    /// and with the tip at the slot-0 genesis EBB, that EBB must not be.
    /// See [`ChunkReplayStart`].
    ///
    /// A block that does not reapply halts the node: reapplying a block to
    /// the state it was applied to "can't possibly fail"
    /// (`Ledger/Abstract.hs` L128-137), and the LedgerDB has no recovery path
    /// for one that does (`LedgerDB/API.hs` L689-693 makes a start block that
    /// is gone a critical invariant violation). So does a start point that is
    /// not in the chunk files. Neither saves a ledger snapshot: an `ApplyOnly`
    /// apply that failed part-way leaves the ledger part-changed, with no
    /// journal to undo it.
    pub(crate) async fn replay_from_chunk_files(
        &self,
        replay_dir: &std::path::Path,
        shutdown_rx: watch::Receiver<bool>,
    ) -> ChunkReplayCounts {
        let ledger_state = self.ledger_state.clone();
        let database_path = self.database_path.clone();
        let halt = self.ledger_halt.subscribe();
        let replay_dir = replay_dir.to_path_buf();
        let bel = self.byron_epoch_length;
        let metrics = self.metrics.clone();

        let chaindb_tip_slot = self
            .chain_db
            .read()
            .await
            .get_tip()
            .point
            .slot()
            .map(|s| s.0)
            .unwrap_or(0);
        #[cfg(test)]
        let step = REPLAY_STEP_FOR_TEST.try_with(Clone::clone).ok();
        let result = tokio::task::spawn_blocking(move || {
            let start = std::time::Instant::now();
            let mut counts = ChunkReplayCounts::default();
            let mut last_log = std::time::Instant::now();
            // Issue #695: chunk replay produces no intermediate snapshots;
            // a single save fires after the loop exits.

            // The ledger tip: the replay applies every block after it.
            let (mut start_at, search_from_slot) = {
                let ls = ledger_state.blocking_read();
                info!(
                    ledger_tip = %ls.tip,
                    utxos = ls.utxo.utxo_set.len(),
                    "Chunk replay starting",
                );
                let start_at = ChunkReplayStart::new(&ls.tip);
                (start_at, ls.tip.point.slot().map(|s| s.0).unwrap_or(0))
            };

            // Disable address index and full stake rebuild during replay.
            // Address index is never queried during replay, and the O(n)
            // retain per remove is expensive. Both are rebuilt at the end.
            // Incremental stake tracking is correct during sequential replay.
            {
                let mut ls = ledger_state.blocking_write();
                ls.utxo.utxo_set.set_indexing_enabled(false);
                ls.utxo.utxo_set.set_wal_enabled(false); // WAL disabled during replay for speed
                ls.epochs.needs_stake_rebuild = false;
            }

            // The tip slot starts the chunk search (#502): when the gap is
            // small (typical after Mithril import), it binary-searches the
            // chunk list rather than iterating every entry from genesis just
            // to find ~20 blocks to apply.
            let result = crate::mithril::replay_from_chunk_files(&replay_dir, search_from_slot, bel, |cbor| {
                // The block before this one is done. A replay from genesis has no
                // snapshot to go on from, so a supervisor must not end it.
                #[cfg(test)]
                if let Some(step) = &step {
                    step("chunks");
                }
                metrics.record_progress();
                // Check shutdown every 1000 blocks
                let seen = counts.applied + counts.skipped;
                if seen.is_multiple_of(1000) && *shutdown_rx.borrow() {
                    info!("Shutdown requested during chunk replay at block {seen}");
                    return Err(anyhow::anyhow!("shutdown requested"));
                }

                // Minimal decode: chunk replay always uses ApplyOnly mode.
                // Skipping witness-set parsing is the primary replay speedup:
                // the witness set (vkey witnesses, scripts, redeemers, Plutus
                // data) is the largest per-tx allocation and is never read by
                // the ledger during ApplyOnly block application.
                match dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                    cbor, bel,
                ) {
                    Ok(block) => {
                        // Skip the blocks up to and including the ledger tip.
                        if !start_at.admits(&block)? {
                            counts.skipped += 1;
                            return Ok(());
                        }

                        let mut ls_guard = ledger_state.blocking_write();
                        let tip_before = ls_guard.tip.clone();
                        if let Err(e) =
                            ls_guard.apply_block(&block, BlockValidationMode::ApplyOnly)
                        {
                            return Err(ChunkReplayHalt::ApplyFailed {
                                slot: block.slot().0,
                                hash: block.hash().to_hex(),
                                block_no: block.block_number().0,
                                ledger_tip: tip_before.to_string(),
                                error: e.to_string(),
                            }
                            .into());
                        }
                        counts.applied += 1;

                        if last_log.elapsed().as_secs() >= 5 {
                            let elapsed = start.elapsed().as_secs_f64();
                            let speed = counts.applied as f64 / elapsed;
                            let slot = ls_guard.tip.point.slot().map(|s| s.0).unwrap_or(0);
                            let utxos = ls_guard.utxo.utxo_set.len();
                            let pct = if chaindb_tip_slot > 0 {
                                slot as f64 / chaindb_tip_slot as f64 * 100.0
                            } else {
                                0.0
                            };
                            // Update Prometheus metric so TUI/monitoring can track replay progress
                            metrics.set_sync_progress(pct);
                            metrics.set_slot(slot);
                            metrics.set_block_number(ls_guard.tip.block_number.0);
                            metrics.set_epoch(ls_guard.epoch.0);
                            info!(
                                progress = format_args!("{pct:>6.2}%"),
                                blocks = counts.applied,
                                slot,
                                speed = format_args!("{speed:.0} blk/s"),
                                utxos,
                                "Replay",
                            );
                            last_log = std::time::Instant::now();
                        }

                        // Issue #695: no snapshots during chunk-file
                        // replay. Mirrors Haskell cardano-node, which
                        // does not launch the snapshot background task
                        // until `replayStartingWith` returns. The
                        // existing post-loop save (below) writes a
                        // single snapshot once replay completes.
                    }
                    Err(e) => {
                        // #680 diagnostic: dump exact slice characteristics
                        // so we can compare against the probe_block tool.
                        let first16: String = cbor
                            .iter()
                            .take(24)
                            .map(|b| format!("{b:02x}"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        // #1344: the chunk reader only hands over a slice it
                        // knows is a block (the secondary index lists it, or
                        // the probe decoded it). One that then fails to
                        // decode is a block of the chain this node cannot
                        // read; stepping over it would apply every later
                        // block to a ledger missing this one. Haskell's
                        // ImmutableDB treats it as corruption
                        // (`ChunkErrRead`), so stop.
                        return Err(crate::mithril::BlockDecodeFailed(format!(
                            "{e} (slice_len={} first24={first16})",
                            cbor.len()
                        ))
                        .into());
                    }
                }
                Ok(())
            });

            match &result {
                Ok(total) => {
                    let elapsed = start.elapsed().as_secs_f64();
                    let speed = if elapsed > 0.0 {
                        counts.applied as f64 / elapsed
                    } else {
                        0.0
                    };
                    info!(
                        "Replay       complete ({} blocks in {}s, {} applied, {} skipped, {} blk/s)",
                        total, elapsed as u64, counts.applied, counts.skipped, speed as u64,
                    );
                    if let ChunkReplayStart::Seeking { tip } = &start_at {
                        // Every block in the chunk files is at or below the
                        // ledger tip's slot: the tip is past them (in the
                        // VolatileDB, or in a chunk not yet written), and
                        // there is nothing to apply here.
                        info!(
                            ledger_tip = %tip,
                            skipped = counts.skipped,
                            "Chunk replay: the ledger tip is past the last block in the chunk \
                             files; nothing to apply from them",
                        );
                    }
                    // Update metrics with final replay state — include all
                    // counters so governance/state metrics are available
                    // immediately without requiring a node restart (#329).
                    let ls = ledger_state.blocking_read();
                    let slot = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
                    metrics.set_slot(slot);
                    metrics.set_block_number(ls.tip.block_number.0);
                    metrics.set_epoch(ls.epoch.0);
                    metrics.set_utxo_count(ls.utxo.utxo_set.len() as u64);
                    metrics
                        .set_governance_snapshot(&super::governance_snapshot_from_ledger(&ls));
                }
                Err(e) => {
                    // "shutdown requested" is not an error — it's a normal
                    // interruption when Ctrl+C is pressed during replay.
                    let msg = e.to_string();
                    if msg.contains("shutdown") {
                        warn!("Chunk-file replay interrupted: {e}");
                    } else {
                        error!(
                            applied = counts.applied,
                            skipped = counts.skipped,
                            "Chunk-file replay failed: {e}"
                        );
                    }
                }
            }

            // A block that failed to apply may have changed part of the
            // ledger (`ApplyOnly` keeps no journal), and a start point that
            // is not in the chunk files leaves nothing worth keeping: the
            // node halts, and nothing of this state may reach a snapshot.
            if let Err(e) = &result {
                if e.downcast_ref::<ChunkReplayHalt>().is_some() {
                    let mut ls = ledger_state.blocking_write();
                    ls.utxo.utxo_set.set_wal_enabled(true);
                    ls.utxo.utxo_set.set_indexing_enabled(true);
                    return (result, counts);
                }
            }

            // Re-enable address indexing and rebuild the index
            {
                let mut ls = ledger_state.blocking_write();
                ls.utxo.utxo_set.set_wal_enabled(true); // Re-enable WAL after replay
                ls.utxo.utxo_set.set_indexing_enabled(true);
                info!("Post-replay: rebuilding address index");
                ls.utxo.utxo_set.rebuild_address_index();
                metrics.record_progress();
                // Rebuild stake distribution from the full UTxO set to correct any
                // residual state from the pre-replay snapshot. After this single
                // rebuild, incremental tracking is accurate and needs_stake_rebuild
                // self-disables at the next epoch boundary.
                info!("Post-replay: rebuilding stake distribution");
                ls.epochs.needs_stake_rebuild = true;
                ls.rebuild_stake_distribution();
                // Recompute pool_stake for all mark/set/go snapshots using the
                // freshly rebuilt stake_distribution and current reward_accounts.
                info!("Post-replay: recomputing snapshot pool stakes");
                ls.recompute_snapshot_pool_stakes();
                metrics.record_progress();
                debug!("Rebuilt address index, stake distribution, and snapshot pool stakes after chunk replay");
            }

            // Save final snapshot (write lock to flush UTxO store — no WAL)
            {
                let mut ls = ledger_state.blocking_write();
                info!("Post-replay: saving ledger and UTxO store snapshots");
                // Not borrowed any longer: a failure in the save sets it.
                let halted = halt.borrow().clone();
                if let Some(reason) = halted {
                    warn!("No snapshot after the replay, the node is halting: {reason}");
                } else if let Err(e) = super::epoch::save_snapshot_files(&mut ls, &database_path) {
                    error!("Failed to save ledger snapshot after replay: {e}");
                }
            }
            metrics.record_progress();
            info!("Post-replay: initialization complete");

            (result, counts)
        })
        .await;

        let (result, counts) = match result {
            Ok((result, counts)) => (Ok(result), counts),
            Err(e) => (Err(e), ChunkReplayCounts::default()),
        };
        match result {
            // The panic can have left part of a block in the ledger. After a
            // failure of the UTxO store the node is halting for that already.
            Err(e) if self.ledger_halted().is_none() => self.halt_ledger(
                &format!("The startup chunk replay stopped in the middle of its work: {e}."),
                "Restart the node: it starts again from the newest snapshot pair.",
            ),
            Err(_) => {}
            // A block that does not reapply, or a ledger tip the chunk files
            // do not hold: the ledger cannot be brought to the chain's tip.
            Ok(Err(e)) if e.downcast_ref::<ChunkReplayHalt>().is_some() => {
                let halt = e
                    .downcast_ref::<ChunkReplayHalt>()
                    .expect("checked by the guard");
                self.halt_ledger(
                    &format!("The startup chunk replay cannot continue: {e}."),
                    halt.remedy(),
                );
            }
            // A chunk that does not hold the blocks it should: the ledger
            // stopped at the last block before it. Halt rather than let the
            // later replay and the live sync run on a ledger missing a block
            // of the chain (#1344).
            Ok(Err(e))
                if e.downcast_ref::<crate::mithril::ChunkCorruption>()
                    .is_some() =>
            {
                let corruption = e
                    .downcast_ref::<crate::mithril::ChunkCorruption>()
                    .expect("checked by the guard");
                self.halt_ledger(
                    &format!("The Mithril chunk files cannot be replayed: {e}."),
                    corruption.remedy(),
                );
            }
            Ok(_) => {}
        }

        // Issue #742 defense-in-depth: publish the post-chunk-replay view so
        // that per-peer forecast-park tasks see the updated tip immediately.
        // Primary publish happens at the Node::run replay→live handover; this
        // ensures coverage for future callers that skip that step.
        self.publish_view_now().await;
        counts
    }

    /// Fallback replay: read blocks from ChainDB using slot-based iteration.
    ///
    /// Uses `get_next_block_after_slot()` which queries both ImmutableDB and
    /// VolatileDB, making it correct after restart even when blocks have been
    /// flushed from the VolatileDB WAL into ImmutableDB chunk files.
    ///
    /// The previous implementation used `get_block_by_number()` (block-number
    /// index) which only queried the VolatileDB in-memory index.  After a
    /// clean restart the VolatileDB WAL is empty, so any blocks that had been
    /// flushed to ImmutableDB were invisible to the replay — resulting in
    /// "Block not found in ChainDB during replay block_no=NNNN" and 0 blocks
    /// applied, leaving the ledger stuck at the fork snapshot tip.
    /// Returns `true` when it pushed LedgerSeq deltas — see
    /// [`Self::replay_ledger_from_storage`].
    async fn replay_from_lsm(
        &mut self,
        db_tip: dugite_primitives::block::Tip,
        shutdown_rx: watch::Receiver<bool>,
    ) -> bool {
        let start = std::time::Instant::now();
        let mut replayed = 0u64;
        let mut last_log = std::time::Instant::now();

        // `Node::new` started the ledger from a snapshot whose tip the
        // ChainDB places on the selected chain, so the replay below connects;
        // a snapshot on a dead fork is never a start point.

        // Validate the VolatileDB only against a store known to hold the UTxO
        // set at the ledger tip: restored from its paired snapshot when the
        // node opened. Otherwise the store may
        // be ahead of the ledger (a crash past the last ledger snapshot, or a
        // store snapshot from before they carried their tip), and validating
        // would reject honest blocks whose inputs it has already spent. Those
        // blocks are re-applied with `ApplyOnly`, which converges an ahead
        // store, as before startup validation existed.
        let can_validate_volatile = self
            .ledger_state
            .read()
            .await
            .utxo
            .utxo_set
            .store_is_paired();

        // Determine the slot range to replay: from the current ledger tip to
        // the ChainDB tip.  Use slots rather than block numbers — block numbers
        // are only indexed in the VolatileDB (which is empty after restart),
        // but slot-based lookup (get_next_block_after_slot) queries both
        // ImmutableDB and VolatileDB and so works correctly at all times.
        let (start_slot, end_slot) = {
            let mut ls = self.ledger_state.write().await;
            ls.utxo.utxo_set.set_indexing_enabled(false);
            ls.utxo.utxo_set.set_wal_enabled(false); // WAL disabled during replay for speed
            ls.epochs.needs_stake_rebuild = false;
            let start = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
            let end = db_tip.point.slot().map(|s| s.0).unwrap_or(0);
            (start, end)
        };

        if start_slot >= end_slot {
            info!(
                start_slot,
                end_slot, "LSM replay: nothing to replay (ledger tip >= ChainDB tip)"
            );
        } else {
            info!(
                ledger_slot = start_slot,
                db_tip_slot = end_slot,
                blocks_behind = {
                    // Rough estimate — block_number not available until we replay.
                    // Lock-free read via the published view (#651 P2).
                    db_tip
                        .block_number
                        .0
                        .saturating_sub(self.view().tip.block_number.0)
                },
                "Replaying ledger from ChainDB (slot-based)",
            );
        }

        // #1057 — REPLAY THE VOLATILE CHAIN AS DELTAS, NOT IN BULK.
        //
        // cardano-node's LedgerDB comes up anchored at the immutable tip with the
        // volatile chain re-pushed as individually rollback-able states (V2.hs snapshots
        // `anchorHandle`, then init `pruneToImmTipOnly`s and chain selection re-pushes).
        // dugite's bulk replay moves `ledger_state` with no deltas at all, and the
        // `reanchor_ledger_seq` that follows sets the anchor to the replayed TIP — so a
        // restart came up unable to roll back anywhere, and a chain diverging at genesis
        // stayed unreachable however long the peer's chain was.
        //
        // Scoped to "nothing has been flushed to the ImmutableDB", which is precisely
        // the regime where the entire chain is inside k of genesis. Two consequences
        // make this the whole fix rather than a special case of one:
        //   * the block count is bounded by k, so pushing every delta is cheap and
        //     needs no tail arithmetic or mid-loop mode switch;
        //   * `Node::new` starts, in this regime, only from genesis or from a snapshot
        //     k blocks below the tip (`start_point`), and the LedgerSeq is anchored
        //     at that start — nothing needs re-anchoring first, and every block
        //     within k of the tip is above the anchor.
        // Above k, the immutable tip exists, bulk replay is correct, and the anchor it
        // lands on is the same one upstream would have.
        let delta_replay = self
            .chain_db
            .read()
            .await
            .get_immutable_tip_point()
            .is_none();
        let mut pushed_deltas = false;
        if delta_replay && start_slot < end_slot {
            info!(
                start_slot,
                end_slot,
                "ImmutableDB is empty, so the whole chain is within k of genesis: \
                 replaying it through the LedgerSeq delta path to keep every block \
                 above the start point rollback-able, as cardano-node does."
            );
        }

        // Blocks above the immutable tip have not been validated by THIS start
        // of the process: they may be ones a previous run rejected (an invalid
        // block is stored before it is applied, as the selected-chain tip), or
        // ones it stored and never applied (a crash between the two). Haskell
        // re-runs chain selection over the VolatileDB at startup with full
        // validation (`ChainSel.initialChainSelection` → `chainSelection'` →
        // `validateCandidate`, ouroboros-consensus 4.2.1.0 `82ecba32`), recording
        // invalid blocks and keeping the chain at the last valid one. Replay
        // does the same: once it reaches the VolatileDB it applies every block
        // with `ValidateAll`, pushing a delta per block so a rejected block can
        // be undone, and stops at the first rejected one.
        let mut validating_volatile = false;
        // Set once the replay has reached the VolatileDB, whether or not the
        // ledger rules can validate it: the header check does not need the store.
        let mut volatile_reached = false;
        let trusted = std::env::var("DUGITE_TRUSTED_CATCHUP")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        // Set once the validated volatile blocks are being pushed onto a
        // re-anchored LedgerSeq, which the caller then keeps.
        let mut keep_volatile_window = false;
        let mut current_slot = start_slot;
        // Point cursor: steps through same-slot Byron EBB/main pairs that a
        // slot-only walk skips.  Origin/unknown hashes fall back to the
        // slot-based lookup inside ChainDB.
        let mut current_hash = {
            let ls = self.ledger_state.read().await;
            ls.tip
                .point
                .hash()
                .copied()
                .unwrap_or(dugite_primitives::hash::Hash32::ZERO)
        };
        // The header check needs the views of the epochs before the tip's too, which
        // only a ledger in them can give.
        let mut published_epoch = {
            let ls = self.ledger_state.read().await;
            self.header_shadow.publish(&ls);
            ls.epoch
        };
        loop {
            // Check shutdown every 1000 blocks
            if replayed.is_multiple_of(1000) && replayed > 0 && *shutdown_rx.borrow() {
                // A halt stops the replay through the same signal, and can come
                // from a reader beside it. Nothing is saved after one.
                if let Some(reason) = self.ledger_halted() {
                    warn!(replayed, "Replay stopped, the node is halting: {reason}");
                    break;
                }
                info!(
                    replayed,
                    current_slot, "Shutdown requested during LSM replay, saving snapshot"
                );
                let mut ls = self.ledger_state.write().await;
                if let Err(e) = super::epoch::save_snapshot_files(&mut ls, &self.database_path) {
                    warn!("Failed to save snapshot on shutdown: {e}");
                }
                break;
            }

            let (block_data, next_is_volatile) = {
                let db = self.chain_db.read().await;
                let next = db.get_next_block_after_point(
                    dugite_primitives::time::SlotNo(current_slot),
                    &current_hash,
                );
                let volatile = matches!(
                    &next,
                    Ok(Some((_, h, _))) if db.get_volatile_block_meta(h).is_some()
                );
                (next, volatile)
            };

            match block_data {
                Ok(Some((next_slot, next_hash, cbor))) => {
                    // Stop once we have replayed up to and including the target slot.
                    if next_slot.0 > end_slot {
                        break;
                    }

                    if next_is_volatile {
                        volatile_reached = true;
                    }
                    if next_is_volatile && !validating_volatile && can_validate_volatile {
                        validating_volatile = true;
                        // The window has to start at the state the volatile
                        // blocks are applied to, so a rejected one can be undone
                        // from it. In the delta regime it already does (every
                        // block so far was pushed); otherwise the seq is still
                        // anchored where `Node::new` left it.
                        if !delta_replay {
                            // The window is kept after the replay. The replay
                            // started from a snapshot at least k blocks below the
                            // tip, or on the ImmutableDB (`start_point`), and the
                            // VolatileDB holds at least k blocks, so the window
                            // covers every rollback within k: a fork switch below
                            // the startup tip is served in memory. Haskell gives
                            // the same guarantee by coming up at the immutable tip
                            // and re-pushing the volatile chain, but dugite's
                            // anchor is a state it computed, never one rebuilt
                            // from deltas. Its anchor must therefore be the
                            // finished state at this point, so the stake rebuild
                            // the replay otherwise does at its end happens here;
                            // the volatile blocks then track stake as live
                            // applies do.
                            {
                                let mut ls = self.ledger_state.write().await;
                                tokio::task::block_in_place(|| {
                                    ls.epochs.needs_stake_rebuild = true;
                                    ls.rebuild_stake_distribution();
                                    ls.recompute_snapshot_pool_stakes();
                                });
                                self.header_shadow.publish_recomputed(&ls);
                            }
                            self.reanchor_ledger_seq("startup replay reached the VolatileDB")
                                .await;
                            keep_volatile_window = true;
                        }
                        info!(
                            slot = next_slot.0,
                            "Replay reached the VolatileDB: validating its blocks in full, \
                             as cardano-node's initial chain selection does"
                        );
                    }
                    let validate = validating_volatile;

                    // ApplyOnly never reads the witness set, so it decodes
                    // minimally; ValidateAll needs the full block (#738).
                    let decoded = if validate {
                        dugite_serialization::decode_block_with_byron_epoch_length(
                            &cbor,
                            self.byron_epoch_length,
                        )
                    } else {
                        dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                            &cbor,
                            self.byron_epoch_length,
                        )
                    };
                    match decoded {
                        Ok(block) => {
                            // A VolatileDB block is stored before its body hash
                            // is checked. A Shelley-based body that is not the
                            // one its header commits to must not be applied
                            // under the honest hash; drop the copy (the hash
                            // stays adoptable) and keep the chain at its parent.
                            // A Byron main block's body must match its header's
                            // body proof (`abobMatchesBody`) the same way.
                            if validate
                                && (block.era.is_shelley_based()
                                    || crate::node::byron_body_proof_check(&block).is_some())
                                && !crate::node::body_bound_to_header(&block)
                            {
                                let parent_point = self.ledger_state.read().await.tip.point.clone();
                                error!(
                                    slot = next_slot.0,
                                    hash = %next_hash.to_hex(),
                                    "Replay: VolatileDB block body does not match its header \
                                     — discarding the stored copy, chain kept at its parent"
                                );
                                self.discard_unbound_copy(
                                    next_hash,
                                    &parent_point,
                                    crate::node::WrongEraCulprit::StoredBytes(&cbor),
                                )
                                .await;
                                break;
                            }
                            // Looked up before the ledger lock is taken.
                            let check_header = volatile_reached && !trusted;
                            let tip_is_ebb =
                                volatile_reached && self.tip_is_byron_ebb_for(&block).await;
                            let mut ls = self.ledger_state.write().await;
                            if validate {
                                self.ensure_failed_apply_is_undoable(&ls).await;
                            }
                            let block_no = ls.tip.block_number.0 + 1;
                            let mut delta_opt = None;
                            // The check reads nothing from the UTxO store, so it runs
                            // for every VolatileDB block whether or not the store is
                            // paired (an unpaired store only rules out the LEDGER
                            // rules); only `DUGITE_TRUSTED_CATCHUP` opts out.
                            // A block that does not extend the ledger tip is judged
                            // against the wrong parent state (the nonce across an
                            // epoch, the counters, the stake): an earlier ApplyOnly
                            // failure only warns, so the ledger can trail the walk.
                            // That is not the block's fault: stop, reject nothing.
                            // (Origin: the first block extends genesis.)
                            if volatile_reached
                                && ls.tip.point != Point::Origin
                                && ls.tip.point.hash() != Some(block.prev_hash())
                            {
                                warn!(
                                    slot = next_slot.0,
                                    hash = %next_hash.to_hex(),
                                    "Replay: stored block does not extend the ledger tip — \
                                     stopping, nothing rejected"
                                );
                                break;
                            }
                            if check_header {
                                // Full header validation, as for a peer block on the
                                // live path and as Haskell's `initialChainSelection`
                                // does for every block it has not applied before
                                // (`ApplyVal` runs `validateHeader`,
                                // ouroboros-consensus 5.4.0.1 `Ledger/Extended.hs`
                                // L296-302): era tag, block-number continuity, VRF,
                                // leader threshold, KES and opcert, against the
                                // state of the block's parent. A stored block is
                                // untrusted until validated: one a previous run
                                // rejected, or stored and never applied, must not take
                                // the chain by a bad header. Nothing has been applied
                                // yet, so there is nothing to undo.
                                if let Err(e) = self.validate_stored_header(&ls, &block, tip_is_ebb)
                                {
                                    let parent_point = ls.tip.point.clone();
                                    drop(ls);
                                    error!(
                                        slot = next_slot.0,
                                        hash = %next_hash.to_hex(),
                                        "Replay: VolatileDB block failed header validation: \
                                         {e} — chain kept at its parent"
                                    );
                                    self.reject_stored_block_header(
                                        &block,
                                        &cbor,
                                        &e,
                                        &parent_point,
                                        "startup replay: header validation failed",
                                    )
                                    .await;
                                    break;
                                }
                            } else if volatile_reached {
                                // `DUGITE_TRUSTED_CATCHUP` opts out of the header
                                // crypto, never of the envelope's block-number
                                // continuity: a stored block must not take the chain
                                // by an inflated number.
                                if let Err(e) = ls.check_block_no(&block, tip_is_ebb) {
                                    let parent_point = ls.tip.point.clone();
                                    drop(ls);
                                    error!(
                                        slot = next_slot.0,
                                        hash = %next_hash.to_hex(),
                                        "Replay: VolatileDB block has the wrong block number: \
                                         {e} — chain kept at its parent"
                                    );
                                    self.reject_stored_block(
                                        &block,
                                        &cbor,
                                        &e,
                                        &parent_point,
                                        "startup replay: block number check failed",
                                    )
                                    .await;
                                    break;
                                }
                                // Nor of the checkpoints, the next envelope check.
                                if let Err(e) = self
                                    .consensus
                                    .validate_if_checkpoint(block.block_number().0, block.hash())
                                {
                                    let parent_point = ls.tip.point.clone();
                                    drop(ls);
                                    error!(
                                        slot = next_slot.0,
                                        hash = %next_hash.to_hex(),
                                        "Replay: VolatileDB block contradicts a checkpoint: \
                                         {e} — chain kept at its parent"
                                    );
                                    self.reject_stored_block_header(
                                        &block,
                                        &cbor,
                                        &e,
                                        &parent_point,
                                        "startup replay: checkpoint mismatch",
                                    )
                                    .await;
                                    break;
                                }
                            }
                            if validate {
                                ls.phase2_apply_horizon =
                                    if block.era >= dugite_primitives::era::Era::Babbage {
                                        let pre_tip = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
                                        self.era_history.read().await.phase2_apply_horizon_slot(
                                            dugite_primitives::time::SlotNo(pre_tip),
                                        )
                                    } else {
                                        None
                                    };
                                match tokio::task::block_in_place(|| {
                                    ls.apply_block_with_delta(
                                        &block,
                                        BlockValidationMode::ValidateAll,
                                    )
                                }) {
                                    Ok(delta) => delta_opt = Some(delta),
                                    Err(e) => {
                                        {
                                            let seq = self.ledger_seq.read().await;
                                            crate::node::undo_failed_block_apply(
                                                &mut ls, &seq, next_slot, &next_hash,
                                            );
                                        }
                                        let parent_point = ls.tip.point.clone();
                                        drop(ls);
                                        error!(
                                            slot = next_slot.0,
                                            hash = %next_hash.to_hex(),
                                            "Replay: VolatileDB block failed ledger validation: \
                                             {e} — chain kept at its parent"
                                        );
                                        self.reject_stored_block(
                                            &block,
                                            &cbor,
                                            &e,
                                            &parent_point,
                                            "startup replay: ledger apply failed",
                                        )
                                        .await;
                                        break;
                                    }
                                }
                            } else if delta_replay {
                                // #1057: in the delta regime every replayed block must
                                // also land in the LedgerSeq, so the anchor stays where
                                // it is (Origin) and the chain remains rollback-able.
                                // Same mode — ApplyOnly — so this changes what is
                                // RECORDED about the replay, never its result.
                                match ls
                                    .apply_block_with_delta(&block, BlockValidationMode::ApplyOnly)
                                {
                                    Ok(delta) => delta_opt = Some(delta),
                                    Err(e) => {
                                        warn!(slot = next_slot.0, "Replay ledger apply failed: {e}")
                                    }
                                }
                            } else if let Err(e) =
                                ls.apply_block(&block, BlockValidationMode::ApplyOnly)
                            {
                                warn!(slot = next_slot.0, "Replay ledger apply failed: {e}");
                            }
                            if published_epoch != ls.epoch {
                                self.header_shadow.publish(&ls);
                                published_epoch = ls.epoch;
                            }
                            replayed += 1;
                            #[cfg(test)]
                            let _ = REPLAY_STEP_FOR_TEST.try_with(|step| step("ChainDB"));
                            self.metrics.record_progress();
                            current_slot = next_slot.0;
                            current_hash = next_hash;

                            if last_log.elapsed().as_secs() >= 5 {
                                let elapsed = start.elapsed().as_secs_f64();
                                let speed = replayed as f64 / elapsed;
                                let pct = if end_slot > start_slot {
                                    (next_slot.0 - start_slot) as f64
                                        / (end_slot - start_slot) as f64
                                        * 100.0
                                } else {
                                    100.0
                                };
                                // Update Prometheus metric so TUI/monitoring can track replay progress
                                self.metrics.set_sync_progress(pct);
                                self.metrics.set_slot(next_slot.0);
                                self.metrics.set_block_number(block_no);
                                self.metrics.set_epoch(ls.epoch.0);
                                info!(
                                    progress = format_args!("{pct:>6.2}%"),
                                    slot = next_slot.0,
                                    end_slot,
                                    speed = format_args!("{speed:.0} blk/s"),
                                    utxos = ls.utxo.utxo_set.len(),
                                    "Replay",
                                );
                                last_log = std::time::Instant::now();
                            }

                            // Issue #695: no snapshots during LSM
                            // replay. Mirrors Haskell behavior — the
                            // background snapshot task is not active
                            // during replay. The existing post-loop
                            // save (below) produces a single snapshot
                            // once replay completes.

                            // Lock order per `Node`'s own docs: ledger_state is
                            // released BEFORE ledger_seq is taken.
                            drop(ls);
                            if let Some(delta) = delta_opt {
                                let mut seq = self.ledger_seq.write().await;
                                seq.push(delta);
                                // Outside the #1057 delta regime these deltas exist
                                // only so a rejected volatile block can be undone;
                                // the caller still re-anchors after the post-replay
                                // stake rebuild below, which they do not record.
                                if delta_replay {
                                    pushed_deltas = true;
                                }
                            }
                        }
                        Err(e) if validating_volatile => {
                            // Skipping it would hand its child a parent the
                            // ledger never applied: the child then fails to
                            // connect, and its honest hash would be cached
                            // invalid. The bytes are not the block (a decoded
                            // block was stored), so remove them and stop here,
                            // as for any stored copy that is not the block
                            // its hash names.
                            let parent_point = self.ledger_state.read().await.tip.point.clone();
                            warn!(
                                slot = next_slot.0,
                                hash = %next_hash.to_hex(),
                                "Replay: stored VolatileDB block does not decode: {e} — \
                                 discarding the copy, chain kept at its parent"
                            );
                            self.discard_unbound_copy(
                                next_hash,
                                &parent_point,
                                crate::node::WrongEraCulprit::StoredBytes(&cbor),
                            )
                            .await;
                            break;
                        }
                        Err(e) => {
                            warn!(
                                slot = next_slot.0,
                                "Failed to decode block during replay: {e}"
                            );
                            // Advance past the undecodable block to avoid an
                            // infinite loop.
                            current_slot = next_slot.0;
                            current_hash = next_hash;
                        }
                    }
                }
                Ok(None) => {
                    // No more blocks after current_slot — replay complete.
                    break;
                }
                Err(e) => {
                    warn!(
                        current_slot,
                        "Failed to read from ChainDB during replay: {e}"
                    );
                    break;
                }
            }
        }

        let elapsed = start.elapsed().as_secs_f64();
        let speed = if elapsed > 0.0 {
            replayed as f64 / elapsed
        } else {
            0.0
        };
        info!(
            blocks = replayed,
            elapsed_secs = elapsed as u64,
            speed = format_args!("{} blk/s", speed as u64),
            "Replay complete",
        );

        // Update metrics with final replay state so they reflect the true
        // ledger position immediately (the progress ticker only fires every
        // 5 seconds and may miss the final state for short replays).
        {
            let ls = self.ledger_state.read().await;
            let slot = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
            self.metrics.set_slot(slot);
            self.metrics.set_block_number(ls.tip.block_number.0);
            self.metrics.set_epoch(ls.epoch.0);
        }

        if !*shutdown_rx.borrow() {
            self.pair_utxo_store_at_chain_tip(&db_tip.point).await;
        }

        // Re-enable WAL and address indexing after replay
        {
            let mut ls = self.ledger_state.write().await;
            ls.utxo.utxo_set.set_wal_enabled(true);
            ls.utxo.utxo_set.set_indexing_enabled(true);
            ls.utxo.utxo_set.rebuild_address_index();
            // Rebuild stake distribution from the full UTxO set to correct any
            // residual state from the pre-replay snapshot. After this single
            // rebuild, incremental tracking is accurate and needs_stake_rebuild
            // self-disables at the next epoch boundary. With the volatile
            // window kept, it was done at the window's anchor instead: doing
            // it again here would change the tip state without a delta.
            if !keep_volatile_window {
                ls.epochs.needs_stake_rebuild = true;
                ls.rebuild_stake_distribution();
                // Recompute pool_stake for all mark/set/go snapshots.
                ls.recompute_snapshot_pool_stakes();
                self.header_shadow.publish_recomputed(&ls);
            }
            self.metrics.record_progress();
            debug!("Rebuilt address index, stake distribution, and snapshot pool stakes after LSM replay");
        }

        // Save final snapshot after replay (write lock to flush UTxO store — no WAL)
        {
            let mut ls = self.ledger_state.write().await;
            if let Some(reason) = self.ledger_halted() {
                warn!("No snapshot after the replay, the node is halting: {reason}");
            } else if let Err(e) = super::epoch::save_snapshot_files(&mut ls, &self.database_path) {
                error!("Failed to save ledger snapshot after replay: {e}");
            }

            // Issue #742 defense-in-depth: publish the post-LSM-replay view
            // so any caller of `replay_from_lsm` that doesn't separately
            // call `publish_ledger_view` still gets a fresh view. The primary
            // publish is at the `Node::run` replay→live handover in `mod.rs`,
            // but having it here ensures correctness if this function is ever
            // called from a future code path that doesn't do the handover step.
            self.publish_ledger_view(&ls);
        }

        pushed_deltas || keep_volatile_window
    }
}

// ─── Per-Peer ChainSync Client Task ──────────────────────────────────────────

/// Extract the block header hash (Blake2b-256) from a raw header CBOR.
///
/// The ChainSync MsgRollForward delivers header CBOR that may be either:
/// 1. HFC-wrapped: `[era_tag, tag24(header_bytes)]` — from Haskell peers
/// 2. Full block CBOR — from Dugite peers
///
/// For Shelley+ HFC-wrapped headers, the hash is `blake2b_256(inner_bytes)`
/// (the bytes inside the tag24 wrap), matching how Haskell computes it.
///
/// For Byron HFC-wrapped headers, the wire form is
/// `[0, [[isEbb, size], tag24(bstr(byron_header))]]` and the hash is
/// `blake2b_256([0x82, isEbb, byron_header])` — see `byron_main_header_hash`
/// / `byron_ebb_header_hash` in dugite-serialization.
pub(super) fn extract_hash_from_header(header_cbor: &[u8]) -> [u8; 32] {
    // Byron HFC wrap: [0, [[isEbb_u8, size_uint], tag24(bytes(byron_header))]]
    if let Some((is_ebb, byron_header_bytes)) = unwrap_byron_n2n_header(header_cbor) {
        // Byron header hash = blake2b_256(cbor([isEbb_u8, byron_header])).
        // That CBOR encodes as `array(2) ++ uint(isEbb) ++ byron_header_bytes`.
        let mut buf = Vec::with_capacity(2 + byron_header_bytes.len());
        buf.push(0x82); // array(2)
        buf.push(is_ebb); // uint 0 (EBB) or 1 (main)
        buf.extend_from_slice(byron_header_bytes);
        let hash = dugite_primitives::hash::blake2b_256(&buf);
        let mut arr = [0u8; 32];
        arr.copy_from_slice(hash.as_ref());
        return arr;
    }

    // Shelley+ HFC wrap: [era_tag(uint), tag24(bytes(inner_header))]
    // The Cardano block hash is blake2b_256 of the INNER header bytes
    // (the bytes inside tag24), NOT the outer wrapper. Hashing the wrapper
    // produces wrong hashes that BlockFetch cannot find.
    let inner = unwrap_hfc_header(header_cbor).unwrap_or(header_cbor);
    let hash = dugite_primitives::hash::blake2b_256(inner);
    let mut arr = [0u8; 32];
    arr.copy_from_slice(hash.as_ref());
    arr
}

/// Extract `(declared body size, prev_hash)` from a wrapped ChainSync header
/// in ONE decode (both feed BlockFetch range planning, #747):
/// - `body_size` → exact per-range byte accounting, as Haskell's `blockFetchSize`;
///   `None` for Byron, whose headers have no `block_body_size`, and for malformed
///   headers: the range builder then takes its adaptive average;
/// - `prev_hash` → chain-adjacency run splitting. `pending_headers` can be
///   SPARSE relative to the peer's chain (headers whose block is already in
///   the ChainDB are never pushed — common right after a CSJ dynamo rotation
///   re-streams an overlapping segment), so consecutive pending entries are
///   not necessarily consecutive blocks; a `MsgRequestRange` spanning such a
///   hidden gap makes the peer deliver the gap blocks too, blowing the byte
///   budget (observed live: ranges delivering 1.7-2x their estimate).
pub(super) fn extract_header_fetch_info(header_cbor: &[u8]) -> (Option<u64>, Option<[u8; 32]>) {
    match dugite_serialization::decode_wire_wrapped_block_header(header_cbor) {
        Ok(h) => {
            let mut prev = [0u8; 32];
            prev.copy_from_slice(h.prev_hash.as_ref());
            (Some(h.body_size), Some(prev))
        }
        // Byron: no declared size, but the header names its parent.
        Err(_) => (
            None,
            unwrap_byron_n2n_header(header_cbor).and_then(|(_, h)| byron_header_prev_hash(h)),
        ),
    }
}

/// What the ChainSync client's block-number continuity check needs from a wrapped
/// header, read without a full decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HeaderFacts {
    pub hash: [u8; 32],
    pub prev_hash: [u8; 32],
    pub block_no: u64,
    /// A Byron header (era 0): the only era with epoch boundary blocks.
    pub byron: bool,
    /// A Byron epoch boundary block header.
    pub byron_ebb: bool,
}

/// `prev_hash` of a Byron header: field 1 of `[magic, prev_hash, ...]`.
fn byron_header_prev_hash(byron_header: &[u8]) -> Option<[u8; 32]> {
    let mut dec = minicbor::Decoder::new(byron_header);
    dec.array().ok()?;
    dec.u64().ok()?; // protocol magic
    dec.bytes().ok()?.try_into().ok()
}

/// `prev_hash` of a Shelley+ inner header: element 2 of the header body
/// `[block_number, slot, prev_hash, ...]`; `null` (the first block) is the zero hash.
fn shelley_header_prev_hash(inner_header: &[u8]) -> Option<[u8; 32]> {
    let mut dec = minicbor::Decoder::new(inner_header);
    dec.array().ok()?; // [header_body, signature]
    dec.array().ok()?; // header_body
    dec.u64().ok()?; // block_number
    dec.u64().ok()?; // slot
    match dec.datatype().ok()? {
        minicbor::data::Type::Null => Some([0u8; 32]),
        _ => dec.bytes().ok()?.try_into().ok(),
    }
}

/// The facts of a wrapped ChainSync header, given its already computed `hash` and
/// `block_no`. `None` for a header that cannot be read (the loop rejects those
/// elsewhere).
pub(crate) fn header_facts(
    header_cbor: &[u8],
    hash: [u8; 32],
    block_no: u64,
) -> Option<HeaderFacts> {
    if let Some((is_ebb, byron_header)) = unwrap_byron_n2n_header(header_cbor) {
        return Some(HeaderFacts {
            hash,
            prev_hash: byron_header_prev_hash(byron_header)?,
            block_no,
            byron: true,
            byron_ebb: is_ebb == 0,
        });
    }
    let inner = unwrap_hfc_header(header_cbor).unwrap_or(header_cbor);
    Some(HeaderFacts {
        hash,
        prev_hash: shelley_header_prev_hash(inner)?,
        block_no,
        byron: false,
        byron_ebb: false,
    })
}

/// The ChainSync client's view of the headers one peer has sent: enough of their
/// recent history to check each new header against its predecessor, as Haskell's
/// ChainSync client does (`validateHeader` -> `validateEnvelope`, `UnexpectedBlockNo`)
/// against the candidate fragment's head, which needs no ledger tip.
///
/// A header is checked against the entry its `prev_hash` names, wherever the peer
/// has rolled back to, so a fork needs no special handling. The first header after
/// the intersection names a predecessor this client never saw and is not judged
/// here: the apply-time check judges it against the ledger tip.
pub(crate) struct PeerHeaderChain {
    /// hash -> (block number, byron, byron EBB)
    known: HashMap<[u8; 32], (u64, bool, bool)>,
    order: std::collections::VecDeque<[u8; 32]>,
    /// The peer's chain was just anchored at `Origin`: the next header is the
    /// first block of the chain and must be number 0.
    origin_pending: bool,
}

impl PeerHeaderChain {
    /// Comfortably above a rollback window (k = 2160 on mainnet).
    const CAPACITY: usize = 8192;

    pub(crate) fn new() -> Self {
        Self {
            known: HashMap::new(),
            order: std::collections::VecDeque::new(),
            origin_pending: false,
        }
    }

    /// Whether the header with `hash` is already known to this client.
    pub(crate) fn knows(&self, hash: &[u8; 32]) -> bool {
        self.known.contains_key(hash)
    }

    /// Anchor the peer's chain at one of OUR OWN stored blocks (the intersection, or
    /// the point of a rollback), as Haskell's ChainSync client seeds
    /// `theirHeaderStateHistory` from our chain at the intersection.
    pub(crate) fn seed(&mut self, hash: [u8; 32], block_no: u64, byron: bool, byron_ebb: bool) {
        self.remember(hash, (block_no, byron, byron_ebb));
    }

    /// Anchor the peer's chain at `Origin`: its first header must be number 0.
    pub(crate) fn seed_origin(&mut self) {
        self.origin_pending = true;
    }

    fn remember(&mut self, hash: [u8; 32], entry: (u64, bool, bool)) {
        if self.known.insert(hash, entry).is_none() {
            self.order.push_back(hash);
            if self.order.len() > Self::CAPACITY {
                if let Some(old) = self.order.pop_front() {
                    self.known.remove(&old);
                }
            }
        }
    }

    /// Record `header`, after checking its block number against its predecessor's.
    pub(crate) fn roll_forward(
        &mut self,
        header: &HeaderFacts,
    ) -> Result<(), dugite_consensus::ConsensusError> {
        if std::mem::take(&mut self.origin_pending) {
            let expected =
                dugite_primitives::block::expected_next_block_no(None, false, header.byron_ebb);
            if expected.map(|e| e.0) != Some(header.block_no) {
                return Err(dugite_consensus::ConsensusError::UnexpectedBlockNo {
                    expected: expected.map_or(u64::MAX, |e| e.0),
                    actual: header.block_no,
                });
            }
        } else if let Some(&(prev_no, prev_byron, prev_ebb)) = self.known.get(&header.prev_hash) {
            // A Byron EBB after a non-Byron header is an era change, which is
            // `succ` like an EBB after an EBB.
            let tip_is_ebb = prev_ebb || (header.byron_ebb && !prev_byron);
            let expected = dugite_primitives::block::expected_next_block_no(
                Some(dugite_primitives::time::BlockNo(prev_no)),
                tip_is_ebb,
                header.byron_ebb,
            );
            if expected.map(|e| e.0) != Some(header.block_no) {
                return Err(dugite_consensus::ConsensusError::UnexpectedBlockNo {
                    expected: expected.map_or(u64::MAX, |e| e.0),
                    actual: header.block_no,
                });
            }
        }
        self.remember(
            header.hash,
            (header.block_no, header.byron, header.byron_ebb),
        );
        Ok(())
    }
}

/// Anchor `peer_headers` at `point`, a point on OUR chain (the negotiated
/// intersection, or the target of a `MsgRollBackward`), with the block number and
/// EBB flag of our own stored block, as Haskell seeds `theirHeaderStateHistory`
/// from our chain (`Client.hs`, the intersection state). A point already known to
/// the client is left alone; a point whose block cannot be read is left unseeded,
/// and the next header is then unjudged here (the apply-time check covers it).
pub(crate) async fn seed_peer_headers(
    peer_headers: &mut PeerHeaderChain,
    chain_db: &tokio::sync::RwLock<dugite_storage::ChainDB>,
    point: &CodecPoint,
    byron_epoch_length: u64,
) {
    match point {
        CodecPoint::Origin => peer_headers.seed_origin(),
        CodecPoint::Specific(_, hash) => {
            if peer_headers.knows(hash) {
                return;
            }
            let cbor = chain_db
                .read()
                .await
                .get_block(&dugite_primitives::hash::Hash32::from_bytes(*hash));
            if let Ok(Some(cbor)) = cbor {
                if let Ok(block) =
                    dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                        &cbor,
                        byron_epoch_length,
                    )
                {
                    peer_headers.seed(
                        *hash,
                        block.block_number().0,
                        block.era == dugite_primitives::era::Era::Byron,
                        block.is_byron_ebb(),
                    );
                }
            }
        }
    }
}

/// Unwrap a Shelley+ HFC-wrapped header to get the inner header bytes.
///
/// N2N ChainSync headers for Shelley+ are wrapped as
/// `[era_tag(uint), tag24(inner_bytes)]`.  Returns the inner bytes, or `None`
/// if the CBOR is not in that format (e.g. a Byron HFC wrap, which has a
/// nested array instead of a uint era tag — see [`unwrap_byron_n2n_header`]).
fn unwrap_hfc_header(header_cbor: &[u8]) -> Option<&[u8]> {
    use minicbor::Decoder;
    let mut dec = Decoder::new(header_cbor);
    let arr_len = dec.array().ok()?;
    if arr_len != Some(2) {
        return None;
    }
    // The first element MUST be a uint for the Shelley+ wrap.  Reject any
    // other type (notably array, which indicates the Byron wrap).
    if !matches!(
        dec.datatype().ok()?,
        minicbor::data::Type::U8
            | minicbor::data::Type::U16
            | minicbor::data::Type::U32
            | minicbor::data::Type::U64
    ) {
        return None;
    }
    let _era_tag = dec.u64().ok()?;
    let tag = dec.tag().ok()?;
    if tag != minicbor::data::Tag::new(24) {
        return None;
    }
    dec.bytes().ok()
}

/// Unwrap a Byron N2N header from its HFC + `ABoundaryOrRegular` wrappers.
///
/// The Byron N2N wire form sent by `cardano-node` is:
///
/// ```text
///   array(2)
///     uint(0)                                 // HFC era index for Byron
///     array(2)
///       array(2) [ uint(isEbb), uint(size) ]  // ABoundaryOrRegular tag + ann. size
///       tag(24)(bytes(byron_header_cbor))
/// ```
///
/// Returns `Some((isEbb, byron_header_bytes))` on success.  Both EBB
/// (`isEbb == 0`) and main-block (`isEbb == 1`) headers are accepted.
fn unwrap_byron_n2n_header(header_cbor: &[u8]) -> Option<(u8, &[u8])> {
    use minicbor::Decoder;
    let mut dec = Decoder::new(header_cbor);

    // Outer: array(2) [era_id=0, payload]
    if dec.array().ok()? != Some(2) {
        return None;
    }
    // era_id must be uint(0) (Byron). Reject any other type so we never
    // mistake a Shelley+ wrap for a Byron one.
    if !matches!(
        dec.datatype().ok()?,
        minicbor::data::Type::U8
            | minicbor::data::Type::U16
            | minicbor::data::Type::U32
            | minicbor::data::Type::U64
    ) {
        return None;
    }
    let era_id = dec.u64().ok()?;
    if era_id != 0 {
        return None;
    }

    // Payload: array(2) [ [isEbb, size], tag24(bytes(...)) ]
    if dec.array().ok()? != Some(2) {
        return None;
    }
    // [isEbb, size]
    if dec.array().ok()? != Some(2) {
        return None;
    }
    let is_ebb_u64 = dec.u64().ok()?;
    if is_ebb_u64 > 1 {
        return None;
    }
    let _size = dec.u64().ok()?; // annotation-size hint; not load-bearing
                                 // tag24(bytes(byron_header_cbor))
    let tag = dec.tag().ok()?;
    if tag != minicbor::data::Tag::new(24) {
        return None;
    }
    let inner = dec.bytes().ok()?;
    Some((is_ebb_u64 as u8, inner))
}

/// Extract the slot number from a wrapped header CBOR.
///
/// The N2N ChainSync protocol sends headers wrapped by the Hard-Fork
/// Combinator.  Three layouts are supported here:
///
/// 1. **Shelley+ HFC wrap**: `[era_id(uint), tag24(bytes(inner_header))]`
///    where `inner_header = [header_body, body_signature, ...]` and
///    `header_body = [block_number, slot, ...]`.
/// 2. **Byron HFC wrap** (sent by `cardano-node` for pre-Shelley blocks):
///    `[0, [[isEbb, size], tag24(bytes(byron_header))]]`.  EBB and main-block
///    headers are decoded by [`decode_byron_header_slot_difficulty`].
/// 3. **Raw Shelley+ header** (already unwrapped) — kept for back-compat with
///    the legacy `chain_sync_loop` code path.
///
/// `byron_epoch_length` is used for Byron slot computation; `0` selects the
/// mainnet formula (`epoch * 21_600 + rel_slot`).
///
/// Returns `None` if the header CBOR cannot be parsed.
#[cfg(test)]
fn extract_slot_from_wrapped_header(header_cbor: &[u8], byron_epoch_length: u64) -> Option<u64> {
    extract_slot_block_no_from_wrapped_header(header_cbor, byron_epoch_length).map(|(s, _)| s)
}

/// Extract `(slot, block_no)` from a wrapped header.
///
/// Same decoding paths as `extract_slot_from_wrapped_header`, but also
/// surfaces the block number for the Genesis candidate fragments
/// (Haskell candidates are full headers; the GSM CaughtUp predicate and
/// chain-preference comparison need `blockNo`):
/// - Shelley+: `header_body = [block_number, slot, …]`.
/// - Byron main: `consensus_data = [[epoch, rel_slot], issuer,
///   [difficulty], sig]` — `difficulty` is the Byron chain length.
/// - Byron EBB: `consensus_data = [epoch, [difficulty]]`.
pub(super) fn extract_slot_block_no_from_wrapped_header(
    header_cbor: &[u8],
    byron_epoch_length: u64,
) -> Option<(u64, u64)> {
    use minicbor::Decoder;

    // 1. Byron HFC wrap — check first because its outer shape can collide
    //    with the raw-header fallback below.
    if let Some((is_ebb, byron_header_bytes)) = unwrap_byron_n2n_header(header_cbor) {
        return decode_byron_header_slot_difficulty(byron_header_bytes, is_ebb, byron_epoch_length);
    }

    // 2. Shelley+ HFC wrap: [era_tag(uint), tag24(bytes(inner_header))]
    if let Some(inner_bytes) = unwrap_hfc_header(header_cbor) {
        let mut inner = Decoder::new(inner_bytes);
        let _ = inner.array().ok()?;
        let _ = inner.array().ok()?;
        let block_number = inner.u64().ok()?;
        let slot = inner.u64().ok()?;
        return Some((slot, block_number));
    }

    // 3. Raw Shelley+ header (legacy path) — already unwrapped.
    // Structure: array(2+) [header_body, body_signature, ...]
    // header_body: array(N) [block_number, slot, ...]
    let mut dec = Decoder::new(header_cbor);
    if let Ok(Some(_outer_len)) = dec.array() {
        if let Ok(Some(_body_len)) = dec.array() {
            let block_number = dec.u64().ok()?;
            let slot = dec.u64().ok()?;
            return Some((slot, block_number));
        }
    }

    None
}

/// Mainnet Byron epoch length in slots used when `byron_epoch_length == 0`.
/// Matches the mainnet formula `(epoch * 432_000) / 20 = epoch * 21_600`.
const MAINNET_BYRON_SLOTS_PER_EPOCH: u64 = 21_600;

// ───────────────────────────────────────────────────────────────────────────
// Issue #654 — eager forecast-horizon check + watch-channel backpressure
// ───────────────────────────────────────────────────────────────────────────

/// Whether a ledger failure says something about the machine state the block was
/// applied to rather than about the block. Only an INTRINSIC failure may cache a
/// block invalid or punish its peer; a context-dependent one must not (the same
/// block applied to its real parent may be valid). Fork replay has no such
/// split: it applies each block to the state it just built, so every failure
/// there is the block's. Here the apply target is a walk that can be stale, so
/// the split is made explicit. The variants: `BlockDoesNotConnect`.
fn is_context_dependent_failure(e: &dugite_ledger::state::LedgerError) -> bool {
    matches!(
        e,
        dugite_ledger::state::LedgerError::BlockDoesNotConnect { .. }
    )
}

/// Hard upper bound on how long a chainsync receive task will park waiting
/// for the ledger tip to advance enough to forecast a received header
/// (#654 / #652 C4). When this elapses the peer is disconnected with
/// `ForecastSuspensionTimeout`. 60s is a balance between giving the apply
/// path time to catch up under realistic bulk-sync load and not hanging
/// the receive loop indefinitely if our node is wedged. Used **at/near tip**,
/// where a frozen ledger for 60s is genuinely suspicious.
pub(crate) const FORECAST_PARK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Bulk-catch-up upper bound on the forecast park (see
/// [`forecast_park_or_disconnect`]). When the node is far **behind the network
/// tip** (more than a stability window), the ledger legitimately lags the
/// header tip and transient apply stalls of a couple of minutes are expected
/// (fetch is the bottleneck, especially on high-latency links). Disconnecting
/// the chainsync peer in that window is actively harmful: the peer is innocent
/// (our ledger is the laggard, mirroring cardano-node which parks at the
/// horizon and never drops the upstream), and dropping it removes the very
/// blockfetch candidate that would close the gap — empirically collapsing the
/// whole peer set on a transient stall. We therefore use a much larger bound
/// while behind, comfortably above observed self-recovering stalls (~3 min),
/// so only a *genuine* multi-minute wedge trips it. Crucially this bound is
/// still **finite**: the network-tip signal selects the timeout MAGNITUDE, it
/// never suppresses the watchdog — a real wedge is always surfaced, so a stale
/// or peer-inflated network tip can only lengthen detection, never produce an
/// infinite silent park.
pub(crate) const FORECAST_PARK_TIMEOUT_BULK: std::time::Duration =
    std::time::Duration::from_secs(300);

/// Select the forecast-park no-progress timeout.
///
/// `network_tip_slot` is the highest tip any peer has reported
/// (`metrics.max_advertised_peer_tip_untrusted()`, a monotonic max). When it leads our
/// `local_tip_slot` by more than a (per-era) `stability_window`, the local
/// ledger is legitimately behind the network — bulk catch-up — and a header
/// beyond the forecast horizon is normal apply lag, so we wait patiently
/// ([`FORECAST_PARK_TIMEOUT_BULK`]) rather than churning the peer. Otherwise we
/// are at/near tip, where a frozen ledger is suspicious, so the tight
/// [`FORECAST_PARK_TIMEOUT`] applies.
///
/// Crucially the result is ALWAYS finite: this signal selects the timeout
/// MAGNITUDE only — it can never suppress the watchdog. A stale or
/// peer-inflated `network_tip_slot` can therefore only lengthen detection
/// (max 5 min), never produce an infinite silent park while apply is wedged.
pub(crate) fn forecast_park_timeout(
    network_tip_slot: u64,
    local_tip_slot: u64,
    stability_window: u64,
) -> std::time::Duration {
    if network_tip_slot.saturating_sub(local_tip_slot) > stability_window {
        FORECAST_PARK_TIMEOUT_BULK
    } else {
        FORECAST_PARK_TIMEOUT
    }
}

/// Cheap structural predicate: returns `true` if `header_cbor` is the
/// Byron N2N HFC wrap (era tag 0 with the `ABoundaryOrRegular` payload
/// shape). Inverse of "is this a Shelley+ HFC-wrapped header".
fn is_byron_wrapped_header(header_cbor: &[u8]) -> bool {
    unwrap_byron_n2n_header(header_cbor).is_some()
}

/// A Byron header as dugite served it up to 2.8.0: `[0, #6.24(header)]`, without the
/// `[0 | 1, size]` that `cardano-node` sends and demands. We refuse it as
/// `cardano-node` does: whether it is a boundary block's, which its hash covers, is
/// not in it.
fn is_old_byron_form(header_cbor: &[u8]) -> bool {
    unwrap_hfc_header(header_cbor).is_some()
        && extract_era_tag_from_wrapped_header(header_cbor) == Some(0)
}

/// Extract the HFC era tag from a Shelley+ wrapped header CBOR.
/// `[era_tag(uint), tag(24)(bytes(inner_header))]` → `Some(era_tag)`.
/// Returns `None` for Byron wraps (which have a nested array where the
/// uint would be) and for malformed CBOR.
fn extract_era_tag_from_wrapped_header(header_cbor: &[u8]) -> Option<u64> {
    use minicbor::Decoder;
    let mut dec = Decoder::new(header_cbor);
    let arr_len = dec.array().ok()?;
    if arr_len != Some(2) {
        return None;
    }
    if !matches!(
        dec.datatype().ok()?,
        minicbor::data::Type::U8
            | minicbor::data::Type::U16
            | minicbor::data::Type::U32
            | minicbor::data::Type::U64
    ) {
        return None;
    }
    dec.u64().ok()
}

/// Issue #654 P1.b — eager per-peer header validation hook.
///
/// Called from the MsgRollForward integration site after slot extraction,
/// Byron skip, and forecast back-pressure. Decodes the wrapped header into
/// a [`BlockHeader`], looks up the issuer pool in the lock-free
/// [`super::ledger_view::LedgerView`]'s `set` snapshot, and validates it
/// against `peer_counters` via `validate_header_full_with_counters`
/// (clone-and-swap so the global `OuroborosPraos.opcert_counters` is not
/// touched — #652 C1).
///
/// The mode is `ValidationMode::Replay`, so this is NOT the full Praos check
/// that Haskell's ChainSync client runs. Judged here: field sizes, the KES
/// period, the opcert counter, the pool's registration and VRF key, the size of
/// the certified output, and the leader threshold on that output as claimed.
/// NOT judged here, only when the body is applied: that the VRF proof verifies
/// and yields that output, the opcert signature and the KES signature.
///
/// Returns:
/// - `Ok(true)`  — header passed eager validation; caller proceeds to
///   `pending_headers.push`.
/// - `Ok(false)` — eager validation was deliberately SKIPPED (pre-Babbage
///   era where overlay context is needed but unavailable, or no `set`
///   snapshot yet on a fresh node). Caller proceeds with the existing
///   path; defense in depth keeps body-apply validation authoritative.
/// - `Err(_)`    — header failed validation. Caller propagates to
///   disconnect the peer with a labelled reason.
///
/// Defense in depth: the apply path continues to fully re-validate every
/// header against the live ledger state. This hook is the earlier
/// signal that flags bad headers within ~100 ms of receive, before they
/// reach BlockFetch + apply.
pub(crate) fn eager_validate_header(
    peer_addr: &SocketAddr,
    header_cbor: &[u8],
    header_slot: u64,
    consensus_seed: &dugite_consensus::praos::OuroborosPraos,
    ledger_view: &super::ledger_view::LedgerView,
    peer_counters: &mut HashMap<dugite_primitives::hash::Hash28, u64>,
) -> Result<bool, dugite_consensus::ConsensusError> {
    // Phase 1 simplification: only eager-validate Conway+ headers. Earlier
    // Shelley/Allegra/Mary/Alonzo/Babbage headers require overlay schedule
    // context (BFT delegate slots when d > 0) which Phase 1 does not
    // construct from the LedgerView. Conway+ has d == 0, so no overlay.
    //
    // N2N WIRE headers carry the 0-based HFC index (Byron COMBINED at 0):
    // … 5=Babbage, 6=Conway, 7=Dijkstra. The previous `< 7` gate was written
    // against the STORAGE mapping (7=Conway) — on the wire that matched
    // Dijkstra only, so eager validation silently never ran for Conway
    // chains (caught 2026-06-12 alongside the #747 wire/storage mismatch).
    const WIRE_HFC_CONWAY: u64 = 6;
    let era_tag = match extract_era_tag_from_wrapped_header(header_cbor) {
        Some(t) => t,
        // A Byron wrap has a nested array where the era index would be; Byron headers are
        // skipped by the caller and have their own forecast horizon.
        None if is_byron_wrapped_header(header_cbor) => return Ok(false),
        // Anything else is not `[era, #6.24(bstr)]`: `dispatchDecoder` fails, a codec error
        // that ends the connection.
        None => {
            tracing::warn!(%peer_addr, slot = header_slot, "ChainSync: header envelope is not [era, #6.24(bytes)]");
            return Err(dugite_consensus::ConsensusError::InvalidBlock(
                "header decode: envelope is not [era, #6.24(bytes)]".into(),
            ));
        }
    };
    if era_tag < WIRE_HFC_CONWAY {
        // Not eagerly validated, but a header that does not decode is refused here:
        // Haskell's ChainSync codec decodes every header with `unwrapCBORinCBOR
        // ((Right .) <$> decodeShelleyHeader)` (`Shelley/Node/Serialisation.hs` L211-212), so a
        // payload that does not fill the tag-24 bytes ("trailing bytes in CBOR-in-CBOR") and a
        // payload `decodeShelleyHeader` refuses are both codec errors, which terminate the
        // ChainSync client and disconnect the peer. Accepting one would queue an undecodable
        // header for fetch (or key it by a hash taken over the junk too).
        if let Err(e) = dugite_serialization::decode_wire_wrapped_block_header(header_cbor) {
            tracing::warn!(%peer_addr, slot = header_slot, "ChainSync: header does not decode: {e}");
            return Err(dugite_consensus::ConsensusError::InvalidBlock(format!(
                "header decode: {e}"
            )));
        }
        return Ok(false);
    }

    // Decode the header. Anything that fails here is malformed CBOR — let
    // the caller treat that as a structural error (return Err so we
    // disconnect with a labelled reason).
    let header = dugite_serialization::decode_wire_wrapped_block_header(header_cbor).map_err(|e| {
        tracing::warn!(%peer_addr, slot = header_slot, "ChainSync eager: header decode failed: {e}");
        dugite_consensus::ConsensusError::InvalidBlock(format!("eager header decode: {e}"))
    })?;

    // Look up the issuer pool in the SET snapshot — the active
    // distribution for the current epoch's leader election (Cardano
    // mark/set/go rule, #652 C2).
    //
    // INCOMPLETE-VIEW GUARD: eager validation is an OPTIMIZATION layer; its
    // failure mode for missing data must be SKIP (fall back to the
    // authoritative body apply), never reject. When the view has NO set
    // snapshot — or an EMPTY one — (genesis epochs 0/1 before the first
    // mark/set/go rotation, or a view that has not been populated yet),
    // rejecting here partitions honest peers: the first devnet run after
    // the wire-era-gate fix made eager validation actually execute for
    // Conway headers rejected every block the BP forged from genesis
    // ("block from unregistered pool", slot 4) and disconnected it.
    // A POPULATED set that lacks the pool still rejects via
    // issuer_info=None below — the #654 unknown-pool header hardening is
    // preserved for every mid-chain case.
    let pool_id = dugite_primitives::hash::blake2b_224(&header.issuer_vkey);
    // Select the snapshot that governs the HEADER's epoch, not the view's.
    //
    // During catch-up the ChainSync header stream legitimately runs ahead of
    // block apply, so a header may belong to epoch E+1 while the view is still
    // at E. Haskell forecasts across that boundary because the next epoch's
    // poolDistr is already fixed (it is the pre-rotation `mark`); using the
    // view's `set` instead applies the WRONG epoch's distribution. A pool that
    // first gained stake in `mark` is then absent from `set` and every valid
    // block it issued in E+1 is rejected as `UnregisteredPool` — which, because
    // an eager failure tears down the connection, disconnects every honest peer
    // serving that block in turn. Observed live on preview 2026-07-16/25.
    let snap = match ledger_view.snapshot_for_epoch(ledger_view.epoch_of_slot(header.slot.0)) {
        Some(s) => s,
        // No captured snapshot describes the header's epoch (genesis epochs
        // before the first rotation, an empty snapshot, or a header further
        // ahead than we can forecast) — skip eager, body apply decides.
        _ => return Ok(false),
    };
    let issuer_info = match (
        snap.pool_stake.get(&pool_id),
        snap.pool_params.get(&pool_id),
    ) {
        (Some(_), Some(_)) => {
            snap.issuer_view(&pool_id)
                .map(|v| dugite_consensus::praos::BlockIssuerInfo {
                    vrf_keyhash: v.vrf_keyhash,
                    pool_stake: v.pool_stake,
                    total_active_stake: v.total_active_stake,
                })
        }
        // Stake but no registration in the SAME snapshot: the eager layer cannot
        // state this pool's VRF key. The previous code substituted
        // `Hash32::ZERO`, which can never equal `blake2b_256(header.vrf_vkey)`,
        // so a header whose VRF key was in fact correctly registered was
        // rejected with `VrfKeyMismatch` and its peers dropped (the 2026-07-16
        // report). A fabricated hash must never drive a rejection — skip.
        (Some(_), None) => return Ok(false),
        // No stake entry: genuinely unknown pool for this epoch. Preserved as
        // fatal — this is the #654 unknown-pool header hardening.
        (None, _) => None,
    };

    // Forecast horizon was already checked by `forecast_park_or_disconnect`
    // at this site; pass the same `last_applied_slot` so any further
    // forecast checks inside `validate_header_full` are consistent.
    let ledger_tip = ledger_view.last_applied_slot;
    let ledger_pv = Some(ledger_view.protocol_params.protocol_version_major);

    // current_slot for eager validation: the receiving node's wall-clock
    // slot is not trivially available here, but the header's own slot
    // bounds the maximum legitimate `current_slot` (we only care about
    // the FutureBlock check — header.slot > current_slot — which can be
    // ignored eagerly because chainsync messages from a peer ahead of us
    // are normal; let body apply re-check against the wall-clock slot).
    // Pass `header.slot` so the FutureBlock check trivially passes.
    let current_slot = header.slot;

    // Seed the per-peer opcert-counter view from the GLOBAL (snapshot-derived)
    // counters on the first encounter of each pool.
    //
    // `peer_counters` is a per-peer override map (#652 C1): so that headers
    // from one peer's fork never mutate another peer's — or the global —
    // counter state, `validate_header_full_with_counters` swaps this map in
    // wholesale (`std::mem::take`) for the duration of the call. But the map
    // starts EMPTY (`CandidateChainState::default`), so without seeding, the
    // OCERT check inside falls back to counter 0 for any known pool and a
    // pool whose snapshot counter is > 1 trips a false
    // `CounterOverIncrementedOCERT` on its very first eager header —
    // disconnecting every peer of a Mithril-bootstrapped node.
    //
    // A from-genesis node never hit this: it accumulates each pool's counter
    // from 0 as it applies the chain, so the per-peer map is already warm by
    // the time eager validation runs at the tip. Only a node that JUMPED to a
    // mid-chain tip via a Mithril snapshot (where pools already carry
    // arbitrary counters, e.g. mainnet/preprod max 463) is affected — the
    // reported genesis-mode bootstrap failure.
    //
    // Seeding lazily per-pool (not a full upfront clone) keeps this O(1) per
    // first-seen pool. An existing per-peer entry is never overwritten: a
    // peer's own fork may legitimately have advanced the counter past the
    // snapshot value, and that diverged view must win.
    seed_peer_counter_from_global(peer_counters, consensus_seed.opcert_counters(), pool_id);

    let result = consensus_seed.validate_header_full_with_counters(
        peer_counters,
        &header,
        current_slot,
        issuer_info.as_ref(),
        None, // overlay_ctx — Conway+ d=0, no overlay schedule needed
        dugite_consensus::ValidationMode::Replay,
        ledger_pv,
        ledger_tip,
    );
    if let Err(dugite_consensus::ConsensusError::OpcertCounterOverIncremented { got, last_seen }) =
        &result
    {
        tracing::debug!(
            %peer_addr, slot = header_slot, got, last_seen,
            "eager: opcert over-increment deferred to authoritative body apply \
             (per-peer counter is not authoritative for the upper bound)"
        );
    }
    classify_eager_validation_result(result)
}

/// Map a `validate_header_full_with_counters` result to the eager-validation
/// outcome, deferring the one check the eager layer cannot authoritatively
/// enforce.
///
/// The opcert UPPER bound (`CounterOverIncrementedOCERT`, `n > m + 1`) is
/// computed against `m` = the PER-PEER reconstructed counter, which only ever
/// sees the opcert advances carried by headers THIS peer streamed. A pool may
/// legitimately advance its counter by > 1 across blocks the peer never sent
/// us (it re-issued its opcert several times off-window, or — on a
/// Mithril-bootstrapped node — advanced past the snapshot tip while our
/// per-peer baseline stayed frozen at the startup `consensus_seed` clone).
/// Treating that as fatal in the eager layer false-rejects an honest peer
/// (review of #756: a freshly-connected peer's first header for a
/// post-snapshot-rotated pool was penalised even though the block is valid
/// on-chain).
///
/// So an over-increment is mapped to `Ok(false)` (deliberate skip): the
/// body-apply path (`validate_peer_header_full`, judged against the PARENT
/// STATE's counters, `ls.consensus.opcert_counters`, which the ledger advances
/// on every applied block) IS authoritative and re-checks the upper bound, so deferring it here loses no safety — a genuine
/// over-increment attack is still rejected at apply with the peer attributed
/// there. EVERY OTHER check (VRF, KES, and crucially the opcert LOWER bound
/// `CounterTooSmallOCERT` replay-regression guard, which a stale baseline can
/// only make MORE conservative) stays fatal.
fn classify_eager_validation_result(
    result: Result<(), dugite_consensus::ConsensusError>,
) -> Result<bool, dugite_consensus::ConsensusError> {
    match result {
        Ok(()) => Ok(true),
        Err(dugite_consensus::ConsensusError::OpcertCounterOverIncremented { .. }) => Ok(false),
        // The eager forecast horizon is checked against the lock-free `LedgerView`,
        // whose `last_applied_slot` can LAG the live ledger tip — `publish_ledger_view`
        // is throttled during catch-up (#698) and freezes entirely if the apply loop
        // stalls. `forecast_park_or_disconnect` has ALREADY gated this header against
        // the FRESH tip watch (`tip_rx`) at the call site, so a stale view that cannot
        // yet forecast the slot is a FALSE negative — defer to the authoritative body
        // apply (which forecasts against the live ledger state), never disconnect.
        // Without this, a throttled view freezing ~a stability window behind the
        // applied tip eager-rejects every in-range header and disconnects all peers →
        // permanent wedge (observed live at the mainnet Babbage→Conway boundary,
        // 2026-06-13: view frozen at slot 133109521 rejected the first Conway block at
        // 133660855 while the applied tip was 133660799, churning all 40 peers).
        Err(dugite_consensus::ConsensusError::OutsideForecast(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Seed a single pool's entry in a per-peer opcert-counter view from the
/// global (snapshot-derived) counter map, iff the per-peer map does not
/// already track that pool.
///
/// This is the core of the Mithril genesis-bootstrap fix: the per-peer eager
/// validation map (`CandidateChainState::eager_opcert_counters`) starts empty
/// and is swapped wholesale into the validator, discarding the global
/// snapshot counters. Seeding the pool on first encounter restores the
/// snapshot's counter as the per-peer baseline; an already-present entry
/// (the peer's own diverged fork value) is preserved.
pub(crate) fn seed_peer_counter_from_global(
    peer_counters: &mut HashMap<dugite_primitives::hash::Hash28, u64>,
    global_counters: &HashMap<dugite_primitives::hash::Hash28, u64>,
    pool_id: dugite_primitives::hash::Hash28,
) {
    if let std::collections::hash_map::Entry::Vacant(slot) = peer_counters.entry(pool_id) {
        if let Some(&seeded) = global_counters.get(&pool_id) {
            slot.insert(seeded);
        }
    }
}

/// The forecast gate for a Shelley-based header: `ledger tip + 1 + 3k/f`.
/// (The node calls `forecast_park_with_window` directly, with the era's window.)
#[cfg(test)]
pub(crate) async fn forecast_park_or_disconnect(
    peer_addr: &SocketAddr,
    header_slot: u64,
    ledger_view: &Arc<arc_swap::ArcSwap<super::ledger_view::LedgerView>>,
    tip_rx: &mut watch::Receiver<u64>,
    cancel: &CancellationToken,
    gsm_snapshot_rx: Option<&watch::Receiver<crate::gsm::GsmSnapshot>>,
    network_tip_slot: u64,
) -> anyhow::Result<()> {
    forecast_park_with_window(
        peer_addr,
        header_slot,
        ledger_view,
        tip_rx,
        cancel,
        gsm_snapshot_rx,
        network_tip_slot,
        None,
    )
    .await
}

/// Run the forecast check for an incoming header's slot against the
/// lock-free `LedgerView`. If the slot is within `[at, max_for)`
/// (`max_for = tip + 1 + stability_window`), return `Ok(())` immediately.
/// Otherwise, park on `tip_rx.changed()` until either:
///
/// - the ledger tip advances enough that the slot is now in range
///   (return `Ok(())`);
/// - the chainsync task is cancelled (return `Ok(())` so the cancel
///   propagates through the normal exit path);
/// - the hard timeout [`FORECAST_PARK_TIMEOUT`] elapses
///   (return `Err` so the caller disconnects with a labelled reason).
///
/// The stability window is the view's `stability_window_3kf` (3k/f) in every
/// era, as Haskell's forecast uses; `randomness_stabilisation_window` (4k/f)
/// is a nonce-freeze bound and plays no part here.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forecast_park_with_window(
    peer_addr: &SocketAddr,
    header_slot: u64,
    ledger_view: &Arc<arc_swap::ArcSwap<super::ledger_view::LedgerView>>,
    tip_rx: &mut watch::Receiver<u64>,
    cancel: &CancellationToken,
    // GSM snapshot — in genesis Syncing/PreSyncing (bulk sync) the node
    // legitimately streams headers far ahead of the LoE-gated ledger; the
    // forecast park must NOT disconnect (that churns peers and pins the LoE
    // at the immutable tip, deadlocking the sync). Park and wait instead.
    gsm_snapshot_rx: Option<&watch::Receiver<crate::gsm::GsmSnapshot>>,
    // Highest tip slot reported by any peer (global monotonic max,
    // `metrics.max_advertised_peer_tip_untrusted()`). In **Praos** mode the GSM is always
    // `CaughtUp`, so `gsm_snapshot_rx` never marks bulk sync — yet a Praos
    // from-genesis resync IS bulk sync and legitimately lags the header tip by
    // far more than a stability window. We compare this against our local tip
    // to detect "behind the network" and pick the longer, patient timeout.
    // Used to select the timeout MAGNITUDE only; it never suppresses the
    // disconnect (see [`FORECAST_PARK_TIMEOUT_BULK`]).
    network_tip_slot: u64,
    // `Some(k)` for a Byron header: Byron's forecast horizon is 2k slots, not 3k/f.
    byron_k: Option<u64>,
) -> anyhow::Result<()> {
    use dugite_consensus::forecast::forecast_for;
    use dugite_primitives::time::SlotNo;

    // Measure the timeout from the last LEDGER PROGRESS, not from when parking
    // began. A header far beyond the forecast horizon legitimately takes many
    // blocks of catch-up apply to come into range (the gap can be ~a stability
    // window ≈ thousands of blocks). As long as the ledger keeps advancing the
    // peer is doing its job — disconnecting it would starve the very blockfetch
    // that closes the gap, wedging the whole sync (all peers churn on
    // "beyond forecast horizon", ledger can never advance). Only a genuinely
    // stalled ledger (no apply progress at all for FORECAST_PARK_TIMEOUT) drops
    // the peer. Mirrors cardano-node, which blocks ChainSync at the forecast
    // horizon and waits for the ledger rather than dropping the upstream peer.
    let mut last_progress = std::time::Instant::now();
    let mut wakes: u32 = 0;
    // Issue #742: track total park duration so we can emit a rate-limited
    // WARN when a peer has been parked for >60s. In genesis bulk-sync mode
    // the park is expected (no timeout), but being silent at DEBUG only
    // meant this failure mode was invisible at default log level.
    let park_start = std::time::Instant::now();
    let mut last_warn = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(120))
        .unwrap_or(std::time::Instant::now());
    const PARK_WARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
    loop {
        let view = ledger_view.load();
        // The forecast bound is 3k/f in every era: Haskell's
        // `ledgerViewForecastAt` uses `SL.stabilityWindow globals`, and
        // `mkShelleyGlobals` sets that to `computeStabilityWindow` (3k/f), never
        // `computeRandomnessStabilisationWindow` (4k/f)
        // (ouroboros-consensus 5.4.0.1 `Shelley/Ledger/SupportsProtocol.hs:67,77,
        // 117,127`; cardano-ledger `Shelley/StabilityWindow.hs`). A header in
        // [3k/f, 4k/f) past the tip is one Haskell refuses to forecast; it must
        // wait, not be validated against a view Haskell has no ledger view for
        // (#1251). `validate_header_full` already bounds by 3k/f.
        // Byron (PBFT) forecasts `2k` slots past the tip: `maxFor = s + 1 + 2k`
        // (ouroboros-consensus 5.4.0.1 `Byron/Ledger/Ledger.hs:316-323`, exclusive
        // bound, which `forecast_for` implements). Haskell's `Origin -> 2k` arm is
        // dead: `at = NotOrigin lastSlot` with `cvsLastSlot` 0 at genesis, so the
        // bound before the first block is `0 + 1 + 2k`; `byron_k` below makes an
        // Origin ledger forecast from slot 0 the same way.
        let stability_window = match byron_k {
            Some(k) => k.saturating_mul(2),
            None => view.stability_window_3kf,
        };
        // For the forecast-horizon check we prefer the **freshest** tip slot
        // available — the watch-channel value updated on every block apply
        // (issue #654) — rather than `view.last_applied_slot`, which during
        // catch-up sync may lag behind because `publish_ledger_view` is
        // throttled (#698 perf gate).  Without this, the chainsync client
        // would wake on `tip_rx.changed()` but still see the stale
        // LedgerView, re-park, and eventually hit the
        // FORECAST_PARK_TIMEOUT cap — exactly the regression that follows
        // the gate land.
        let latest_tip_slot = *tip_rx.borrow();
        let tip_slot_no = if latest_tip_slot > 0 {
            Some(SlotNo(latest_tip_slot))
        } else {
            view.last_applied_slot
        };
        let tip_slot_no = if byron_k.is_some() {
            tip_slot_no.or(Some(SlotNo(0)))
        } else {
            tip_slot_no
        };
        match forecast_for(tip_slot_no, stability_window, SlotNo(header_slot)) {
            Ok(()) => return Ok(()),
            Err(out) => {
                let genesis_bulk_sync = gsm_snapshot_rx
                    .is_some_and(|rx| rx.borrow().state != crate::gsm::GenesisSyncState::CaughtUp);
                // Praos from-genesis resync is bulk sync too, but GSM is always
                // `CaughtUp` so `genesis_bulk_sync` can't see it. Detect "behind
                // the network" from the tip gap: if the highest peer-reported
                // tip leads our local tip by more than a (per-era) stability
                // window, our ledger is legitimately lagging the header tip and
                // a header beyond the horizon is normal apply lag — be patient
                // (`FORECAST_PARK_TIMEOUT_BULK`) rather than churning the peer.
                // The signal only selects the timeout magnitude; both bounds are
                // finite so a genuine wedge is always surfaced (a stale or
                // peer-inflated `network_tip_slot` can only lengthen detection,
                // never cause an infinite silent park).
                let park_timeout =
                    forecast_park_timeout(network_tip_slot, latest_tip_slot, stability_window);
                let behind_network_tip = park_timeout == FORECAST_PARK_TIMEOUT_BULK;
                let elapsed = last_progress.elapsed();
                if elapsed >= park_timeout && !genesis_bulk_sync {
                    return Err(anyhow::anyhow!(
                        "ChainSync: {peer_addr} header slot {} beyond forecast horizon \
                         (tip {:?}, max_for {}) — no ledger progress for {:?} \
                         (behind_network_tip={}, network_tip={}); disconnecting",
                        header_slot,
                        out.at,
                        out.max_for.0,
                        park_timeout,
                        behind_network_tip,
                        network_tip_slot
                    ));
                }
                // Issue #742: emit a rate-limited WARN when a peer has been
                // parked beyond the WARN interval (default 60s). This makes
                // the stale-view deadlock visible at default log level.
                // In non-genesis mode the hard timeout fires at 60s anyway,
                // so the warn is primarily for the genesis bulk-sync park.
                let total_parked = park_start.elapsed();
                if total_parked >= PARK_WARN_INTERVAL && last_warn.elapsed() >= PARK_WARN_INTERVAL {
                    warn!(
                        %peer_addr,
                        header_slot,
                        tip = ?out.at,
                        max_for = out.max_for.0,
                        parked_secs = total_parked.as_secs(),
                        genesis_bulk_sync,
                        behind_network_tip,
                        network_tip_slot,
                        park_timeout_secs = park_timeout.as_secs(),
                        "ChainSync: peer has been parked on forecast horizon for >{}s; \
                         check that publish_ledger_view is firing after replay \
                         (issue #742 — stale tip watch causes permanent park in \
                         genesis bulk-sync mode)",
                        PARK_WARN_INTERVAL.as_secs(),
                    );
                    last_warn = std::time::Instant::now();
                }
                debug!(
                    %peer_addr,
                    header_slot,
                    tip = ?out.at,
                    max_for = out.max_for.0,
                    wakes,
                    "ChainSync: header beyond forecast horizon; parking on tip advance"
                );
                // In genesis bulk sync, park indefinitely (re-check on a
                // periodic tick as well as tip advance) — never disconnect.
                let remaining = if genesis_bulk_sync {
                    std::time::Duration::from_secs(5)
                } else {
                    park_timeout.saturating_sub(elapsed)
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(()),
                    res = tip_rx.changed() => {
                        if res.is_err() {
                            // Sender dropped → node shutdown path. Let the
                            // outer cancel handling take over.
                            return Ok(());
                        }
                        wakes = wakes.saturating_add(1);
                        // The ledger advanced — the peer is helping close the
                        // gap. Reset the no-progress timer and re-check.
                        last_progress = std::time::Instant::now();
                    }
                    _ = tokio::time::sleep(remaining) => {
                        if genesis_bulk_sync {
                            // Re-loop: re-read the GSM state and the horizon
                            // (the LoE/ledger may have advanced without a
                            // tip_rx wake under throttling). No disconnect.
                            continue;
                        }
                        return Err(anyhow::anyhow!(
                            "ChainSync: {peer_addr} header slot {} beyond forecast horizon \
                             — no ledger progress for {:?} \
                             (behind_network_tip={}, network_tip={}); disconnecting",
                            header_slot,
                            park_timeout,
                            behind_network_tip,
                            network_tip_slot
                        ));
                    }
                }
            }
        }
    }
}

/// Decode the slot number from a raw Byron header CBOR.
///
/// `byron_header_cbor` is the array(5) header
/// `[protocol_magic, prev_hash, body_proof, consensus_data, extra_data]`
/// extracted from the Byron HFC + `ABoundaryOrRegular` wrappers.
///
/// * EBB (`is_ebb == 0`): `consensus_data = [uint(epoch), array(1)[difficulty]]`
///   (matching Haskell `ABoundaryConsensusData`), slot = `epoch * epoch_length`.
/// * Main block (`is_ebb == 1`):
///   `consensus_data = [array(2)[epoch, rel_slot], issuer, array(1)[difficulty], block_sig]`,
///   slot = `epoch * epoch_length + rel_slot`.
///
/// `byron_epoch_length == 0` selects the mainnet formula
/// (`epoch * 21_600 + rel_slot`, derived from `(epoch * 432_000) / 20`).
/// Byron header → `(absolute_slot, difficulty)`.
///
/// `difficulty` is Byron's chain-length counter (the block-number
/// equivalent used for the Genesis candidate fragments).
fn decode_byron_header_slot_difficulty(
    byron_header_cbor: &[u8],
    is_ebb: u8,
    byron_epoch_length: u64,
) -> Option<(u64, u64)> {
    use minicbor::Decoder;

    let mut dec = Decoder::new(byron_header_cbor);
    // header = array(5) [protocol_magic, prev_hash, body_proof, consensus_data, extra_data]
    if dec.array().ok()? != Some(5) {
        return None;
    }
    let _protocol_magic = dec.u64().ok()?;
    dec.skip().ok()?; // prev_hash
    dec.skip().ok()?; // body_proof

    // consensus_data
    let (epoch, rel_slot, difficulty) = match is_ebb {
        0 => {
            // EBB: consensus_data = [uint(epoch), array(1)[difficulty]]
            if dec.array().ok()? != Some(2) {
                return None;
            }
            let epoch = dec.u64().ok()?;
            if dec.array().ok()? != Some(1) {
                return None;
            }
            let difficulty = dec.u64().ok()?;
            (epoch, 0u64, difficulty)
        }
        1 => {
            // Main: consensus_data =
            //   [array(2)[epoch, rel_slot], issuer, array(1)[difficulty], block_sig]
            if dec.array().ok()? != Some(4) {
                return None;
            }
            if dec.array().ok()? != Some(2) {
                return None;
            }
            let epoch = dec.u64().ok()?;
            let rel_slot = dec.u64().ok()?;
            dec.skip().ok()?; // issuer
            if dec.array().ok()? != Some(1) {
                return None;
            }
            let difficulty = dec.u64().ok()?;
            (epoch, rel_slot, difficulty)
        }
        _ => return None,
    };

    let slot = if byron_epoch_length > 0 {
        epoch
            .checked_mul(byron_epoch_length)?
            .checked_add(rel_slot)?
    } else {
        epoch
            .checked_mul(MAINNET_BYRON_SLOTS_PER_EPOCH)?
            .checked_add(rel_slot)?
    };
    Some((slot, difficulty))
}

/// Convert a `dugite_primitives::block::Point` to a network `codec::Point`.
fn to_codec_point(p: &Point) -> CodecPoint {
    match p {
        Point::Origin => CodecPoint::Origin,
        Point::Specific(slot, hash) => {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(hash.as_ref());
            CodecPoint::Specific(slot.0, arr)
        }
    }
}

/// Convert a network `codec::Point` to a `dugite_primitives::block::Point`.
fn from_codec_point(p: &CodecPoint) -> Point {
    match p {
        CodecPoint::Origin => Point::Origin,
        CodecPoint::Specific(slot, hash) => Point::Specific(
            dugite_primitives::time::SlotNo(*slot),
            dugite_primitives::hash::Hash32::from_bytes(*hash),
        ),
    }
}

/// Inputs to `build_known_points`.
///
/// This struct exists as a seam between the live `chainsync_client_task` and
/// the pure point-construction logic so the latter can be unit/property-tested
/// without spinning up a ChainDB / LedgerState.
#[derive(Debug, Clone)]
pub(crate) struct KnownPointsInputs {
    /// Current ledger tip (`Point::Origin` if no blocks applied).
    pub(crate) ledger_tip: Point,
    /// Most-recent canonical points from the VolatileDB (oldest at the end of
    /// the slice is fine — relative order is preserved, duplicates dropped).
    /// Typically `ChainDB::get_chain_points(N)`.
    pub(crate) volatile_chain_points: Vec<Point>,
    /// ImmutableDB tip — the finalized anchor that *every* peer on the network
    /// is expected to know. Issue #552: must be unconditionally included so a
    /// peer that is behind our ledger tip but ahead of our immutable tip can
    /// still find an intersection.
    pub(crate) immutable_tip: Option<Point>,
    /// Sparse historical anchor points sampled from older ImmutableDB chunks
    /// (typically one per chunk). Provides ancestor coverage for peers that
    /// have rolled back past our immutable tip or are on a deep fork.
    pub(crate) deep_historical: Vec<Point>,
    /// Set when the VolatileDB blocks above the ledger tip do not connect to
    /// the ledger tip (e.g. orphan fork blocks left over by a flushed fork
    /// snapshot). In that mode we must *not* offer volatile points — only the
    /// canonical ImmutableDB anchors are safe.
    pub(crate) chain_diverged: bool,
}

impl Default for KnownPointsInputs {
    fn default() -> Self {
        Self {
            ledger_tip: Point::Origin,
            volatile_chain_points: Vec::new(),
            immutable_tip: None,
            deep_historical: Vec::new(),
            chain_diverged: false,
        }
    }
}

/// Build the ChainSync `known_points` list offered to a peer in
/// `MsgFindIntersect`.
///
/// # Order (newest → oldest)
///
/// 1. **ImmutableDB tip** — always included when non-Origin. This is the
///    single most important anchor: a finalized point that every peer on the
///    correct network is guaranteed to know. Mirrors Haskell ouroboros-consensus
///    `chainSyncClientPipelined`, which anchors candidate fragments at the
///    LedgerDB immutable tip.
/// 2. **Ledger tip** — current applied tip (if non-Origin and not already
///    covered by the immutable tip).
/// 3. **Volatile recent points** — Haskell's `mkOffsets` selection over the
///    k window of the selected chain, down to the oldest rollback point
///    (skipped when `chain_diverged` to avoid offering orphan fork blocks).
/// 4. **Deep historical anchors** — one point per older ImmutableDB chunk,
///    giving exponential-ish coverage back to genesis. Lets a peer recover
///    from forks deeper than our volatile window.
/// 5. **Origin** — final fallback.
///
/// # Issue #552
///
/// Before this refactor, the "ledger leads" branch (the common case at a
/// stable tip) offered `ledger_tip + last 10 volatile points` only. When a
/// peer's chain was strictly behind our ledger tip, none of those points
/// matched the peer's chain prefix and the intersection landed at Origin,
/// after which the node never re-intersected — visible as "tip-age growing"
/// while no headers arrived. The fix is to *always* include the immutable
/// tip + sparse deep history in the known_points list, regardless of branch.
///
/// # Determinism & uniqueness
///
/// - Duplicates are dropped (first-occurrence wins).
/// - `Point::Origin` is filtered out everywhere except the explicit final
///   fallback (so it always appears exactly once at the end).
/// - Empty chain (everything Origin / empty) yields `[Origin]`.
///
/// # Output bound
///
/// Capped at `MAX_KNOWN_POINTS` to keep `MsgFindIntersect` under the Haskell
/// peer's payload limit. Inputs beyond the cap are silently truncated; the
/// caller is expected to size `volatile_chain_points` / `deep_historical`
/// sensibly (typical: at most 18 `mkOffsets` points for k = 2160, plus 8;
/// the window points precede the deep anchors, so the anchors are cut first).
pub(crate) fn build_known_points(inp: &KnownPointsInputs) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(MAX_KNOWN_POINTS);

    let push_unique = |out: &mut Vec<Point>, p: Point| {
        if p == Point::Origin {
            return;
        }
        if out.len() >= MAX_KNOWN_POINTS - 1 {
            // Reserve one slot for the final Origin entry.
            return;
        }
        if !out.contains(&p) {
            out.push(p);
        }
    };

    // Order matters: `MsgFindIntersect` returns the FIRST point in this list
    // that is on the peer's chain, so the list MUST be NEWEST-FIRST for an
    // up-to-date peer to intersect at OUR TIP.  If the immutable tip is listed
    // first (as it was for issue #552), an up-to-date peer intersects at the
    // immutable tip instead and then re-streams the entire volatile window
    // (every block between the immutable tip and our real tip — up to the
    // background-maintenance retention window, ~10 k blocks) which we already
    // have.  That wasted re-stream drives `prune_already_known_pending_headers`
    // (the #1 CPU consumer during bulk sync) and a peer reconnection churn.
    // Issue #552 only requires the immutable tip to be PRESENT so a peer behind
    // our ledger tip but ahead of our immutable tip can still find an
    // intersection — it does NOT require it to be first.  A behind peer simply
    // falls through the newer points it doesn't have and matches the immutable
    // tip / deep-historical anchors lower in the list.
    //
    // Issue #927: the ledger-tip-first order is only newest-first while
    // ledger >= immutable.  When the ledger tip is BEHIND the immutable tip
    // (crash recovery, #926 index hole, replay apply-failure), offering the
    // stale ledger tip first makes every up-to-date peer intersect there, and
    // its protocol-mandated initial rollback to that sub-immutable point used
    // to trip the #699 guard — every peer disconnected ~1 s after handshake,
    // forever.  In that state the immutable tip must precede the stale ledger
    // tip (true newest-first by slot); a peer matching the immutable tip lets
    // the gap-bridge advance the ledger from ChainDB.
    let ledger_slot = inp.ledger_tip.slot().map(|s| s.0).unwrap_or(0);
    let immutable_slot = inp
        .immutable_tip
        .as_ref()
        .and_then(|p| p.slot())
        .map(|s| s.0)
        .unwrap_or(0);
    let ledger_behind_immutable = immutable_slot > ledger_slot;

    if ledger_behind_immutable {
        // #927 anomalous state — newest-first by slot: volatile points are
        // anchored at the immutable tip (above it), then the immutable tip,
        // then the stale ledger tip as a fallback for peers that are behind
        // our immutable tip but still carry our applied prefix.
        if !inp.chain_diverged {
            for p in &inp.volatile_chain_points {
                push_unique(&mut out, p.clone());
            }
        }
        if let Some(imm) = inp.immutable_tip.clone() {
            push_unique(&mut out, imm);
        }
        push_unique(&mut out, inp.ledger_tip.clone());
    } else {
        // 1. Ledger tip — our canonical applied tip; valid even when the
        //    surrounding volatile chain is divergent.  An up-to-date peer matches
        //    here and streams forward with no re-fetch of already-applied blocks.
        push_unique(&mut out, inp.ledger_tip.clone());

        // 2. Volatile recent points (newest → older) — skipped when chain_diverged.
        //    `get_chain_points` returns these newest-first; the tip itself dedupes
        //    against the ledger tip above.
        if !inp.chain_diverged {
            for p in &inp.volatile_chain_points {
                push_unique(&mut out, p.clone());
            }
        }

        // 3. ImmutableDB tip — unconditionally INCLUDED (issue #552), now after the
        //    volatile window so it only serves as the fallback intersection for a
        //    peer that is behind our volatile window.
        if let Some(imm) = inp.immutable_tip.clone() {
            push_unique(&mut out, imm);
        }
    }

    // 4. Deep historical anchors from older ImmutableDB chunks (newest → oldest).
    for p in &inp.deep_historical {
        push_unique(&mut out, p.clone());
    }

    // 5. Final fallback — Origin always closes the list.
    out.push(Point::Origin);
    out
}

/// #927: should the immutable-tip guard exempt this `MsgRollBackward`?
///
/// The server's initial rollback to the exact point it answered in
/// `MsgIntersectFound` is protocol-mandated, not evidence — Haskell's
/// ChainSync client re-anchors the candidate fragment at the intersection
/// without ever running the rollback-validity check on it. dugite's #699
/// immutable-tip guard used to disconnect peers for this mandated rollback
/// whenever the agreed intersection sat below the immutable tip, which with
/// a persistent ledger<immutable state (#926 index hole, replay
/// apply-failure) meant EVERY honest peer was dropped ~1 s after handshake.
///
/// Exempt iff ALL hold:
/// - it is the initial (first post-intersection) rollback,
/// - the rollback point equals the agreed intersection exactly (slot+hash —
///   a lying server that answers one point and rolls back to another stays
///   guarded),
/// - the point is at-or-above our applied ledger tip: streaming forward from
///   there is pure progress. An initial rollback BELOW the ledger tip keeps
///   the #699 disconnect (divergent-peer stall shape). In the healthy
///   ledger>=immutable state the exemption is unreachable, because the guard
///   only fires for rollback < immutable <= ledger.
pub(crate) fn is_exempt_initial_agreed_rollback(
    is_initial: bool,
    rollback_slot: u64,
    rollback_hash: Option<[u8; 32]>,
    agreed_intersection: Option<(u64, [u8; 32])>,
    ledger_tip_slot: u64,
) -> bool {
    is_initial
        && agreed_intersection.is_some_and(|(s, h)| s == rollback_slot && rollback_hash == Some(h))
        && rollback_slot >= ledger_tip_slot
}

/// Upper bound on the number of points sent in a single `MsgFindIntersect`.
/// Haskell ouroboros-network accepts up to ~32 points in the request payload;
/// we cap conservatively below that.
pub(crate) const MAX_KNOWN_POINTS: usize = 24;

/// Default count of deep historical anchors requested from older ImmutableDB
/// chunks (passed to `ChainDB::get_immutable_historical_points`).
pub(crate) const DEEP_HISTORICAL_DEPTH: usize = 8;

/// Classification of a server response received while the ChainSync client is
/// in `StIntersect` — i.e. immediately after sending `MsgFindIntersect`, before
/// any streaming `MsgRequestNext`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntersectOutcome {
    /// Legitimate StIntersect reply: an intersection point was found.
    Found,
    /// Legitimate StIntersect reply: no intersection within our offered points.
    NotFound,
    /// A server *next-phase* response (`MsgRollForward` / `MsgRollBackward` /
    /// `MsgAwaitReply`) seen while in StIntersect. On a reused (resubscribed)
    /// mux this is prior-session residue: the previous ChainSync run pipelined
    /// `MsgRequestNext` and the server's reply was still in-flight in the kernel
    /// socket buffer when the peer was demoted+re-promoted without TCP teardown;
    /// the ingress task then routes it onto this fresh channel. It is provably
    /// NOT a reply to our `MsgFindIntersect` — the client never pipelines a
    /// request before intersection (see `try_find_intersect`) — so it is safe to
    /// discard and re-read. (Haskell typed-protocols treats a next-phase message
    /// in StIntersect as a wire-state violation and tears the run down; we
    /// recover in place for this known stale-only case instead.)
    StaleNextPhase,
    /// Any other message — client-agency `MsgRequestNext` / `MsgFindIntersect` /
    /// `MsgDone`, or anything unexpected: a genuine protocol violation.
    Invalid,
}

/// Classify a message received while in `StIntersect`. Pure and *total* over
/// every `ChainSyncMessage` variant (no wildcard arm, so adding a protocol
/// message forces an update here). See [`IntersectOutcome`] / `try_find_intersect`.
pub(crate) fn classify_intersect_response(msg: &ChainSyncMessage) -> IntersectOutcome {
    match msg {
        ChainSyncMessage::MsgIntersectFound { .. } => IntersectOutcome::Found,
        ChainSyncMessage::MsgIntersectNotFound { .. } => IntersectOutcome::NotFound,
        ChainSyncMessage::MsgRollForward { .. }
        | ChainSyncMessage::MsgRollBackward { .. }
        | ChainSyncMessage::MsgAwaitReply => IntersectOutcome::StaleNextPhase,
        ChainSyncMessage::MsgRequestNext
        | ChainSyncMessage::MsgFindIntersect(_)
        | ChainSyncMessage::MsgDone => IntersectOutcome::Invalid,
    }
}

/// How a ChainSync client that did not fail ended: Haskell's
/// `ChainSyncClientResult` (ouroboros-consensus 5.5.0.0
/// `MiniProtocol/ChainSync/Client.hs`). The peer did nothing wrong, and keeps
/// its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChainSyncClientResult {
    /// We were asked to stop.
    AskedToTerminate,
    /// No intersection in the last k blocks of our chain.
    ForkTooDeep,
    /// There was one, and there is none any more.
    NoMoreIntersection,
    /// The peer rolled back to before the intersection.
    RolledBackPastIntersection,
}

impl ChainSyncClientResult {
    /// How long the peer is not promoted again: ouroboros-consensus 5.5.0.0
    /// `Node/ExitPolicy.hs` L25-37.
    pub(crate) fn repromote_delay(self) -> std::time::Duration {
        std::time::Duration::from_secs(match self {
            Self::ForkTooDeep | Self::NoMoreIntersection => 120,
            Self::RolledBackPastIntersection => 180,
            Self::AskedToTerminate => 10,
        })
    }

    /// End the client here, with `outstanding` requests unanswered. The first
    /// of them was answered `MsgAwaitReply` at `awaiting_since`, if it was.
    pub(crate) fn with_outstanding(
        self,
        outstanding: usize,
        awaiting_since: Option<tokio::time::Instant>,
    ) -> ChainSyncEnd {
        ChainSyncEnd {
            result: self,
            outstanding,
            awaiting_since,
        }
    }
}

/// Where [`chainsync_client_task`] ended without a failure. Its caller collects
/// the outstanding replies and sends `MsgDone` ([`drain_pipeline_and_terminate`]),
/// so a client can end at any point where it is not in the middle of an
/// exchange other than `MsgRequestNext`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) struct ChainSyncEnd {
    pub(crate) result: ChainSyncClientResult,
    /// Requests that the server has still to answer.
    pub(crate) outstanding: usize,
    /// When it said that the first of them has to wait for a new block.
    pub(crate) awaiting_since: Option<tokio::time::Instant>,
}

/// How long a server has for its next message, unless it said that it is at its
/// tip: `shortWait`, the `StNext StCanAwait` limit of `timeLimitsChainSync`
/// (cardano-diffusion 1.4.1.0 `Codec/TimeLimits.hs`).
pub(crate) const CHAINSYNC_CAN_AWAIT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10);

/// How deep the ChainSync pipeline may run, given the currently-known gap
/// between our candidate tip and the peer's reported tip (#910).
///
/// # Haskell alignment
///
/// `Ouroboros.Network.Protocol.ChainSync.PipelineDecision`'s
/// `pipelineDecisionLowHighMark` decides `Pipeline` vs `Collect` vs `Request`
/// from BOTH the current depth `n` AND the block-number distance between the
/// client's tip and the server's tip. When the client has caught up
/// (`cliTipBlockNo >= srvTipBlockNo`) it stops pipelining and issues plain
/// non-pipelined requests, so the pipeline sits at depth `Z` (zero) at the tip.
/// That is what makes `drainThePipe`-before-`MsgDone` cheap in cardano-node.
///
/// Dugite used to blast `high_mark` (default 300) `MsgRequestNext` at session
/// start and refill to `high_mark` whenever `!at_tip`, with no gap term. At the
/// tip that parks 200–300 unanswered requests in the server's read queue
/// indefinitely — the server only answers them as new blocks are minted — so a
/// demotion could never drain, and the residue landed on the next session's
/// resubscribed channel (the observed `317 stale next-phase responses in
/// StIntersect`, 45 reconnects in one 19 h preprod log).
///
/// The floor of 1 is Haskell's `Request` case: even with no known gap we keep
/// exactly one request outstanding so the server has something to answer when
/// the next block arrives, and the loop can never wedge on a zero-depth
/// pipeline.
pub(crate) fn pipeline_target_depth(gap_blocks: u64, high_mark: usize) -> usize {
    gap_blocks.min(high_mark as u64).max(1) as usize
}

/// Drain every outstanding pipelined ChainSync response, then send `MsgDone`
/// (#910).
///
/// # Haskell alignment
///
/// `Ouroboros/Network/Protocol/ChainSync/ClientPipelined.hs` makes `SendMsgDone`
/// constructible **only** at pipeline depth `Z`; the consensus client's
/// `drainThePipe` (`ChainSync/Client.hs`, `terminateAfterDrain`) therefore
/// collects and discards every outstanding pipelined response before
/// terminating. `PeerStateActions.deactivatePeerConnection` then waits for the
/// protocol to finish before the peer becomes Warm with the mux still alive,
/// and `network-mux`'s `runMiniProtocol` refuses to start a new instance unless
/// the previous one is `StatusIdle`. Together those three make it structurally
/// impossible for a fresh ChainSync instance to receive a frame belonging to
/// the prior instance.
///
/// Dugite's analogue: the client's task drains before it reports a clean end,
/// and a failed drain is a failed client, which ends the connection.
///
/// `MsgAwaitReply` does NOT consume a pipelined request (the server still owes
/// the eventual `MsgRollForward`/`MsgRollBackward`), so it is discarded without
/// decrementing — the same accounting the main loop uses.
///
/// # Time limits
///
/// `terminateAfterDrain` runs inside the client, so each reply is still held to
/// the limits of `StNext`: 10 s, and 601-911 s once the server has said
/// `MsgAwaitReply`. A server that exceeds them has failed. (Haskell has no limit
/// after `MsgAwaitReply` for a trustable peer.) When the governor asked for the
/// end, the 300 s of `deactivatePeerConnection` apply on top.
///
/// Returns the number of frames discarded.
pub(crate) async fn drain_pipeline_and_terminate(
    channel: &mut MuxChannel,
    peer_addr: SocketAddr,
    mut outstanding: usize,
    awaiting_since: Option<tokio::time::Instant>,
) -> Result<usize, anyhow::Error> {
    use dugite_network::protocol::chainsync::server::{
        CHAINSYNC_MUST_REPLY_TIMEOUT_MAX, CHAINSYNC_MUST_REPLY_TIMEOUT_MIN,
    };
    let must_reply_by = |since: tokio::time::Instant| {
        since
            + rand::Rng::random_range(
                &mut rand::rng(),
                CHAINSYNC_MUST_REPLY_TIMEOUT_MIN..=CHAINSYNC_MUST_REPLY_TIMEOUT_MAX,
            )
    };
    let mut discarded = 0usize;
    let mut awaiting = awaiting_since.is_some();
    let short = tokio::time::Instant::now() + CHAINSYNC_CAN_AWAIT_TIMEOUT;
    // The client does not hold the server to these limits while it streams, so
    // the longer one may have passed already.
    let mut deadline = awaiting_since.map_or(short, |since| must_reply_by(since).max(short));

    while outstanding > 0 {
        let data = tokio::time::timeout_at(deadline, channel.recv())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "ChainSync drain from {peer_addr} timed out with {outstanding} \
                     responses still outstanding (discarded {discarded})"
                )
            })?
            .map_err(|e| anyhow::anyhow!("ChainSync drain recv failed: {e}"))?;
        let msg =
            cs_decode(&data).map_err(|e| anyhow::anyhow!("ChainSync drain decode failed: {e}"))?;
        discarded += 1;
        match msg {
            ChainSyncMessage::MsgRollForward { .. } | ChainSyncMessage::MsgRollBackward { .. } => {
                outstanding -= 1;
                awaiting = false;
                deadline = tokio::time::Instant::now() + CHAINSYNC_CAN_AWAIT_TIMEOUT;
            }
            // Server has no block yet; it still owes us the reply for this
            // request, so the depth is unchanged. It may say so once.
            ChainSyncMessage::MsgAwaitReply if !awaiting => {
                awaiting = true;
                deadline = must_reply_by(tokio::time::Instant::now());
            }
            other => {
                return Err(anyhow::anyhow!(
                    "ChainSync drain from {peer_addr}: unexpected message {other:?} \
                     (outstanding={outstanding})"
                ));
            }
        }
    }

    // Depth is now Z — `MsgDone` is legal (and, in Haskell, only now
    // constructible). Sending it leaves the server's responder idle so the mux
    // can host a fresh ChainSync instance after the next Warm→Hot promotion.
    channel
        .send(cs_encode(&ChainSyncMessage::MsgDone))
        .await
        .map_err(|e| anyhow::anyhow!("ChainSync drain MsgDone send failed: {e}"))?;
    Ok(discarded)
}

/// Is this the "the peer can only serve us from genesis" outcome? (#908)
///
/// Two wire results mean exactly the same thing once the deepest retry set —
/// which always ends in `Origin` — has been offered:
///
/// * `Some(Origin)` — the peer accepted only the genesis anchor;
/// * `None` — `MsgIntersectNotFound` for every point INCLUDING `Origin`, so the
///   peer's read pointer is at genesis regardless.
///
/// Treating `None` as "sync from Origin and see what happens" (the pre-#908
/// behaviour) wastes a round trip and defers the peer-quality verdict to
/// whether the peer happens to deliver a genesis-region header before hanging
/// up — which it usually does not, so the session died via the bearer and no
/// backoff was ever recorded. Haskell classifies this as `ForkTooDeep` at the
/// intersection, and so do we.
pub(crate) fn intersection_is_genesis_only(intersection: Option<&CodecPoint>) -> bool {
    matches!(intersection, None | Some(CodecPoint::Origin))
}

/// Read the reply to a `MsgFindIntersect` we just sent (the server is in
/// `StIntersect`), tolerating a bounded number of STALE next-phase responses.
///
/// Only `MsgIntersectFound` / `MsgIntersectNotFound` are legitimate here. On a
/// mux that was resubscribed after a warm demote+re-promote (no TCP teardown), a
/// next-phase response (`MsgRollForward` / `MsgRollBackward` / `MsgAwaitReply`)
/// from the PRIOR session can still be in-flight in the kernel socket buffer at
/// swap time and get routed onto this fresh channel by the ingress task. It is
/// provably NOT a reply to our `MsgFindIntersect` — the caller never pipelines a
/// request before intersection — so we discard it and re-read, up to
/// `max_stale_discard` (sized to the pipeline window: a demoted prior session
/// can leave that many responses in flight). Beyond that a genuinely broken
/// peer fails fast and falls
/// back to the pre-existing teardown+reconnect. Mirrors Haskell, whose
/// typed-protocols codec rejects a next-phase message in StIntersect as a
/// wire-state violation.
///
/// The client itself uses `read_intersect_reply_with_tip`; this form keeps
/// the reply-classification tests short.
#[cfg(test)]
pub(crate) async fn read_intersect_reply(
    channel: &mut MuxChannel,
    peer_addr: SocketAddr,
    max_stale_discard: u32,
    metrics: &crate::metrics::NodeMetrics,
) -> Result<Option<CodecPoint>, anyhow::Error> {
    read_intersect_reply_with_tip(channel, peer_addr, max_stale_discard, metrics)
        .await
        .map(|(point, _tip)| point)
}

/// The peer's tip as carried by `MsgIntersectFound` / `MsgIntersectNotFound`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IntersectReplyTip {
    pub(crate) slot: u64,
    pub(crate) hash: [u8; 32],
    pub(crate) block_number: u64,
}

/// Hold the server to the limit of `StIntersect`, `shortWait` as for the next
/// message (`timeLimitsChainSync`): 10 s for the answer to a `MsgFindIntersect`.
/// A server that exceeds it has failed.
async fn within_intersect_limit<T>(
    peer_addr: SocketAddr,
    answer: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(CHAINSYNC_CAN_AWAIT_TIMEOUT, answer)
        .await
        .map_err(|_| {
            anyhow::anyhow!("ChainSync: {peer_addr} did not answer MsgFindIntersect in time")
        })?
}

/// Read the reply to a `MsgFindIntersect` (see `read_intersect_reply` for the
/// stale next-phase residue handling), also returning the peer's tip.
pub(crate) async fn read_intersect_reply_with_tip(
    channel: &mut MuxChannel,
    peer_addr: SocketAddr,
    max_stale_discard: u32,
    metrics: &crate::metrics::NodeMetrics,
) -> Result<(Option<CodecPoint>, IntersectReplyTip), anyhow::Error> {
    let answer = read_intersect_answer(channel, peer_addr, max_stale_discard, metrics);
    within_intersect_limit(peer_addr, answer).await
}

async fn read_intersect_answer(
    channel: &mut MuxChannel,
    peer_addr: SocketAddr,
    max_stale_discard: u32,
    metrics: &crate::metrics::NodeMetrics,
) -> Result<(Option<CodecPoint>, IntersectReplyTip), anyhow::Error> {
    let mut discarded: u32 = 0;
    loop {
        let response = channel
            .recv()
            .await
            .map_err(|e| anyhow::anyhow!("ChainSync intersection response recv failed: {e}"))?;
        let intersect_msg = cs_decode(&response)
            .map_err(|e| anyhow::anyhow!("ChainSync intersection decode failed: {e}"))?;

        match intersect_msg {
            ChainSyncMessage::MsgIntersectFound {
                point,
                tip_slot,
                tip_hash,
                tip_block_number,
            } => {
                let prim_point = from_codec_point(&point);
                if discarded > 0 {
                    warn!(
                        %peer_addr,
                        discarded,
                        "ChainSync intersection found after discarding stale next-phase \
                         residue (reused-mux)",
                    );
                }
                // The advertised tip feeds the `dugite_max_peer_tip_slot`
                // gauge (display only; untrusted). It once also fed the forge
                // gate (#904, then #1728); no forging or "at tip" decision
                // reads it now.
                metrics.record_advertised_peer_tip(tip_slot);
                info!(
                    %peer_addr,
                    point = %prim_point,
                    tip_slot,
                    tip_block_number,
                    "ChainSync intersection found",
                );
                return Ok((
                    Some(point),
                    IntersectReplyTip {
                        slot: tip_slot,
                        hash: tip_hash,
                        block_number: tip_block_number,
                    },
                ));
            }
            ChainSyncMessage::MsgIntersectNotFound {
                tip_slot,
                tip_hash,
                tip_block_number,
            } => {
                if discarded > 0 {
                    warn!(
                        %peer_addr,
                        discarded,
                        "ChainSync no-intersection after discarding stale next-phase \
                         residue (reused-mux)",
                    );
                }
                info!(
                    %peer_addr,
                    tip_slot,
                    tip_block_number,
                    "ChainSync MsgIntersectNotFound",
                );
                // NotFound carries the peer's tip too (display only).
                metrics.record_advertised_peer_tip(tip_slot);
                return Ok((
                    None,
                    IntersectReplyTip {
                        slot: tip_slot,
                        hash: tip_hash,
                        block_number: tip_block_number,
                    },
                ));
            }
            other => match classify_intersect_response(&other) {
                IntersectOutcome::StaleNextPhase => {
                    discarded += 1;
                    if discarded > max_stale_discard {
                        return Err(anyhow::anyhow!(
                            "ChainSync: {discarded} stale next-phase responses in StIntersect \
                             from {peer_addr} (bound {max_stale_discard}); giving up (reconnect)"
                        ));
                    }
                    // Silently discard prior-session residue; the count is logged
                    // ONCE on recovery (the Found/NotFound arms) to avoid
                    // per-frame spam — a deeply-pipelined prior session can leave
                    // up to ~DUGITE_PIPELINE_DEPTH (default 300) frames in flight.
                    // loop re-reads
                }
                _ => {
                    return Err(anyhow::anyhow!(
                        "ChainSync unexpected response to MsgFindIntersect: {other:?}"
                    ))
                }
            },
        }
    }
}

/// Drop pending headers whose block is already stored in the local ChainDB.
///
/// Use **hash equality** rather than slot comparison: after a peer issues
/// `MsgRollBackward` at the live tip and switches to a competing fork, the new
/// fork's headers may carry slots that are at or below our current ledger tip
/// but with **different** hashes.  A slot-based filter (`h.slot > applied_slot`)
/// drops those fork headers, leaving BlockFetch unable to assemble the parent
/// chain — `walk_chain_back` from the new fork's tip terminates inside an
/// unreachable orphan island, chain selection silently never fires
/// `TriggeredFork`, and the node remains stuck on the abandoned fork until
/// restart (which then sees no canonical snapshot and falls back to genesis
/// replay).  Observed in production on 2026-04-26.
///
/// This matches Haskell `ouroboros-consensus`: `theirFrag` retains every header
/// on the candidate fragment (anchored at the rollback / intersection point);
/// BlockFetch fetches every block on `theirFrag` not on `curChain`, regardless
/// of block number ordering.  Chain selection fires per-block via
/// `chainSelectionForBlock` once `preferCandidate` (block-number ordering)
/// favours the new fork.
// #767: the production callers (MsgRollForward + the refill ticker) now prune
// OFF the candidate_chains write lock via an inline retain-by-hash (snapshot →
// chain_db.read() alone → retain) to break the lock convoy, so this helper is
// now exercised only by the prune-semantics tests. Kept (with its regression
// tests) as the canonical statement of the prune rule.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn prune_already_known_pending_headers(
    headers: &mut Vec<PendingHeader>,
    chain_db: &dugite_storage::ChainDB,
) {
    use dugite_primitives::hash::Hash32;
    headers.retain(|h| !chain_db.has_block(&Hash32::from_bytes(h.hash)));
}

/// Pause refilling the ChainSync pipeline when this many unfetched headers
/// are queued in `pending_headers`.
///
/// During bulk sync from origin, ChainSync receives headers at network speed
/// (pipelined, header-sized) while BlockFetch (single-active, serial,
/// block-sized) fetches the corresponding bodies far slower.  Without a gate,
/// `pending_headers` would grow without bound until either OOM or — as
/// previously coded with a silent `drain(..)` cap — the oldest unfetched
/// headers were silently dropped.  Silent drops created permanent chain
/// gaps that `chain_sel` could never bridge: every reconnecting peer's
/// fragment also got drained, so no peer ever held the full sequence.
/// Observed live on preprod 2026-05-10: sync stalled at block 904108 and
/// every subsequent fork tip reported `fork unreachable — StoreButDontChange`
/// for ≥1.7 hours with no recovery path.
///
/// The fix is wire-level backpressure: when at the pause threshold, we stop
/// sending `MsgRequestNext`, the pipeline drains naturally, the peer pauses,
/// BlockFetch catches up, and refilling resumes once we cross
/// `PENDING_HEADERS_RESUME`.
pub(crate) const PENDING_HEADERS_PAUSE: usize = 10_000;

/// How many headers may arrive between full `pending_headers` prunes on the
/// MsgRollForward path.  Each header is still individually `has_block`-checked
/// on arrival (O(1)); the full O(pending) prune that drains
/// BlockFetch-completed entries runs only this often, turning the former
/// O(N²)-per-batch per-header scan into amortised O(N).  Bounded well below the
/// PAUSE/RESUME hysteresis gap so the transient over-count of not-yet-pruned
/// (but already-fetched) entries cannot meaningfully perturb the backpressure
/// gate.
pub(crate) const PENDING_PRUNE_INTERVAL: u32 = 256;

/// Resume refilling once `pending_headers` drops below this.  The gap
/// between PAUSE and RESUME is hysteresis — without it, the pipeline
/// would thrash on every fetched block.
pub(crate) const PENDING_HEADERS_RESUME: usize = 6_000;

/// Maximum size of a single header CBOR payload received via `MsgRollForward`.
///
/// B12: Without this cap, a malicious peer could send headers up to the MUX
/// frame limit (~65 KB) and fill `pending_headers` with
/// `PENDING_HEADERS_PAUSE × 65 KB ≈ 650 MB` of data.  Cardano Conway headers
/// are typically ≤ 2 KB; we allow 8 KB (4× safety margin) for future eras.
/// At that size: 10,000 × 8 KB = 80 MB peak, which is safe.
pub(crate) const MAX_HEADER_CBOR_BYTES: usize = 8_192;

/// Decide whether the ChainSync pipeline should send more `MsgRequestNext`.
///
/// Returns `true` only when:
///   - we are not at the peer's tip,
///   - the in-flight pipeline has drained to/below `low_mark`,
///   - the candidate fragment has room (hysteresis-gated by `*throttled`).
///
/// `*throttled` is updated as a side effect to track the hysteresis state:
///   - `pending_count >= PENDING_HEADERS_PAUSE`  → `*throttled = true`
///   - `pending_count <  PENDING_HEADERS_RESUME` → `*throttled = false`
///   - between the two thresholds, the previous state is preserved.
pub(crate) fn should_refill_pipeline(
    at_tip: bool,
    outstanding: usize,
    low_mark: usize,
    pending_count: usize,
    throttled: &mut bool,
) -> bool {
    if pending_count >= PENDING_HEADERS_PAUSE {
        *throttled = true;
    } else if pending_count < PENDING_HEADERS_RESUME {
        *throttled = false;
    }
    !at_tip && outstanding <= low_mark && !*throttled
}

/// How a peer exits [`run_csj_jumper_loop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JumperExit {
    /// Became a streaming role with its server cursor still at the normal
    /// intersection — fall straight through to the pipeline.
    Stream,
    /// Was PROMOTED (dynamo/objector `JumpToGoodPoint` accepted): the server
    /// cursor now sits at the far-ahead good point, so the caller MUST
    /// re-intersect at the frontier before streaming (#735). Without this,
    /// the promoted peer streams headers from the jump point, BlockFetch
    /// downloads a far-ahead disjoint range, VolatileDB gets an unreachable
    /// gap, and the single fetcher slot wedges (`fork unreachable`).
    ///
    /// Haskell avoids the gap because a jumper's candidate INHERITS the
    /// dynamo's fragment from the immutable tip (`jTheirFragment`) and
    /// BlockFetch serves bodies off that candidate; dugite's BlockFetch
    /// needs streamed header CBOR, so the architectural equivalent is to
    /// re-stream from the frontier — the gap headers died with the old
    /// dynamo anyway.
    StreamReintersect,
    /// Asked to stop. No request is outstanding.
    Done,
}

/// CSJ jumper protocol loop.
///
/// A jumper consumes `CsjInstruction`s from the registry: it offers
/// `MsgFindIntersect` jumps (and never `MsgRequestNext`), bisects on
/// rejection, and parks on its notify between jumps. Returns a
/// [`JumperExit`] (`Err` = protocol violation; the caller disconnects).
#[allow(clippy::too_many_arguments)]
async fn run_csj_jumper_loop(
    channel: &mut MuxChannel,
    peer_addr: SocketAddr,
    csj: &Arc<crate::csj::CsjRegistry>,
    notify: &tokio::sync::Notify,
    peer_state: &crate::genesis_peer_state::PeerChainState,
    byron_epoch_length: u64,
    cancel: &CancellationToken,
) -> Result<JumperExit> {
    use crate::csj::CsjInstruction;
    // Set when ANY accepted MsgFindIntersect moved the server cursor away
    // from the original intersection — a regular jump OR a JumpToGoodPoint
    // promotion handshake. A peer whose cursor jumped MUST re-intersect at
    // the frontier before streaming (#735): a backfilled dynamo (promoted
    // with `starting: None` after the old dynamo died) reaches RunNormally
    // directly, so keying this on the good-point handshake alone left it
    // streaming from its far-ahead jump point — the contiguity guard then
    // (correctly) declined every range and the sync stalled (observed live
    // on the mainnet CSJ soak, 2026-06-11 11:29).
    let mut cursor_jumped = false;
    loop {
        // Haskell reads the control message before each step (`nextStep`).
        if cancel.is_cancelled() {
            return Ok(JumperExit::Done);
        }
        match csj.next_instruction(&peer_addr) {
            CsjInstruction::RunNormally | CsjInstruction::Restart => {
                // Became dynamo/objector (or a disengaged peer that now runs
                // normal ChainSync). Fall through to the streaming pipeline.
                return Ok(if cursor_jumped {
                    JumperExit::StreamReintersect
                } else {
                    JumperExit::Stream
                });
            }
            CsjInstruction::Wait => {
                // 1s timeout is a safety net: even if a jump notification is
                // missed, the loop re-reads next_instruction and picks up a
                // pending jump (next_jump is set losslessly by setJumps).
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(JumperExit::Done),
                    _ = notify.notified() => {}
                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                }
            }
            instr @ (CsjInstruction::Jump(_) | CsjInstruction::JumpToGoodPoint(_)) => {
                let (ji, is_good_point) = match instr {
                    CsjInstruction::Jump(ji) => (ji, false),
                    CsjInstruction::JumpToGoodPoint(ji) => (ji, true),
                    _ => unreachable!(),
                };
                // A jump to Origin always intersects — skip the wire.
                let accepted = match ji.tip_point() {
                    None => true,
                    Some((slot, hash)) => {
                        let probe = vec![CodecPoint::Specific(slot, hash)];
                        let find = cs_encode(&ChainSyncMessage::MsgFindIntersect(probe));
                        channel.send(find).await.map_err(|e| {
                            anyhow::anyhow!("CSJ jump MsgFindIntersect send failed: {e}")
                        })?;
                        // Await exactly one intersect response. Asked to stop,
                        // the client still collects it: the server has agency.
                        let data = within_intersect_limit(peer_addr, async {
                            channel
                                .recv()
                                .await
                                .map_err(|e| anyhow::anyhow!("CSJ jump recv failed: {e}"))
                        })
                        .await?;
                        match cs_decode(&data)
                            .map_err(|e| anyhow::anyhow!("CSJ jump decode failed: {e}"))?
                        {
                            ChainSyncMessage::MsgIntersectFound { point, .. } => {
                                // Haskell: IntersectFound at any point OTHER
                                // than the probed one is InvalidJumpResponse.
                                let found = match from_codec_point(&point) {
                                    Point::Specific(s, h) => s.0 == slot && *h.as_bytes() == hash,
                                    Point::Origin => false,
                                };
                                if !found {
                                    return Err(anyhow::anyhow!(
                                        "CSJ: {peer_addr} InvalidJumpResponse \
                                         (IntersectFound at unexpected point)"
                                    ));
                                }
                                true
                            }
                            ChainSyncMessage::MsgIntersectNotFound { .. } => false,
                            other => {
                                return Err(anyhow::anyhow!(
                                    "CSJ: {peer_addr} unexpected jump response: {other:?}"
                                ));
                            }
                        }
                    }
                };
                let _ = byron_epoch_length; // jumps carry no Byron headers
                if accepted && ji.tip_point().is_some() {
                    // The server cursor moved to the accepted jump point —
                    // whatever role this peer later assumes, it must
                    // re-intersect at the frontier before streaming (#735).
                    cursor_jumped = true;
                }
                let replace = if is_good_point {
                    csj.process_good_point_result(&peer_addr, accepted)
                } else {
                    csj.process_jump_result(&peer_addr, ji.clone(), accepted)
                };
                if replace {
                    // updateChainSyncState: take the jump's fragment so the
                    // GDD sees this jumper's (now dynamo-aligned) candidate.
                    peer_state.replace_fragment(ji.fragment.clone());
                }
            }
        }
    }
}

/// Whether an intersection is one Haskell's client would not have found.
///
/// Haskell offers only the last k blocks of our chain (`Client.hs` L1056-1064:
/// "If not, we could never switch to this candidate chain anyway") and ends the
/// protocol on `MsgIntersectNotFound`, in every mode. dugite offers older
/// points too, so it applies the bound to the point found.
///
/// `recovering` is a state cardano-node does not have, since it opens no
/// connection before its ledger is on its chain: the ledger tip is behind the
/// immutable tip, or not on the stored chain. The ledger then needs a peer that
/// has blocks we do not, from wherever they meet. A peer whose own tip is on
/// our chain has none, and is held to the bound here too: followed, its
/// candidate would hold the Limit on Eagerness at our immutable tip.
async fn intersection_too_deep(
    chain_db: &Arc<RwLock<dugite_storage::ChainDB>>,
    in_window: bool,
    recovering: bool,
    peer_tip_hash: [u8; 32],
) -> bool {
    if in_window {
        return false;
    }
    !recovering
        || chain_db
            .read()
            .await
            .is_on_chain(&dugite_primitives::hash::Hash32::from_bytes(peer_tip_hash))
}

/// Re-intersect a freshly-promoted CSJ dynamo/objector at the frontier
/// (#735).
///
/// The promotion handshake (`JumpToGoodPoint`) left the peer's server
/// cursor at its last accepted jump point — potentially hundreds of
/// thousands of slots above our applied frontier. Streaming from there
/// would hand BlockFetch a far-ahead disjoint range (the `fork
/// unreachable` fetcher wedge). Re-anchor the session at the frontier so
/// the promoted peer streams the gap headers itself — the dugite
/// equivalent of Haskell's inherited `jTheirFragment` candidate (see
/// [`JumperExit::StreamReintersect`]).
///
/// Known points: selected tip → Haskell `mkOffsets` points over the k window
/// (see `dugite_storage::chain_db::mk_offsets`) → immutable tip.
/// `Ok(None)`: no intersection within k (`NoMoreIntersection`, Haskell's
/// `Jumping.Restart`, `Client.hs` L1284-1290). dugite also offers the immutable
/// tip, so the intersection found is held to [`intersection_too_deep`].
async fn reintersect_promoted_peer(
    channel: &mut MuxChannel,
    peer_addr: SocketAddr,
    chain_db: &Arc<RwLock<dugite_storage::ChainDB>>,
    peer_state: &crate::genesis_peer_state::PeerChainState,
    security_param: u64,
    recovering: bool,
) -> Result<Option<CodecPoint>> {
    let mut points: Vec<CodecPoint> = Vec::new();
    let window = {
        let db = chain_db.read().await;
        if let Some((slot, hash, _bn)) = db.get_tip_info() {
            points.push(CodecPoint::Specific(slot.0, *hash.as_bytes()));
        }
        let window = db.intersection_window(security_param);
        for p in dugite_storage::chain_db::select_intersection_points(&window, security_param) {
            if let Point::Specific(slot, hash) = p {
                let cp = CodecPoint::Specific(slot.0, *hash.as_bytes());
                if !points.contains(&cp) {
                    points.push(cp);
                }
            }
        }
        if let Some(Point::Specific(slot, hash)) = db.get_immutable_tip_point() {
            let cp = CodecPoint::Specific(slot.0, *hash.as_bytes());
            if !points.contains(&cp) {
                points.push(cp);
            }
        }
        window
    };
    if points.is_empty() {
        points.push(CodecPoint::Origin);
    }
    points.truncate(MAX_KNOWN_POINTS);

    let find = cs_encode(&ChainSyncMessage::MsgFindIntersect(points));
    channel
        .send(find)
        .await
        .map_err(|e| anyhow::anyhow!("CSJ reintersect MsgFindIntersect send failed: {e}"))?;
    let data = within_intersect_limit(peer_addr, async {
        channel
            .recv()
            .await
            .map_err(|e| anyhow::anyhow!("CSJ reintersect recv failed: {e}"))
    })
    .await?;
    match cs_decode(&data).map_err(|e| anyhow::anyhow!("CSJ reintersect decode failed: {e}"))? {
        ChainSyncMessage::MsgIntersectFound {
            point, tip_hash, ..
        } => {
            let found = from_codec_point(&point);
            if found != Point::Origin
                && intersection_too_deep(chain_db, window.contains(&found), recovering, tip_hash)
                    .await
            {
                info!(
                    %peer_addr,
                    intersection = %found,
                    security_param,
                    "CSJ: promoted peer has no intersection within k of our tip any more"
                );
                return Ok(None);
            }
            info!(
                %peer_addr,
                point = ?point,
                "CSJ: promoted peer re-intersected at frontier — streaming from there"
            );
            peer_state.set_anchor(match &point {
                CodecPoint::Specific(slot, hash) => {
                    crate::genesis_peer_state::FragAnchor::Point(*slot, *hash)
                }
                CodecPoint::Origin => crate::genesis_peer_state::FragAnchor::Origin,
            });
            Ok(Some(point))
        }
        ChainSyncMessage::MsgIntersectNotFound { .. } => {
            info!(%peer_addr, "CSJ: promoted peer no longer intersects our chain");
            Ok(None)
        }
        other => Err(anyhow::anyhow!(
            "CSJ: {peer_addr} unexpected reintersect response: {other:?}"
        )),
    }
}

/// Per-peer ChainSync client task.
///
/// Runs on a single MuxChannel, receives headers, and updates shared
/// candidate chain state. Does NOT fetch blocks — that's the
/// BlockFetch decision task's responsibility.
///
/// This matches the Haskell architecture where ChainSync and BlockFetch
/// run as independent threads sharing state via STM.
///
/// # Lifecycle
///
/// Called by `ConnectionLifecycleManager::make_chainsync_task()` when a peer
/// is promoted to Hot. Runs until it is asked to stop (`cancel`), it gives up on
/// the peer, a protocol error occurs, or the bearer closes. The first two are
/// [`ChainSyncEnd`]s, from which the caller ends the protocol.
///
/// When it returns the peer is out of the Genesis peer registry and of CSJ. The
/// caller removes its candidate chain.
///
/// # Protocol Flow
///
/// 1. **Build known points** — Walk backwards through volatile chain and
///    ledger state to build intersection candidates.
/// 2. **Find intersection** — Send `MsgFindIntersect` with the known points.
/// 3. **Pipeline headers** — Send a burst of `MsgRequestNext` up to `high_mark`,
///    then refill when outstanding drops to `low_mark`.
/// 4. **Update state** — For each `MsgRollForward`, add a `PendingHeader` to
///    the shared `candidate_chains` map. For `MsgRollBackward`, trim headers
///    after the rollback point.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn chainsync_client_task(
    channel: &mut MuxChannel,
    peer_addr: SocketAddr,
    candidate_chains: Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>>,
    chain_db: Arc<RwLock<dugite_storage::ChainDB>>,
    ledger_state: Arc<RwLock<dugite_ledger::LedgerState>>,
    // Issue #654 — lock-free read view of stable ledger state and a watch
    // channel that fires on every tip advance. The receive loop uses the
    // view to look up the per-call stability window without parking on
    // `ledger_state`, and parks on `tip_rx.changed()` when an incoming
    // header lies beyond the current forecast horizon (matches the
    // wake-on-tip-advance design in #652 C4).
    ledger_view: Arc<arc_swap::ArcSwap<super::ledger_view::LedgerView>>,
    mut ledger_tip_rx: watch::Receiver<u64>,
    // Issue #654 P1.b — seed Praos engine cloned per-call via
    // `validate_header_full_with_counters` (per-peer counter override,
    // see #652 C1). Read-only inside the task; the global Praos engine
    // is owned exclusively by the body-apply path on `Node`.
    consensus_seed: Arc<dugite_consensus::praos::OuroborosPraos>,
    // The full check of each header, run beside the enforced one.
    header_shadow: Arc<super::header_shadow::HeaderShadow>,
    byron_epoch_length: u64,
    // Ouroboros security parameter k (number of blocks before finality).
    // Mainnet: 2160, Preview: 432.  Rollbacks deeper than k blocks indicate
    // a dishonest peer and result in peer disconnection, matching Haskell's
    // `terminateAfterDrain RolledBackPastIntersection`.
    security_param: u64,
    // Active slots coefficient from Shelley genesis (0.05 on mainnet/preview).
    // Used to scale the rollback depth threshold from blocks to slots:
    // with coeff=0.05, ~20 slots per block, so k blocks ≈ k*20 slots.
    active_slots_coeff: (u64, u64),
    metrics: Arc<crate::metrics::NodeMetrics>,
    cancel: CancellationToken,
    // GSM event sender — emits PeerRegistered, BlockReceived, PeerTipUpdated,
    // PeerActive, PeerIdling events to the GSM actor. Uses try_send (non-blocking).
    gsm_event_tx: tokio::sync::mpsc::Sender<crate::gsm::GsmEvent>,
    // Shared peer-manager handle — used by the rollback-below-immutable
    // guard (#699) to record divergence witnesses.
    peer_manager: Arc<RwLock<super::networking::NodePeerManager>>,
    // Lossless per-peer Genesis chain state (candidate fragment, idling,
    // csLatestSlot) — the Haskell `ChainSyncState` TVar analogue. Written
    // synchronously at every protocol-message site; the GSM/GDD/LoE read it
    // directly (GsmEvents remain wakeup hints only).
    peer_registry: Arc<crate::genesis_peer_state::PeerStateRegistry>,
    // GSM state snapshot — gates the LoP bucket (active only while Syncing)
    // and the historicity check (PreSyncing/Syncing only).
    gsm_snapshot_rx: tokio::sync::watch::Receiver<crate::gsm::GsmSnapshot>,
    // Limit on Patience (capacity, rate) — `None` in praos mode or when
    // `EnableLoP=false` (Haskell ChainSyncLoPBucketDisabled).
    lop_params: Option<(u64, u64)>,
    // Historicity cutoff in seconds — `None` in praos mode (Haskell
    // `gcHistoricityCutoff = Nothing` → `HistoricityCheck.noCheck`).
    historicity_cutoff_secs: Option<u64>,
    // ChainSync Jumping coordinator — `None` in praos mode or when
    // `EnableCSJ=false` (Haskell `noJumping`: every peer streams normally).
    csj: Option<Arc<crate::csj::CsjRegistry>>,
) -> Result<ChainSyncEnd> {
    // Register this peer's shared chain state for the lifetime of the task.
    // The anchor starts at Origin (no intersection yet): csLatestSlot=None
    // keeps the peer out of GDD density comparisons (Gate 0) while
    // idling=false blocks a spurious GSM CaughtUp — exactly Haskell's fresh
    // `ChainSyncState`. Re-anchored after MsgIntersectFound below.
    // Deregistered on EVERY exit path (incl. `?` errors) by dropping it.
    let registration = crate::genesis_peer_state::Registration::new(&peer_registry, peer_addr);
    let peer_state = registration.state.clone();
    // CSJ registration MUST be removed on EVERY exit path — including
    // `?`-propagated protocol/IO errors (a dead dynamo's connection ends the
    // task via `?`, not the happy `Ok(())` return). A leaked Dynamo
    // registration is never backfilled, so every jumper parks forever and the
    // whole sync wedges. Mirrors Haskell's `bracket`-guaranteed
    // `unregisterClient` (→ `backfillDynamo`/`electNewObjector`). The Arc is
    // installed below once `csj.register` has actually run.
    struct CsjGuard {
        registered: Option<(Arc<crate::csj::CsjRegistry>, Arc<tokio::sync::Notify>)>,
        addr: SocketAddr,
    }
    impl Drop for CsjGuard {
        fn drop(&mut self) {
            if let Some((csj, notify)) = &self.registered {
                csj.unregister(&self.addr, notify);
            }
        }
    }
    let mut _csj_guard = CsjGuard {
        registered: None,
        addr: peer_addr,
    };
    // ═══════════════════════════════════════════════════════════════════════
    // Phase 1: Build known points for intersection
    // ═══════════════════════════════════════════════════════════════════════
    //
    // Walk backwards through the volatile chain and ledger state to collect
    // historical points. This gives the peer multiple candidates for finding
    // a common chain prefix, which is critical for recovery after forging
    // (our local tip may be a freshly-forged block the peer hasn't seen).

    // Snapshot the storage layer in one read-lock acquisition.
    //
    // The recent points are Haskell's `mkOffsets` selection over the current
    // selection's k window (see `dugite_storage::chain_db::mk_offsets`), not a
    // run of consecutive newest blocks: an intersection must be findable for
    // any fork up to k deep (Client.hs L1056-1064).
    let (chain_tip, intersection_window, volatile_chain_points, immutable_tip, deep_historical) = {
        let db = chain_db.read().await;
        let tip = db.get_tip().point;
        let window = db.intersection_window(security_param);
        let recent = dugite_storage::chain_db::select_intersection_points(&window, security_param);
        let imm = db.get_immutable_tip_point();
        let deep: Vec<Point> = db
            .get_immutable_historical_points(DEEP_HISTORICAL_DEPTH)
            .into_iter()
            .map(|(slot, hash)| Point::Specific(dugite_primitives::time::SlotNo(slot), hash))
            .collect();
        (tip, window, recent, imm, deep)
    };

    let ledger_tip = ledger_state.read().await.tip.point.clone();
    let ledger_slot = ledger_tip.slot().map(|s| s.0).unwrap_or(0);
    let chain_slot = chain_tip.slot().map(|s| s.0).unwrap_or(0);

    // Detect fork divergence: check if blocks after the ledger tip in
    // ChainDB actually connect. If not, the ImmutableDB (or volatile)
    // contains orphan fork blocks — we must exclude them from the
    // intersection offer.
    let mut chain_diverged = false;
    if chain_slot >= ledger_slot && ledger_tip != Point::Origin {
        let db = chain_db.read().await;
        // Point lookup: when the ledger tip is a Byron EBB, the next block is
        // the same-slot main block — a slot-only probe would skip it and
        // falsely flag divergence.
        let next = db
            .get_next_block_after_point(
                dugite_primitives::time::SlotNo(ledger_slot),
                ledger_tip
                    .hash()
                    .unwrap_or(&dugite_primitives::hash::Hash32::ZERO),
            )
            .inspect_err(|e| warn!(%peer_addr, "Cannot read the block after the ledger tip: {e}"));
        if let Ok(Some((_next_slot, _hash, cbor))) = next {
            if let Ok(block) = dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                &cbor,
                byron_epoch_length,
            ) {
                let ledger_hash = ledger_tip.hash();
                if ledger_hash.is_some_and(|h| h != block.prev_hash()) {
                    warn!(
                        %peer_addr,
                        "ChainDB fork divergence detected: blocks after ledger tip \
                         do not connect. Skipping volatile points in intersection.",
                    );
                    chain_diverged = true;
                }
            }
        }
    }

    // Build the known_points list via the pure helper (Issue #552):
    // always anchor on the ImmutableDB tip + deep historical samples so that a
    // peer behind our ledger tip but ahead of our immutable tip can still find
    // an intersection without us having to disconnect and retry.
    // `build_known_points` orders the offer differently in this state (#927);
    // the k-window check after the intersection applies only to the normal one.
    let ledger_behind_immutable = immutable_tip
        .as_ref()
        .and_then(|p| p.slot())
        .is_some_and(|s| s.0 > ledger_slot);
    let known_points = build_known_points(&KnownPointsInputs {
        ledger_tip: ledger_tip.clone(),
        volatile_chain_points,
        immutable_tip,
        deep_historical,
        chain_diverged,
    });

    info!(
        %peer_addr,
        chain_tip = %chain_tip,
        ledger_tip = %ledger_tip,
        known_points_count = known_points.len(),
        chain_diverged,
        "ChainSync intersection candidates",
    );
    for (i, p) in known_points.iter().enumerate() {
        debug!(%peer_addr, idx = i, point = %p, "known_point");
    }

    // ═══════════════════════════════════════════════════════════════════════
    // Phase 2: Find intersection with MsgFindIntersect (with retry)
    // ═══════════════════════════════════════════════════════════════════════
    //
    // Try progressively deeper points if the peer rejects our initial set.
    // This handles peers on a different fork or peers that have pruned recent
    // history.  Retry attempts use deeper ImmutableDB historical points
    // before falling back to Origin.

    /// Send MsgFindIntersect with the given points and return the result.
    async fn try_find_intersect(
        channel: &mut MuxChannel,
        peer_addr: SocketAddr,
        points: &[CodecPoint],
        metrics: &crate::metrics::NodeMetrics,
    ) -> Result<(Option<CodecPoint>, IntersectReplyTip), anyhow::Error> {
        let find_msg = cs_encode(&ChainSyncMessage::MsgFindIntersect(
            points
                .iter()
                .map(|p| match p {
                    CodecPoint::Origin => dugite_network::codec::Point::Origin,
                    CodecPoint::Specific(s, h) => dugite_network::codec::Point::Specific(*s, *h),
                })
                .collect(),
        ));
        channel
            .send(find_msg)
            .await
            .map_err(|e| anyhow::anyhow!("ChainSync MsgFindIntersect send failed: {e}"))?;

        // After MsgFindIntersect the server is in StIntersect; read the reply,
        // tolerating bounded stale next-phase residue from a reused mux (see
        // `read_intersect_reply` / `classify_intersect_response`).
        //
        // INVARIANT: that tolerance is sound ONLY because we do NOT pipeline any
        // request before this read — do not add a pre-intersection
        // MsgRequestNext without revisiting `read_intersect_reply`.
        //
        // #910: since the demotion path now drains the pipeline to zero and
        // sends `MsgDone` before the mux may be reused — and falls back to a
        // full TCP close when it cannot — a reused mux should carry NO residue
        // at all, matching Haskell (whose typed-protocols codec rejects a
        // next-phase message in `StIntersect` outright). The former bound was
        // `DUGITE_PIPELINE_DEPTH + 16` (316), which was both a divergence and,
        // on its own terms, undersized: at the tip one `MsgRequestNext` can
        // yield TWO messages (`MsgAwaitReply` plus the eventual roll), so the
        // worst-case residue was ~2x depth and the bound was observed to blow
        // (`317 stale next-phase responses ... (bound 316)`, 45x in one 19 h
        // preprod log). The bound is now a small belt-and-braces margin: any
        // residue at all is a bug or a misbehaving peer, and both are better
        // surfaced as a reconnect than absorbed silently.
        const MAX_STALE_INTERSECT_RESIDUE: u32 = 8;
        read_intersect_reply_with_tip(channel, peer_addr, MAX_STALE_INTERSECT_RESIDUE, metrics)
            .await
    }

    // Attempt 1: use the known_points we built above.
    let codec_points: Vec<CodecPoint> = known_points.iter().map(to_codec_point).collect();
    let (mut intersection, mut peer_tip) =
        try_find_intersect(channel, peer_addr, &codec_points, &metrics).await?;

    // Retry with progressively deeper ImmutableDB points if not found.
    if intersection.is_none() {
        let retry_depths: &[usize] = &[16, 64, 256];
        for (attempt, &depth) in retry_depths.iter().enumerate() {
            let db = chain_db.read().await;
            let deep_points: Vec<CodecPoint> = db
                .get_immutable_historical_points(depth)
                .iter()
                .map(|(slot, hash)| CodecPoint::Specific(*slot, hash.0))
                .collect();
            drop(db);

            if deep_points.is_empty() {
                // No deeper points available — fall through to Origin.
                break;
            }

            warn!(
                %peer_addr,
                attempt = attempt + 2,
                depth,
                points = deep_points.len(),
                "ChainSync intersection retry with deeper points",
            );

            // Include Origin as final fallback in the retry set.
            let mut retry_points = deep_points;
            retry_points.push(CodecPoint::Origin);

            let (found, tip) =
                try_find_intersect(channel, peer_addr, &retry_points, &metrics).await?;
            peer_tip = tip;
            if let Some(found) = found {
                intersection = Some(found);
                break;
            }
        }

        if intersection.is_none() {
            info!(
                %peer_addr,
                "ChainSync no intersection after retries — peer shares no history \
                 above genesis with any offered point",
            );
        }
    }

    // Haskell's `ForkTooDeep` (`Client.hs` L1079-1081), in every mode: no
    // intersection in the last k blocks of our chain. See
    // `intersection_too_deep`. The ledger tip counts as in the window: a peer
    // that shares it can be followed from there.
    //
    // #552 kept following such a peer in Praos mode when its tip was on our
    // chain. It gained nothing when the intersection was below our immutable
    // tip: the rollback to it, which opens every session, ended the connection
    // with a failure counted.
    let recovering = chain_diverged || ledger_behind_immutable;
    if let Some(found) = intersection.as_ref().map(from_codec_point) {
        let in_window = intersection_window.contains(&found) || found == ledger_tip;
        if found != Point::Origin
            && intersection_too_deep(&chain_db, in_window, recovering, peer_tip.hash).await
        {
            info!(
                %peer_addr,
                intersection = %found,
                oldest_rollback_point = %intersection_window.last().cloned().unwrap_or(Point::Origin),
                local_tip = %chain_tip,
                peer_tip_slot = peer_tip.slot,
                peer_tip_block_number = peer_tip.block_number,
                security_param,
                recovering,
                "ChainSync: no intersection within k of our tip (ForkTooDeep)"
            );
            return Ok(ChainSyncClientResult::ForkTooDeep.with_outstanding(0, None));
        }
    }

    // Bug A fix (refined 2026-05-16): disconnect when intersection lands at
    // Origin with non-Origin local ledger tip AND the local chain has grown
    // beyond the security window (`k = security_param` blocks). An Origin
    // anchor requires VolatileDB::switch_chain to roll back the entire
    // selected chain back to genesis (or to the immutable anchor). If the
    // local chain is within `k` blocks of genesis, the rollback fits the
    // volatile window — accept Origin and let the RollForward stream feed us
    // the peer's blocks; `process_add_block` (with the Bug B LedgerSeq fix
    // and Bug D Praos tiebreaker) will adopt the peer's chain when it
    // exceeds ours. If the local chain is beyond `k`, rollback exceeds the
    // window and we'd hit `StoreButDontChange` for every peer block — so
    // disconnect per the original Bug A semantics; the peer manager will
    // reconnect after backoff and by then the peer has typically advanced.
    //
    // For the local-devnet startup race (relay accepts inbound from a
    // freshly-started dbp whose tip is still Origin): local chain has at
    // most ~k blocks, gap is small, we accept Origin and dbp's chain
    // diffuses correctly. Pre-refinement, the unconditional disconnect
    // killed the relay→dbp chainsync session at second 1 of every soak,
    // and the peer manager had no path to re-promote (inbound connection
    // already up), causing permanent divergence (Bug E).
    //
    // Issue #552 (2026-05-20): the structural fix is in `build_known_points`,
    // which now unconditionally offers the ImmutableDB tip + deep historical
    // anchors. This block is retained as defense-in-depth — it still fires
    // for genuine fork-divergence cases where the peer's chain has *no*
    // overlap with any of our offered points and our local chain is past k.
    //
    // See: docs/superpowers/specs/2026-05-16-bug-a-stale-intersection-fix.md
    //
    // #908(b): `MsgIntersectNotFound` for every offered point — including the
    // deepest retry set, which ends in `Origin` — is the SAME outcome as an
    // Origin intersection: the peer can only serve us from genesis. Dugite used
    // to log "syncing from Origin" and stream anyway, which wastes a round trip
    // and, worse, only surfaces as this verdict if the peer actually
    // delivers a genesis-region header first. In the observed preprod flap the
    // peer hung up before that, so the ChainSync task died via the bearer
    // instead of the classified path and NO backoff was recorded — the peer was
    // re-promoted 2–6 s later, forever. Haskell classifies
    // intersection-only-at-genesis as `ForkTooDeep` and demotes; so do we,
    // directly from the NotFound outcome.
    if intersection_is_genesis_only(intersection.as_ref()) && ledger_tip != Point::Origin {
        let local_block_no = {
            let db = chain_db.read().await;
            db.get_tip_info().map(|(_, _, bn)| bn.0).unwrap_or(0)
        };
        if local_block_no > security_param {
            // Expected on public networks: the peer shares no history with us
            // above genesis, so it is far behind or on another chain. Chain
            // selection cannot operate across an Origin anchor.
            info!(
                %peer_addr,
                local_ledger_tip = %ledger_tip,
                local_block_no,
                security_param,
                found_intersection = intersection.is_some(),
                "ChainSync: the peer shares no block with us above genesis (ForkTooDeep)"
            );
            return Ok(ChainSyncClientResult::ForkTooDeep.with_outstanding(0, None));
        }
        info!(
            %peer_addr,
            local_ledger_tip = %ledger_tip,
            local_block_no,
            security_param,
            found_intersection = intersection.is_some(),
            "ChainSync intersection at Origin with non-Origin local chain — \
             accepting because local chain is within k blocks of genesis \
             (volatile window can absorb full rollback if peer's chain wins)"
        );
    }

    // Initialize candidate chain state for this peer.
    // (`mut`: a promoted CSJ peer re-intersects at the frontier below and
    // refreshes this for the GSM registration, #735.)
    let mut intersection_slot = intersection
        .as_ref()
        .map(|p| match p {
            CodecPoint::Specific(s, _) => *s,
            CodecPoint::Origin => 0,
        })
        .unwrap_or(0);
    // #927: the exact point the server answered in `MsgIntersectFound`. The
    // server's initial `MsgRollBackward` targets exactly this point; the
    // immutable-tip guard must never treat that mandated rollback as
    // divergence evidence (we offered the point ourselves). Refreshed on CSJ
    // re-intersection below.
    let mut agreed_intersection: Option<(u64, [u8; 32])> =
        intersection.as_ref().and_then(|p| match p {
            CodecPoint::Specific(s, h) => Some((*s, *h)),
            CodecPoint::Origin => None,
        });
    {
        let mut chains = candidate_chains.write().await;
        let Some(entry) = chains.get_mut(&peer_addr) else {
            return Err(anyhow::anyhow!(
                "ChainSync: the connection to {peer_addr} was closed"
            ));
        };
        *entry = CandidateChainState {
            tip_slot: intersection_slot,
            tip_hash: intersection
                .as_ref()
                .map(|p| match p {
                    CodecPoint::Specific(_, h) => *h,
                    CodecPoint::Origin => [0u8; 32],
                })
                .unwrap_or([0u8; 32]),
            tip_block_number: 0,
            pending_headers: Vec::new(),
            ..Default::default()
        };
    }

    // Emit PeerRegistered to the GSM actor after successful intersection.
    // The tip_slot here is 0 (we haven't received any headers yet); the
    // GSM will update it as PeerTipUpdated events arrive.
    // Anchor the Genesis candidate fragment at the negotiated intersection
    // (Haskell: the candidate fragment starts at the intersection point).
    peer_state.set_anchor(match &intersection {
        Some(CodecPoint::Specific(slot, hash)) => {
            crate::genesis_peer_state::FragAnchor::Point(*slot, *hash)
        }
        _ => crate::genesis_peer_state::FragAnchor::Origin,
    });

    // ── ChainSync Jumping: register + run the jumper protocol ───────────────
    //
    // The dynamo and objector fall straight through to the normal pipeline
    // below (their `next_instruction` is RunNormally); a jumper instead runs
    // `MsgFindIntersect`-only jumps here and never streams headers, which is
    // the whole point of CSJ. When CSJ is disabled every peer is RunNormally
    // and this block is a no-op — the praos path is byte-identical.
    if let Some(ref csj) = csj {
        let anchor_slot = match &intersection {
            Some(CodecPoint::Specific(slot, _)) => crate::genesis_peer_state::WithOrigin::At(*slot),
            _ => crate::genesis_peer_state::WithOrigin::Origin,
        };
        let gsm_caught_up =
            gsm_snapshot_rx.borrow().state == crate::gsm::GenesisSyncState::CaughtUp;
        let csj_notify = csj.register(peer_addr, gsm_caught_up, anchor_slot);
        // Arm the unregister guard now that the peer is in the CSJ registry.
        _csj_guard.registered = Some((csj.clone(), csj_notify.clone()));

        // Jumper loop. Returns Stream/StreamReintersect when the peer became
        // a streaming role (dynamo/objector → fall through to the pipeline),
        // Done when it was asked to stop, Err to disconnect.
        let jumper_exit = run_csj_jumper_loop(
            channel,
            peer_addr,
            csj,
            &csj_notify,
            &peer_state,
            byron_epoch_length,
            &cancel,
        )
        .await?;
        match jumper_exit {
            // `_csj_guard` unregisters on this return (→ backfill/re-elect).
            JumperExit::Done => {
                return Ok(ChainSyncClientResult::AskedToTerminate.with_outstanding(0, None));
            }
            JumperExit::StreamReintersect => {
                // Promoted dynamo/objector: re-anchor the session at the
                // frontier so it streams the gap headers itself and
                // BlockFetch only ever sees contiguous ranges (#735).
                let found = reintersect_promoted_peer(
                    channel,
                    peer_addr,
                    &chain_db,
                    &peer_state,
                    security_param,
                    recovering,
                )
                .await?;
                let Some(point) = found else {
                    return Ok(ChainSyncClientResult::NoMoreIntersection.with_outstanding(0, None));
                };
                // Refresh the pre-jump intersection bookkeeping so the GSM
                // registration below and the candidate entry reflect the
                // frontier anchor (peer_state.set_anchor was already
                // updated inside reintersect_promoted_peer).
                intersection_slot = match &point {
                    CodecPoint::Specific(s, _) => *s,
                    CodecPoint::Origin => 0,
                };
                agreed_intersection = match &point {
                    CodecPoint::Specific(s, h) => Some((*s, *h)),
                    CodecPoint::Origin => None,
                };
                let mut chains = candidate_chains.write().await;
                if let Some(state) = chains.get_mut(&peer_addr) {
                    state.tip_slot = intersection_slot;
                    state.tip_hash = match &point {
                        CodecPoint::Specific(_, h) => *h,
                        CodecPoint::Origin => [0u8; 32],
                    };
                }
            }
            JumperExit::Stream => {}
        }
    }

    if let Err(e) = gsm_event_tx.try_send(crate::gsm::GsmEvent::PeerRegistered {
        addr: peer_addr,
        intersection_slot,
        tip_slot: intersection_slot,
    }) {
        debug!(%peer_addr, "GSM PeerRegistered event dropped: {e}");
    }

    // ═══════════════════════════════════════════════════════════════════════
    // Phase 3: Pipeline headers with MsgRequestNext
    // ═══════════════════════════════════════════════════════════════════════
    //
    // Send a burst of MsgRequestNext, then refill when outstanding drops to
    // low_mark. Depth is bounded by BOTH `high_mark` and the currently-known
    // block gap to the peer's tip — see `pipeline_target_depth` (#910): at the
    // tip the depth collapses to 1, exactly as Haskell's
    // `pipelineDecisionLowHighMark` does, which is what makes the
    // drain-before-MsgDone on demotion complete in milliseconds instead of
    // never.

    // Pipeline depth: configurable via DUGITE_PIPELINE_DEPTH env var (default: 300).
    let high_mark: usize = std::env::var("DUGITE_PIPELINE_DEPTH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let low_mark: usize = high_mark * 2 / 3; // refill at ~67%
    let mut outstanding: usize = 0;
    let mut at_tip = false;
    // When the server answered the first outstanding request `MsgAwaitReply`.
    let mut awaiting_since: Option<tokio::time::Instant> = None;
    let mut headers_received: u64 = 0;
    // Recent headers this peer sent, for the block-number continuity check.
    let mut peer_headers = PeerHeaderChain::new();
    if let Some(point) = intersection.as_ref() {
        seed_peer_headers(&mut peer_headers, &chain_db, point, byron_epoch_length).await;
    }
    let mut shadow =
        super::header_shadow::PeerShadow::new(header_shadow, &consensus_seed, peer_addr);
    shadow.anchor(
        &intersection
            .as_ref()
            .map_or(Point::Origin, from_codec_point),
    );
    // The first MsgRollBackward after intersection is expected protocol
    // behavior — the server rolls the client back to the agreed intersection
    // point before sending new headers. Skip the depth check for it.
    let mut initial_rollback = true;
    // Hysteresis flag for `should_refill_pipeline`.  Set to true when
    // `pending_headers` reaches `PENDING_HEADERS_PAUSE`, cleared when it
    // drops below `PENDING_HEADERS_RESUME`.  Provides wire-level backpressure
    // so the candidate fragment cannot grow without bound when BlockFetch
    // is slower than ChainSync.
    let mut throttled = false;
    // Wake up periodically to re-prune the candidate fragment (BlockFetch
    // may have stored blocks while no MsgRollForward arrived) and to refill
    // the pipeline if the throttle has cleared.  Without this ticker, an
    // `outstanding == 0` state combined with `throttled == true` would
    // deadlock — no responses arrive to drive the message-based refill, and
    // pending_headers would never shrink below RESUME from this task's
    // perspective.
    let mut refill_ticker = tokio::time::interval(std::time::Duration::from_millis(100));
    refill_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // #910 gap tracking for `pipeline_target_depth`.
    //
    // `client_block_no` seeds from our own chain tip: the negotiated
    // intersection is at or below it, so this can only UNDER-estimate the gap
    // (a smaller pipeline, never a stalled one — the depth floor is 1), and it
    // is corrected exactly by the first `MsgRollForward`, whose header carries
    // the authoritative block number. `peer_tip_block_no` starts at 0 and is
    // refreshed from the `tip_block_number` field every server message carries.
    let mut client_block_no: u64 = {
        let db = chain_db.read().await;
        db.get_tip_info().map(|(_, _, bn)| bn.0).unwrap_or(0)
    };
    let mut peer_tip_block_no: u64 = 0;
    let known_gap = |client: u64, peer_tip: u64| peer_tip.saturating_sub(client);

    // Send the initial pipeline burst. We do not know the peer's tip block
    // number until its first reply (the intersection reply carries a tip, but
    // the server always follows intersection with `MsgRollBackward`, which
    // carries it too), so open with a single request and let the first response
    // size the pipeline. One extra round trip at session start is immaterial
    // next to a full sync, and it is what stops a re-promoted at-tip peer from
    // being handed 300 requests it can only answer over the following ~100
    // minutes of block production.
    const INITIAL_PIPELINE_DEPTH: usize = 1;
    for _ in 0..INITIAL_PIPELINE_DEPTH {
        let req = cs_encode(&ChainSyncMessage::MsgRequestNext);
        channel
            .send(req)
            .await
            .map_err(|e| anyhow::anyhow!("ChainSync initial pipeline send failed: {e}"))?;
        outstanding += 1;
    }

    debug!(
        %peer_addr,
        high_mark,
        low_mark,
        initial_depth = INITIAL_PIPELINE_DEPTH,
        client_block_no,
        "ChainSync pipeline started",
    );

    // Limit on Patience bucket (Haskell lopBucketConfig): active only while
    // the GSM is Syncing; PreSyncing / CaughtUp / praos run the dummy.
    let mut lop_bucket = crate::leaky_bucket::LopBucket::dummy(std::time::Instant::now());
    let mut lop_was_active = false;

    // Historicity check (Haskell HistoricityCheck.judgeMessageHistoricity):
    // reject MsgRollBackward / MsgAwaitReply about headers older than the
    // cutoff while PreSyncing/Syncing (CaughtUp and praos: noCheck).
    // The slot→wallclock translation is the Shelley-anchored linear map;
    // pre-Shelley slots saturate to the Shelley start, which still vastly
    // exceeds the cutoff — exactly the verdict such ancient points deserve.
    let judge_historicity =
        |judged_slot: u64, view: &super::ledger_view::LedgerView, what: &str| -> Result<()> {
            let Some(cutoff) = historicity_cutoff_secs else {
                return Ok(());
            };
            let sc = &view.slot_config;
            let slot_ms = sc
                .zero_time
                .saturating_add(judged_slot.saturating_sub(sc.zero_slot) * sc.slot_length as u64);
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let age_secs = now_ms.saturating_sub(slot_ms) / 1000;
            if age_secs > cutoff {
                return Err(anyhow::anyhow!(
                    "ChainSync: {peer_addr} sent historical {what} \
                 (judged slot {judged_slot}, age {age_secs}s > cutoff {cutoff}s) \
                 — HistoricityError, disconnecting"
                ));
            }
            Ok(())
        };

    // Main loop: receive responses and update candidate_chains.
    loop {
        // LoP reconfiguration on GSM state change (cschOnGsmStateChanged →
        // updateLopBucketConfig — refills to capacity).
        if let Some((capacity, rate)) = lop_params {
            let syncing = gsm_snapshot_rx.borrow().state == crate::gsm::GenesisSyncState::Syncing;
            if syncing != lop_was_active {
                lop_was_active = syncing;
                lop_bucket.reconfigure(std::time::Instant::now(), syncing, capacity, rate);
                debug!(%peer_addr, active = syncing, "LoP bucket reconfigured");
            }
        }
        // Haskell parity (Client.hs `pauseBucket` around `checkTime`,
        // lines 1880-1889): the bucket must not leak while WE are the
        // bottleneck — "we should not leak tokens as our peer is not
        // responsible for this waiting time". dugite's wire-level
        // backpressure (`throttled`, see `should_refill_pipeline`) is
        // exactly that state: we stopped sending MsgRequestNext, so the
        // peer owes us nothing and must not be charged patience. Without
        // this, every hot peer dies of EmptyBucket ~200 s into any bulk
        // sync where BlockFetch (not the peer) is the rate limiter (#740:
        // 237 LoP kills / 34 min → BLP churn → HAA flap → GSM flap).
        // The at-tip pause/resume pair is managed by the MsgAwaitReply /
        // MsgRollForward / MsgRollBackward handlers (Haskell sites
        // onMsgAwaitReply / handleNext).
        lop_bucket.reconcile_backpressure(std::time::Instant::now(), throttled, at_tip);
        // Empty deadline for the silent-peer case (Haskell's leak thread
        // fires exactly when the bucket empties even if no message arrives).
        let lop_deadline = lop_bucket.empty_deadline(std::time::Instant::now());

        // Check for cancellation before each recv.
        tokio::select! {
            biased;

            _ = cancel.cancelled() => {
                return Ok(ChainSyncClientResult::AskedToTerminate.with_outstanding(outstanding, awaiting_since));
            }

            // ── Limit on Patience exhausted ─────────────────────────────
            _ = tokio::time::sleep_until(
                tokio::time::Instant::from_std(
                    lop_deadline.unwrap_or_else(|| std::time::Instant::now()
                        + std::time::Duration::from_secs(3600)),
                )
            ), if lop_deadline.is_some() => {
                return Err(anyhow::anyhow!(
                    "ChainSync: {peer_addr} exhausted the Limit on Patience \
                     (EmptyBucket) — disconnecting"
                ));
            }

            // Periodic wakeup ONLY exists to break the deadlock when
            // `throttled=true` paused the pipeline, `outstanding` drained to
            // 0, and BlockFetch has been making progress (storing blocks)
            // while no MsgRollForward arrived to drive prune/refill from the
            // message path.  In all other cases — boot, normal sync, at-tip,
            // pre-throttle — the message-driven refill arms handle pipeline
            // maintenance.  Gating the arm with `if throttled` (vs. an
            // inside-body `continue`) means tokio doesn't poll the timer
            // future at all while throttled is false, so a 50-hot-peer node
            // at-tip saves 500 wakeups/sec.
            _ = refill_ticker.tick(), if throttled => {
                // #767 (residual): prune OFF the candidate_chains write lock — same
                // convoy fix as the MsgRollForward path.  The previous code held
                // `candidate_chains.write()` across `chain_db.read()` (via the prune),
                // and this arm fires exactly when throttled (pending near the pause
                // mark) i.e. under the storm.  Snapshot the hashes under a read lock,
                // compute the already-stored set under `chain_db.read()` alone, then
                // `retain` under a brief write lock.  The two locks are never held
                // simultaneously (no convoy, no lock-order cycle); retain-by-hash is
                // race-safe vs concurrent pushes.
                let hashes: Vec<[u8; 32]> = {
                    let chains = candidate_chains.read().await;
                    match chains.get(&peer_addr) {
                        Some(entry) => entry.pending_headers.iter().map(|h| h.hash).collect(),
                        None => continue,
                    }
                };
                let known: std::collections::HashSet<[u8; 32]> = {
                    let cdb = chain_db.read().await;
                    hashes
                        .into_iter()
                        .filter(|h| {
                            cdb.has_block(&dugite_primitives::hash::Hash32::from_bytes(*h))
                        })
                        .collect()
                };
                let pending_count = {
                    let mut chains = candidate_chains.write().await;
                    match chains.get_mut(&peer_addr) {
                        Some(entry) => {
                            if !known.is_empty() {
                                entry.pending_headers.retain(|h| !known.contains(&h.hash));
                            }
                            entry.pending_headers.len()
                        }
                        None => continue,
                    }
                };

                if should_refill_pipeline(
                    at_tip,
                    outstanding,
                    low_mark,
                    pending_count,
                    &mut throttled,
                ) {
                    let to_send = pipeline_target_depth(
                        known_gap(client_block_no, peer_tip_block_no),
                        high_mark,
                    )
                    .saturating_sub(outstanding);
                    debug!(
                        %peer_addr,
                        outstanding,
                        pending_count,
                        to_send,
                        "ChainSync ticker refill",
                    );
                    for _ in 0..to_send {
                        let req = cs_encode(&ChainSyncMessage::MsgRequestNext);
                        channel.send(req).await.map_err(|e| {
                            anyhow::anyhow!(
                                "ChainSync ticker pipeline refill failed: {e}"
                            )
                        })?;
                        outstanding += 1;
                    }
                }
            }

            result = channel.recv() => {
                let data = result.map_err(|e| {
                    anyhow::anyhow!("ChainSync recv failed: {e}")
                })?;

                let msg = cs_decode(&data).map_err(|e| {
                    anyhow::anyhow!("ChainSync decode failed: {e}")
                })?;

                match msg {
                    ChainSyncMessage::MsgRollForward {
                        header,
                        tip_slot,
                        tip_hash,
                        tip_block_number,
                    } => {
                        outstanding = outstanding.saturating_sub(1);
                        awaiting_since = None;
                        if at_tip {
                            at_tip = false;
                        }
                        headers_received += 1;
                        // #910: refresh the peer's tip for `pipeline_target_depth`.
                        // (`client_block_no` is refreshed below, once the header's
                        // own block number has been safely extracted.)
                        peer_tip_block_no = tip_block_number;

                        // B12: Reject oversized headers before any parsing.
                        // Haskell's multiplexer enforces a maximum frame size of
                        // 65,535 bytes, and `blockHeaderMaxSize` is ~4 KB for Conway.
                        // We allow 8 KB (2× safety margin) to tolerate future eras.
                        // At PENDING_HEADERS_PAUSE=10,000 × 8 KB = 80 MB maximum
                        // pending_headers memory, vs the current uncapped
                        // 10,000 × 65 KB ≈ 650 MB worst case.
                        if header.len() > MAX_HEADER_CBOR_BYTES {
                            return Err(anyhow::anyhow!(
                                "ChainSync: {peer_addr} sent oversized header \
                                 ({} bytes, limit {}); disconnecting",
                                header.len(),
                                MAX_HEADER_CBOR_BYTES
                            ));
                        }

                        // Extract slot and hash from the header CBOR.
                        // The hash is blake2b_256 of the raw header bytes.
                        let hash = extract_hash_from_header(&header);
                        // B13: Never fall back to the peer-supplied `tip_slot` when
                        // the header's slot cannot be extracted.  `tip_slot` is fully
                        // controlled by the peer and substituting it would allow the
                        // peer to inject an arbitrary slot value into pipeline
                        // scheduling and epoch-boundary logic.  An undecodable header
                        // is a protocol violation → disconnect.
                        let (slot, header_block_no) =
                            match extract_slot_block_no_from_wrapped_header(
                                &header,
                                byron_epoch_length,
                            ) {
                            Some(sb) => sb,
                            None => {
                                return Err(anyhow::anyhow!(
                                    "ChainSync: {peer_addr} sent MsgRollForward with \
                                     undecodable header slot (header len={}){}; \
                                     disconnecting to prevent slot-injection",
                                    header.len(),
                                    if is_old_byron_form(&header) {
                                        ": a Byron header without the kind and size of its \
                                         block, as dugite up to 2.8.0 serves it. Sync this \
                                         part of the chain from another node"
                                    } else {
                                        ""
                                    }
                                ));
                            }
                        };
                        // #910: the header's own block number is the authoritative
                        // client-side term of the gap. It corrects the conservative
                        // local-tip seed on the very first header of the session.
                        client_block_no = header_block_no;

                        // Header-level envelope check, against the peer's OWN
                        // previous header (Haskell: the ChainSync client's
                        // `validateHeader`, `UnexpectedBlockNo`): a header that
                        // inflates or repeats its block number is a protocol
                        // violation, and is refused before it can be fetched,
                        // stored or counted by chain selection.
                        let facts = header_facts(&header, hash, header_block_no);
                        if let Some(facts) = &facts {
                            if let Err(e) = peer_headers.roll_forward(facts) {
                                return Err(anyhow::anyhow!(
                                    "ChainSync: {peer_addr} sent a header with the wrong block \
                                     number at slot {slot}: {e}; disconnecting"
                                ));
                            }
                        }

                        // Checkpoints, right after the block-number check as in
                        // Haskell's `validateEnvelope`, for every era: the eager
                        // validation below covers neither Byron nor the eras
                        // before Conway. A mismatch ends the session as Haskell's
                        // `HeaderError` does (`Client.hs` `checkValid`, `disconnect`).
                        if let Err(e) = consensus_seed.validate_if_checkpoint(
                            header_block_no,
                            &dugite_primitives::hash::Hash32::from_bytes(hash),
                        ) {
                            return Err(anyhow::anyhow!(
                                "ChainSync: {peer_addr} sent a header that contradicts a \
                                 checkpoint at slot {slot}: {e}; disconnecting"
                            ));
                        }

                        // Issue #654 — eager forecast-horizon check (Phase 1 of #652).
                        // If the header's slot lies beyond the ledger's current
                        // forecast window (`tip + 1 + stability_window`), park on
                        // the tip-advance watch channel and retry. Mirrors the
                        // wake-on-tip-advance design in #652 C4.
                        //
                        // Defense in depth: this is purely additive; body apply
                        // continues to re-validate every header against the live
                        // ledger state. The eager check just gives us earlier
                        // detection of an adversarial peer sending headers from
                        // far enough in the future that we couldn't possibly
                        // validate them, without burning CPU on each one.
                        //
                        // Byron headers are gated too, at Byron's own horizon of 2k
                        // slots past the tip (Haskell's Byron `ledgerViewForecastAt`,
                        // `Byron/Ledger/Ledger.hs:320-323`). They used to skip the
                        // gate, so Byron intake was unbounded by the ledger.
                        {
                            // Haskell parity (Client.hs `pauseBucket`, Site D):
                            // pause the LoP bucket for the entire forecast-
                            // horizon wait — the peer is not responsible for
                            // our ledger lagging behind its header. The
                            // loop-top reconcile re-pauses afterwards if the
                            // wire-level throttle is engaged.
                            lop_bucket.pause(std::time::Instant::now());
                            let park_result = forecast_park_with_window(
                                &peer_addr,
                                slot,
                                &ledger_view,
                                &mut ledger_tip_rx,
                                &cancel,
                                Some(&gsm_snapshot_rx),
                                // #767/#sync-eval: highest peer-reported tip →
                                // detect Praos bulk sync (behind the network) and
                                // use the patient timeout, so a transient apply
                                // stall does not churn the whole peer set.
                                metrics.max_advertised_peer_tip_untrusted(),
                                // Byron headers are bounded by 2k slots (Haskell's Byron
                                // forecast); every other era by 3k/f.
                                is_byron_wrapped_header(&header).then_some(security_param),
                            )
                            .await;
                            lop_bucket.resume(std::time::Instant::now());
                            park_result?;
                            // The park also ends when we are asked to stop. The
                            // header may then still be out of range.
                            if cancel.is_cancelled() {
                                return Ok(ChainSyncClientResult::AskedToTerminate
                                    .with_outstanding(outstanding, awaiting_since));
                            }
                        }

                        // Issue #654 P1.b — eager per-peer header
                        // validation (everything but the VRF, opcert and
                        // KES proofs, see `eager_validate_header`). Defense in depth: this is purely
                        // additive; body apply continues to re-validate.
                        // Phase 1 scope: only Conway+ (era_tag >= 7).
                        // Early eras + Byron are skipped silently.
                        if !is_byron_wrapped_header(&header) {
                            let view_arc = ledger_view.load();
                            // We need access to the per-peer counter
                            // map, which lives inside CandidateChainState.
                            // Take the chains write lock briefly to run
                            // the eager call. (The window here is short:
                            // bounded by Praos crypto, ~ms.)
                            let mut chains = candidate_chains.write().await;
                            let Some(entry) = chains.get_mut(&peer_addr) else {
                                return Err(anyhow::anyhow!(
                                    "ChainSync: the connection to {peer_addr} was closed"
                                ));
                            };
                            match eager_validate_header(
                                &peer_addr,
                                &header,
                                slot,
                                &consensus_seed,
                                &view_arc,
                                &mut entry.eager_opcert_counters,
                            ) {
                                // Judged, or skipped on purpose (Byron, a
                                // pre-Conway era): body apply judges it in full.
                                Ok(_) => {}
                                Err(e) => {
                                    return Err(anyhow::anyhow!(
                                        "ChainSync: {peer_addr} eager header validation failed at slot {slot}: {e}"
                                    ));
                                }
                            }
                            drop(chains);
                        }

                        shadow.roll_forward(&super::header_shadow::WireHeader {
                            tip: dugite_ledger::state::header_state::HeaderTip {
                                slot: dugite_primitives::time::SlotNo(slot),
                                hash: dugite_primitives::hash::Hash32::from_bytes(hash),
                                block_no: dugite_primitives::time::BlockNo(header_block_no),
                            },
                            prev_hash: facts
                                .map(|f| dugite_primitives::hash::Hash32::from_bytes(f.prev_hash)),
                            wrapped: &header,
                        });

                        // Update candidate chain state.
                        //
                        // The captured `pending_count` (post-prune) feeds
                        // `should_refill_pipeline` below — we MUST NOT silently
                        // drop unfetched headers here.  See `PENDING_HEADERS_PAUSE`.
                        // #767 (residual): do the chain_db read(s) WITHOUT holding
                        // `candidate_chains.write()`.  The previous code nested
                        // `chain_db.read()` INSIDE the `candidate_chains.write()`
                        // critical section, so during a rollback storm (many peers
                        // re-sending headers) the continuous write contention starved
                        // the BlockFetch decision task's `candidate_chains.read()`
                        // (connection_lifecycle.rs ~2444) — no fetch ranges were built,
                        // the fetched-blocks channel drained, and the apply task
                        // stalled on an empty channel (a self-sustaining stall).
                        // `chain_db.read()` and `candidate_chains.write()` are now
                        // NEVER held simultaneously, so (a) there is no convoy and
                        // (b) this path cannot participate in any lock-order cycle
                        // (it never holds one lock while awaiting another) — unlike a
                        // naive reorder, which would invert the order vs the blockfetch
                        // decision task (candidate_chains.read → chain_db.read).
                        //
                        // Hash-based filter (unchanged semantics): a header whose hash
                        // is already in the ChainDB is skipped.  Slot-based filtering
                        // is unsound after a peer rolls back below our applied tip and
                        // switches to a competing fork (regression observed 2026-04-26)
                        // — `theirFrag` retains every candidate-fragment header and
                        // BlockFetch fetches everything not in `curChain`.
                        let already_have = {
                            let cdb = chain_db.read().await;
                            cdb.has_block(&dugite_primitives::hash::Hash32::from_bytes(hash))
                        };
                        let new_pending = if !already_have {
                            // Header-declared body size (exact range byte-accounting)
                            // + prev_hash (chain-adjacency run splitting), one decode.
                            // Byron has no size, an undecodable header neither.
                            let (body_size, prev_hash) = extract_header_fetch_info(&header);
                            Some(PendingHeader {
                                slot,
                                hash,
                                header_cbor: header,
                                body_size,
                                prev_hash,
                            })
                        } else {
                            None
                        };

                        // Short write-lock: tip update + push + prune-due check.  O(1)
                        // plus (only every PENDING_PRUNE_INTERVAL headers) a cheap clone
                        // of the pending hashes for an OFF-LOCK prune.  No chain_db
                        // access while the write lock is held.
                        let (mut pending_count, prune_hashes) = {
                            let mut chains = candidate_chains.write().await;
                            let Some(entry) = chains.get_mut(&peer_addr) else {
                                return Err(anyhow::anyhow!(
                                    "ChainSync: the connection to {peer_addr} was closed"
                                ));
                            };
                            entry.tip_slot = tip_slot;
                            entry.tip_hash = tip_hash;
                            entry.tip_block_number = tip_block_number;
                            metrics.record_advertised_peer_tip(tip_slot);
                            if let Some(ph) = new_pending {
                                entry.pending_headers.push(ph);
                            }
                            entry.headers_since_prune = entry.headers_since_prune.saturating_add(1);
                            let prune = if entry.headers_since_prune >= PENDING_PRUNE_INTERVAL {
                                entry.headers_since_prune = 0;
                                Some(
                                    entry
                                        .pending_headers
                                        .iter()
                                        .map(|h| h.hash)
                                        .collect::<Vec<[u8; 32]>>(),
                                )
                            } else {
                                None
                            };
                            (entry.pending_headers.len(), prune)
                        };

                        // Periodic prune OFF the candidate_chains lock: compute the
                        // already-stored hashes under `chain_db.read()` alone, then
                        // `retain` under a brief write lock.  retain-by-hash is
                        // race-safe vs concurrent pushes — only hashes from the
                        // snapshot are removed; any header pushed during the window is
                        // simply kept (and re-evaluated on the next prune).
                        if let Some(hashes) = prune_hashes {
                            let known: std::collections::HashSet<[u8; 32]> = {
                                let cdb = chain_db.read().await;
                                hashes
                                    .into_iter()
                                    .filter(|h| {
                                        cdb.has_block(&dugite_primitives::hash::Hash32::from_bytes(
                                            *h,
                                        ))
                                    })
                                    .collect()
                            };
                            if !known.is_empty() {
                                let mut chains = candidate_chains.write().await;
                                if let Some(entry) = chains.get_mut(&peer_addr) {
                                    entry.pending_headers.retain(|h| !known.contains(&h.hash));
                                    pending_count = entry.pending_headers.len();
                                }
                            }
                        }

                        // Genesis candidate fragment: lossless synchronous write
                        // (csLatestSlot first, idling cleared, header appended) —
                        // the GSM events below are wakeup HINTS only.
                        peer_state.on_roll_forward(crate::genesis_peer_state::FragEntry {
                            slot,
                            hash,
                            block_no: header_block_no,
                        });

                        // CSJ (dynamo): keep this peer's jump-info snapshot
                        // current, then drive jumps when the cadence boundary
                        // is crossed (Haskell updateJumpInfo + onRollForward,
                        // BEFORE validation). No-op for non-dynamo roles and
                        // when CSJ is disabled.
                        if let Some(ref csj) = csj {
                            csj.update_jump_info(&peer_addr, peer_state.fragment_snapshot());
                            csj.on_roll_forward(&peer_addr, (slot, hash));
                        }

                        // LoP: any message resumes the leak; a header that
                        // STRICTLY advances kBestBlockNo earns one token
                        // (Haskell recvMsgRollForward: idlingStop >> lbResume,
                        // then checkLoP).
                        {
                            let now = std::time::Instant::now();
                            lop_bucket.resume(now);
                            lop_bucket.on_header(now, header_block_no);
                            if lop_bucket.is_empty(now) {
                                return Err(anyhow::anyhow!(
                                    "ChainSync: {peer_addr} exhausted the Limit on \
                                     Patience (EmptyBucket) — disconnecting"
                                ));
                            }
                        }

                        // Emit GSM events: BlockReceived, PeerTipUpdated, PeerActive.
                        // All use try_send — if the channel is full, the event is
                        // dropped silently (the periodic SyncStatus ensures convergence).
                        if let Err(e) = gsm_event_tx.try_send(crate::gsm::GsmEvent::BlockReceived {
                            addr: peer_addr,
                            slot,
                        }) {
                            debug!(%peer_addr, "GSM BlockReceived event dropped: {e}");
                        }
                        if let Err(e) = gsm_event_tx.try_send(crate::gsm::GsmEvent::PeerTipUpdated {
                            addr: peer_addr,
                            tip_slot,
                        }) {
                            debug!(%peer_addr, "GSM PeerTipUpdated event dropped: {e}");
                        }
                        if let Err(e) = gsm_event_tx.try_send(crate::gsm::GsmEvent::PeerActive {
                            addr: peer_addr,
                        }) {
                            debug!(%peer_addr, "GSM PeerActive event dropped: {e}");
                        }

                        // Log progress periodically.
                        if headers_received.is_multiple_of(10_000) {
                            debug!(
                                %peer_addr,
                                headers_received,
                                slot,
                                tip_slot,
                                tip_block_number,
                                outstanding,
                                "ChainSync header progress",
                            );
                        }

                        // Refill pipeline when outstanding drops below low_mark
                        // AND the candidate fragment has room (gates wire-level
                        // backpressure to prevent unbounded `pending_headers`
                        // growth during bulk sync — see `should_refill_pipeline`).
                        if should_refill_pipeline(
                            at_tip,
                            outstanding,
                            low_mark,
                            pending_count,
                            &mut throttled,
                        ) {
                            let to_send = pipeline_target_depth(
                                known_gap(client_block_no, peer_tip_block_no),
                                high_mark,
                            )
                            .saturating_sub(outstanding);
                            for _ in 0..to_send {
                                let req = cs_encode(&ChainSyncMessage::MsgRequestNext);
                                channel.send(req).await.map_err(|e| {
                                    anyhow::anyhow!("ChainSync pipeline refill failed: {e}")
                                })?;
                                outstanding += 1;
                            }
                        }
                    }

                    ChainSyncMessage::MsgRollBackward {
                        point,
                        tip_slot,
                        tip_hash,
                        tip_block_number,
                    } => {
                        outstanding = outstanding.saturating_sub(1);
                        awaiting_since = None;
                        // #910: refresh the peer's tip for `pipeline_target_depth`.
                        // The rollback point's block number is not on the wire, so
                        // `client_block_no` keeps its previous value — an
                        // over-estimate of our position, hence an UNDER-estimate of
                        // the gap, which is the safe direction (smaller pipeline).
                        // The next MsgRollForward supplies the exact value.
                        peer_tip_block_no = tip_block_number;

                        // A rollback means we are no longer at the chain tip —
                        // the peer has new blocks to deliver on the fork branch.
                        // Reset at_tip so the pipeline refill below is not
                        // suppressed.  Without this reset, if outstanding == 0
                        // when the rollback arrives (all pipelined requests were
                        // consumed before MsgAwaitReply), the refill condition
                        // `!at_tip && outstanding <= low_mark` evaluates false and
                        // no MsgRequestNext is ever sent again — the peer has
                        // nothing to respond to and the connection stalls forever.
                        at_tip = false;

                        // Anchor the peer's chain at the rollback point (the first
                        // one is the intersection itself): the next header is
                        // judged against OUR block there, not left unjudged.
                        seed_peer_headers(&mut peer_headers, &chain_db, &point, byron_epoch_length)
                            .await;
                        shadow.anchor(&from_codec_point(&point));

                        let rollback_slot = match &point {
                            CodecPoint::Origin => 0,
                            CodecPoint::Specific(s, _) => *s,
                        };

                        // LoP: rollbacks also resume the leak (Haskell
                        // recvMsgRollBackward: idlingStop >> lbResume).
                        lop_bucket.resume(std::time::Instant::now());

                        // CSJ (dynamo/objector): rollback guards (Haskell
                        // onRollBackward — disengage a dynamo that rewinds
                        // behind its last jump, or an objector behind its
                        // bad point).
                        if let Some(ref csj) = csj {
                            let rb = if matches!(point, CodecPoint::Origin) {
                                crate::genesis_peer_state::WithOrigin::Origin
                            } else {
                                crate::genesis_peer_state::WithOrigin::At(rollback_slot)
                            };
                            csj.on_roll_backward(&peer_addr, rb);
                        }

                        // Historicity: judge the OLDEST header this rollback
                        // rewinds (depth-0 rollbacks are never historical —
                        // Haskell judges the HeaderStateWithTime of the
                        // oldest rewound header). Applies while
                        // PreSyncing/Syncing only.
                        if historicity_cutoff_secs.is_some()
                            && gsm_snapshot_rx.borrow().state
                                != crate::gsm::GenesisSyncState::CaughtUp
                        {
                            let frag = peer_state.fragment_snapshot();
                            let oldest_rewound = frag
                                .entries
                                .iter()
                                .find(|e| e.slot > rollback_slot)
                                .map(|e| e.slot);
                            if let Some(judged) = oldest_rewound {
                                let view = ledger_view.load();
                                judge_historicity(judged, &view, "MsgRollBackward")?;
                            }
                        }

                        // Genesis candidate fragment: truncate to the rollback
                        // point and clear idling (Haskell runs `idlingStop` in
                        // the rollback arm too — finding lop-historicity-03).
                        // A rollback target absent from our fragment (e.g. the
                        // initial post-intersection rollback after the fragment
                        // was re-anchored, or a rollback below a re-anchored
                        // prefix) conservatively RESETS the fragment to that
                        // anchor: the peer's candidate beyond it is unknown,
                        // which under-credits density (safe direction). The
                        // hard protocol guards (below-immutable, k-limit)
                        // remain the disconnect authority below.
                        {
                            let (rb_slot, rb_hash) = match &point {
                                CodecPoint::Origin => (0u64, [0u8; 32]),
                                CodecPoint::Specific(s, h) => (*s, *h),
                            };
                            if !peer_state.on_roll_backward(rb_slot, &rb_hash) {
                                peer_state.set_anchor(match &point {
                                    CodecPoint::Origin => {
                                        crate::genesis_peer_state::FragAnchor::Origin
                                    }
                                    CodecPoint::Specific(s, h) => {
                                        crate::genesis_peer_state::FragAnchor::Point(*s, *h)
                                    }
                                });
                            }
                        }
                        let prim_point = from_codec_point(&point);

                        // ── k-block rollback limit (Haskell: terminateAfterDrain) ──
                        //
                        // The first MsgRollBackward after intersection is expected
                        // protocol behavior — the server rolls the client back to
                        // the agreed intersection point. Skip the depth check for it.
                        //
                        // For subsequent rollbacks, compute depth from the ChainDB
                        // tip (NOT the ledger tip, which can diverge after Mithril
                        // import or snapshot restore). The threshold accounts for
                        // active_slots_coeff: with coeff=0.05, ~20 slots per block
                        // on average, so k blocks ≈ k*20 slots. We use 2x that as
                        // a safety margin.
                        //
                        // Haskell's `attemptRollback` returns `Nothing` when the
                        // rollback point is before the anchored fragment's anchor
                        // (deeper than k blocks), causing `ChainSyncClient` to call
                        // `terminateAfterDrain RolledBackPastIntersection`.
                        let is_initial = initial_rollback;
                        {
                            // Immutable-tip guard — applies to BOTH initial and
                            // subsequent rollbacks.  A rollback to a slot older
                            // than our ImmutableDB tip is protocol-impossible on
                            // the canonical chain (Ouroboros k-block finality):
                            // we have already committed those blocks to disk.
                            // Such an offer means the peer is on a divergent
                            // chain (or we are — see the divergence-witness
                            // tracker in `NodePeerManager`).
                            //
                            // Issue #699 — previously the initial-rollback path
                            // was exempted from this check, so a peer offering
                            // a rollback to an ancestor far behind our
                            // immutable tip was silently accepted as the
                            // post-intersection rollback.  BlockFetch then
                            // tried to fetch the peer's chain, chain-selection
                            // refused to roll back (correct), and the node
                            // stalled with no Chain extended log lines.
                            let immutable_slot = chain_db
                                .read()
                                .await
                                .get_immutable_tip_point()
                                .and_then(|p| p.slot().map(|s| s.0))
                                .unwrap_or(0);

                            // #927: the initial rollback to the EXACT agreed
                            // intersection point is protocol-mandated — the
                            // server rolls the client back to the negotiated
                            // point before streaming.  Haskell never routes
                            // this through the rollback-validity check at all:
                            // `intersectFound` re-anchors the candidate
                            // fragment at the intersection directly, and only
                            // wire rollbacks inside StNext reach the k-bound
                            // check.  Disconnecting for it is self-inflicted
                            // (we offered the point), and with a persistent
                            // ledger<immutable state (#926 index hole, replay
                            // apply-failure) it wedged the node in an all-peer
                            // flap loop with HAA permanently lost.
                            //
                            // Scope: exempt ONLY when the rollback equals the
                            // agreed intersection AND sits at-or-above our
                            // applied ledger tip — streaming forward from
                            // there is pure progress (the gap-bridge replays
                            // the ChainDB suffix).  An initial rollback BELOW
                            // the ledger tip keeps the #699 disconnect: that
                            // is the divergent-peer stall shape the guard
                            // exists for, and in the healthy ledger>=immutable
                            // state this exemption can never fire (the guard
                            // itself requires rollback < immutable <= ledger).
                            let rollback_hash = match &point {
                                CodecPoint::Specific(_, h) => Some(*h),
                                CodecPoint::Origin => None,
                            };
                            let exempt_agreed_initial = is_exempt_initial_agreed_rollback(
                                is_initial,
                                rollback_slot,
                                rollback_hash,
                                agreed_intersection,
                                ledger_view.load().tip_slot(),
                            );

                            if immutable_slot > 0
                                && rollback_slot < immutable_slot
                                && exempt_agreed_initial
                            {
                                warn!(
                                    %peer_addr,
                                    rollback_slot,
                                    immutable_slot,
                                    ledger_slot = ledger_view.load().tip_slot(),
                                    "Initial MsgRollBackward to the agreed \
                                     intersection below our immutable tip — \
                                     accepting (#927: ledger behind immutable; \
                                     streaming from the negotiated point \
                                     advances the ledger)"
                                );
                            } else if immutable_slot > 0 && rollback_slot < immutable_slot {
                                // A rollback below our immutable tip is only a
                                // genuine divergence witness when it is BOTH a
                                // mid-stream rollback (not the initial
                                // post-intersection one) AND from a peer whose own
                                // tip is at or beyond our immutable tip.  Two
                                // benign cases must NOT be counted (they would
                                // otherwise trip the multi-peer #699 shutdown):
                                //
                                //  1. peer_behind — the peer is still catching up
                                //     (its tip is below our immutable tip); it
                                //     simply cannot serve blocks we have finalised.
                                //
                                //  2. stale-initial — the peer's INITIAL
                                //     intersection picked a point that was our tip
                                //     when it connected, but the background
                                //     copy-to-immutable maintenance advanced our
                                //     immutable tip past that point before we
                                //     processed the reply.  The peer is on the
                                //     canonical chain (its tip is the network tip);
                                //     it just needs to re-intersect, which it does
                                //     on the next connection cycle against our
                                //     current (advanced) known-points.
                                //
                                // Before catch-up advanced the immutable tip, the
                                // tip stayed at genesis during sync so neither case
                                // arose; counting them caused spurious #699
                                // shutdowns on from-genesis sync.  See the "stale
                                // chainsync intersection when peer behind" note.
                                let peer_behind = tip_slot < immutable_slot;
                                let genuine_divergence = !is_initial && !peer_behind;
                                warn!(
                                    %peer_addr,
                                    rollback_slot,
                                    immutable_slot,
                                    peer_tip_slot = tip_slot,
                                    is_initial,
                                    peer_behind,
                                    genuine_divergence,
                                    "MsgRollBackward to point older than our \
                                     ImmutableDB tip — ending ChainSync. \
                                     Counted as a divergence witness only for a \
                                     mid-stream rollback from an up-to-date peer \
                                     (#699)."
                                );
                                // Record divergence-witness in the peer manager
                                // so the run-loop can detect a multi-peer
                                // divergence consensus and surface a clear
                                // operator error — but ONLY for genuine
                                // divergences, so behind peers and stale initial
                                // intersections cannot trigger a false shutdown.
                                if genuine_divergence {
                                    let mut pm = peer_manager.write().await;
                                    pm.record_rollback_below_immutable(
                                        peer_addr,
                                        rollback_slot,
                                        immutable_slot,
                                    );
                                }
                                // The rollback to the agreed intersection, which
                                // our immutable tip has passed: Haskell's client
                                // looks for a new intersection
                                // (`NoLongerIntersects`); dugite does when the
                                // peer is promoted again. Any other point is
                                // before the intersection, or before all we can
                                // roll back to.
                                let agreed = is_initial
                                    && rollback_hash.map(|h| (rollback_slot, h))
                                        == agreed_intersection;
                                let result = if agreed {
                                    ChainSyncClientResult::NoMoreIntersection
                                } else {
                                    ChainSyncClientResult::RolledBackPastIntersection
                                };
                                return Ok(result.with_outstanding(outstanding, awaiting_since));
                            }

                            if initial_rollback {
                                initial_rollback = false;
                                debug!(
                                    %peer_addr,
                                    rollback_slot,
                                    immutable_slot,
                                    "Skipping rollback depth check for initial \
                                     post-intersection rollback (in-volatile-window)",
                                );
                            } else {
                                let chain_tip_slot = chain_db
                                    .read()
                                    .await
                                    .get_tip()
                                    .point
                                    .slot()
                                    .map(|s| s.0)
                                    .unwrap_or(0);

                                if chain_tip_slot > rollback_slot {
                                    let depth_slots = chain_tip_slot - rollback_slot;
                                    // Scale by active_slots_coeff: e.g. 0.05 → 20 slots/block.
                                    // Use 2x safety margin → k * (1/coeff) * 2.
                                    let slots_per_block =
                                        active_slots_coeff.1.div_ceil(active_slots_coeff.0.max(1));
                                    let threshold_slots = security_param
                                        .saturating_mul(slots_per_block)
                                        .saturating_mul(2);
                                    if depth_slots > threshold_slots {
                                        warn!(
                                            %peer_addr,
                                            depth_slots,
                                            threshold_slots,
                                            security_param,
                                            chain_tip_slot,
                                            rollback_slot,
                                            "MsgRollBackward exceeds k-block limit — \
                                             ending ChainSync \
                                             (RolledBackPastIntersection)"
                                        );
                                        return Ok(
                                            ChainSyncClientResult::RolledBackPastIntersection
                                                .with_outstanding(outstanding, awaiting_since),
                                        );
                                    }
                                }
                            }
                        }

                        info!(
                            %peer_addr,
                            rollback_point = %prim_point,
                            tip_slot,
                            tip_block_number,
                            "ChainSync rollback",
                        );

                        // Count non-initial MsgRollBackward messages for observability.
                        // The first MsgRollBackward after intersection is
                        // expected protocol behavior — not a real fork.
                        //
                        // This is per-peer ChainSync protocol chatter (a peer
                        // resyncing its own candidate fragment), NOT a ledger-level
                        // reorg — a peer routinely sends several of these per
                        // resync even when this node's own chain never changes.
                        // See `Metrics::ledger_reorg_total` for the actual
                        // chain-switch count (#1098).
                        if !is_initial {
                            metrics
                                .chainsync_rollback_messages
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }

                        // Remove headers after the rollback point and read the
                        // post-trim length so refill can be hysteresis-gated.
                        metrics.record_advertised_peer_tip(tip_slot);
                        let pending_count = {
                            let mut chains = candidate_chains.write().await;
                            if let Some(entry) = chains.get_mut(&peer_addr) {
                                entry.pending_headers.retain(|h| h.slot <= rollback_slot);
                                entry.tip_slot = tip_slot;
                                entry.tip_hash = tip_hash;
                                entry.tip_block_number = tip_block_number;
                                // Issue #654 P1.b — reset per-peer eager
                                // op-cert counters on rollback. Phase 1
                                // simplification of #652 C5: rather than
                                // maintain a rewindable per-peer
                                // candidate-state history, we drop the
                                // counters entirely. Worst case: the
                                // next batch of headers on the peer's
                                // post-rollback chain re-establishes
                                // counters from the seed map (empty),
                                // which is what the global apply-time
                                // validator also does for unseen pools.
                                // Body apply remains the source of truth.
                                entry.eager_opcert_counters.clear();
                                entry.pending_headers.len()
                            } else {
                                0
                            }
                        };

                        // MsgRollBackward is deliberately NOT forwarded to a
                        // global rollback handler.  A single peer's rollback
                        // only means that peer trimmed its candidate fragment;
                        // it does not imply our preferred chain has changed.
                        // Matches Haskell `ChainSync.Client::rollBackward`:
                        // only `theirFrag` (per-peer candidate) is trimmed;
                        // chain selection decides whether to actually switch.
                        //
                        // Our ledger is rolled back only via the TriggeredFork
                        // verdict from ChainSelQueue (see apply_fetched_block
                        // in node/mod.rs), which fires when a competing fork
                        // fetched from BlockFetch is strictly preferred by
                        // chain density.  A blanket rollback here caused
                        // unwarranted ~1500-block ledger regressions when any
                        // single peer fell behind and reconnected offering
                        // an old intersection point (see 2026-04-21 fix).
                        let _ = &prim_point;

                        // Refill pipeline after rollback (hysteresis-gated).
                        if should_refill_pipeline(
                            at_tip,
                            outstanding,
                            low_mark,
                            pending_count,
                            &mut throttled,
                        ) {
                            let to_send = pipeline_target_depth(
                                known_gap(client_block_no, peer_tip_block_no),
                                high_mark,
                            )
                            .saturating_sub(outstanding);
                            debug!(
                                %peer_addr,
                                outstanding,
                                low_mark,
                                to_send,
                                "ChainSync refilling pipeline after rollback",
                            );
                            for _ in 0..to_send {
                                let req = cs_encode(&ChainSyncMessage::MsgRequestNext);
                                channel.send(req).await.map_err(|e| {
                                    anyhow::anyhow!("ChainSync pipeline refill failed: {e}")
                                })?;
                                outstanding += 1;
                            }
                            debug!(%peer_addr, outstanding, "ChainSync pipeline refilled");
                        } else {
                            debug!(
                                %peer_addr,
                                outstanding,
                                low_mark,
                                pending_count,
                                throttled,
                                "ChainSync post-rollback: not refilling \
                                 (pipeline full or candidate throttled)",
                            );
                        }
                    }

                    ChainSyncMessage::MsgAwaitReply => {
                        // At tip: the server has no new blocks right now.
                        // Do NOT decrement outstanding — MsgAwaitReply doesn't
                        // consume a request. The server will eventually respond
                        // with MsgRollForward or MsgRollBackward.
                        //
                        // Historicity: a peer claiming OUR candidate tip is
                        // its chain tip (MsgAwaitReply) while that tip is
                        // older than the cutoff is stalling us on a stale
                        // chain (Haskell judges the candidate tip's
                        // HeaderStateWithTime on HistoricalMsgAwaitReply).
                        if historicity_cutoff_secs.is_some()
                            && gsm_snapshot_rx.borrow().state
                                != crate::gsm::GenesisSyncState::CaughtUp
                        {
                            let frag = peer_state.fragment_snapshot();
                            let judged = match frag.head() {
                                crate::genesis_peer_state::FragAnchor::Point(slot, _) => {
                                    Some(slot)
                                }
                                crate::genesis_peer_state::FragAnchor::Origin => None,
                            };
                            if let Some(judged) = judged {
                                let view = ledger_view.load();
                                judge_historicity(judged, &view, "MsgAwaitReply")?;
                            }
                        }

                        // Genesis state: idlingStart (lossless; the GSM event
                        // below is a wakeup hint only). The LoP bucket is
                        // PAUSED while awaiting — an at-tip peer consumes no
                        // patience (Haskell onMsgAwaitReply: idlingStart >>
                        // lbPause).
                        awaiting_since.get_or_insert_with(tokio::time::Instant::now);
                        peer_state.on_await_reply();
                        lop_bucket.pause(std::time::Instant::now());

                        // CSJ: any peer claiming it has no more headers leaves
                        // CSJ (Haskell onAwaitReply: disengage + backfill /
                        // elect successor).
                        if let Some(ref csj) = csj {
                            csj.on_await_reply(&peer_addr);
                        }

                        // Emit PeerIdling to the GSM actor so the GDD knows
                        // this peer has stopped sending blocks.
                        if let Err(e) = gsm_event_tx.try_send(crate::gsm::GsmEvent::PeerIdling {
                            addr: peer_addr,
                        }) {
                            debug!(%peer_addr, "GSM PeerIdling event dropped: {e}");
                        }
                        if !at_tip {
                            at_tip = true;
                            // Rate-limit "at tip" logging to at most once per
                            // 60 seconds globally across all peers.
                            //
                            // Rationale: when an inbound peer (e.g. a Haskell
                            // node syncing the full chain from Dugite) sends
                            // rapid MsgRollForward+MsgAwaitReply pairs, the
                            // at_tip flag toggles false→true on every single
                            // block — up to 1.2 million times in 10 minutes.
                            // Each log event at INFO floods the log file,
                            // filling 120MB in under 10 minutes and causing
                            // measurable I/O contention that stalls the main
                            // sync loop.
                            //
                            // Use compare_exchange (not load+store) so that
                            // concurrent tasks racing on the same 60-second
                            // window don't all win and each log once. Only the
                            // task that successfully stores wins.
                            static LAST_LOG: std::sync::atomic::AtomicU64 =
                                std::sync::atomic::AtomicU64::new(0);
                            let now_secs = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            let prev = LAST_LOG.load(std::sync::atomic::Ordering::Relaxed);
                            if now_secs.saturating_sub(prev) >= 60
                                && LAST_LOG
                                    .compare_exchange(
                                        prev,
                                        now_secs,
                                        std::sync::atomic::Ordering::Relaxed,
                                        std::sync::atomic::Ordering::Relaxed,
                                    )
                                    .is_ok()
                            {
                                // Emit at DEBUG — "at tip waiting for new block"
                                // is normal steady-state and does not warrant INFO.
                                debug!(
                                    %peer_addr,
                                    headers_received,
                                    "ChainSync at tip — awaiting new blocks",
                                );
                            }
                        }
                    }

                    other => {
                        // B1: State machine violation — a pipelined ChainSync client
                        // MUST NOT silently skip unexpected messages.  Doing so
                        // desynchronises the `outstanding` counter from the peer's
                        // actual state: either the pipeline drains to zero (sync
                        // stalls) or we keep sending MsgRequestNext when the peer
                        // no longer expects them (peer disconnects with AgencyViolation).
                        //
                        // The Haskell typed-protocol framework makes this impossible at
                        // compile time; we enforce the same invariant at runtime here by
                        // returning an error that triggers peer disconnect and reconnection.
                        return Err(anyhow::anyhow!(
                            "ChainSync state machine violation from {peer_addr}: \
                             unexpected message {other:?} (outstanding={outstanding}); \
                             disconnecting to trigger reconnection"
                        ));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod seed_peer_counter_tests {
    use super::*;
    use dugite_primitives::hash::Hash28;

    fn pool(b: u8) -> Hash28 {
        Hash28::from_bytes([b; 28])
    }

    /// The Mithril genesis-bootstrap fix: a per-peer counter map that does
    /// NOT yet track a pool is seeded from the global (snapshot-derived)
    /// counter, so the OCERT check sees the real baseline (e.g. 5) instead of
    /// falling back to 0 and falsely rejecting the pool's first eager header.
    #[test]
    fn seeds_absent_pool_from_global() {
        let mut peer: HashMap<Hash28, u64> = HashMap::new();
        let mut global: HashMap<Hash28, u64> = HashMap::new();
        global.insert(pool(0x85), 5); // TPREP-style snapshot counter
        global.insert(pool(0x99), 463); // preprod max

        seed_peer_counter_from_global(&mut peer, &global, pool(0x85));
        assert_eq!(
            peer.get(&pool(0x85)),
            Some(&5),
            "absent pool must seed from global"
        );
        // Only the requested pool is seeded (lazy, O(1) per first-seen pool).
        assert_eq!(
            peer.get(&pool(0x99)),
            None,
            "unrelated pool must not be seeded"
        );
    }

    /// A per-peer entry that already exists (the peer's own fork advanced the
    /// counter past the snapshot value) must NOT be overwritten by the global
    /// seed — the diverged per-peer view wins.
    #[test]
    fn preserves_existing_peer_entry() {
        let mut peer: HashMap<Hash28, u64> = HashMap::new();
        peer.insert(pool(0x85), 7); // peer advanced past snapshot's 5
        let mut global: HashMap<Hash28, u64> = HashMap::new();
        global.insert(pool(0x85), 5);

        seed_peer_counter_from_global(&mut peer, &global, pool(0x85));
        assert_eq!(
            peer.get(&pool(0x85)),
            Some(&7),
            "existing peer entry must be preserved"
        );
    }

    /// A pool absent from BOTH maps stays absent — the validator's
    /// known-issuer fallback (counter 0) then applies, which is correct for a
    /// genuinely counter-0 pool on a from-genesis node.
    #[test]
    fn pool_absent_from_global_stays_absent() {
        let mut peer: HashMap<Hash28, u64> = HashMap::new();
        let global: HashMap<Hash28, u64> = HashMap::new();
        seed_peer_counter_from_global(&mut peer, &global, pool(0x85));
        assert!(peer.is_empty(), "no entry when global lacks the pool");
    }

    /// Eager-validation outcome mapping (review of #756): an opcert
    /// over-increment is DEFERRED (Ok(false)/skip) because the per-peer
    /// counter is not authoritative for the upper bound — the body-apply
    /// path re-checks it. Every other error stays fatal; success → Ok(true).
    #[test]
    fn eager_defers_over_increment_keeps_other_faults_fatal() {
        use dugite_consensus::ConsensusError;

        // Success → validated.
        assert!(classify_eager_validation_result(Ok(())).unwrap());

        // Over-increment → deliberate skip, NOT a peer fault.
        let over = Err(ConsensusError::OpcertCounterOverIncremented {
            got: 5,
            last_seen: 0,
        });
        assert!(
            !classify_eager_validation_result(over).unwrap(),
            "over-increment must be deferred to body apply, never penalise the peer here"
        );

        // The opcert LOWER bound (replay-regression guard) stays FATAL — a
        // stale baseline can only make it more conservative, never permissive,
        // so eager enforcement is safe.
        let regress = Err(ConsensusError::OpcertSequenceRegression {
            got: 2,
            expected: 5,
        });
        assert!(
            classify_eager_validation_result(regress).is_err(),
            "CounterTooSmall/regression must remain a fatal eager fault"
        );

        // An unrelated crypto fault stays fatal.
        let bad = Err(ConsensusError::InvalidBlock("kes".into()));
        assert!(classify_eager_validation_result(bad).is_err());

        // OutsideForecast → deliberate skip, NOT a peer fault. The eager forecast
        // uses the throttled lock-free view (which can freeze far behind the applied
        // tip); the FRESH tip watch already gated the header in forecast_park, and
        // body apply re-forecasts authoritatively. Treating it as fatal here churned
        // all peers at the mainnet Babbage→Conway boundary (2026-06-13).
        let stale = Err(ConsensusError::OutsideForecast(
            dugite_consensus::OutsideForecastRange {
                at: Some(dugite_primitives::time::SlotNo(133_109_521)),
                max_for: dugite_primitives::time::SlotNo(133_239_122),
                requested: dugite_primitives::time::SlotNo(133_660_855),
            },
        ));
        assert!(
            !classify_eager_validation_result(stale).unwrap(),
            "stale-view OutsideForecast must be deferred to body apply, never disconnect"
        );
    }

    /// End-to-end of the regression: a peer map seeded from a snapshot global
    /// then validated against the praos OCERT predicate accepts the pool's
    /// snapshot counter, where the un-seeded (empty) map would reject it.
    #[test]
    fn seeded_counter_accepts_snapshot_value_unseeded_rejects() {
        // Model the OCERT predicate the way validate_header checks it:
        // m = counter-for-pool (or 0 if known issuer but absent); reject when
        // n > m + 1 (CounterOverIncrementedOCERT).
        let n = 5u64; // header's opcert counter (TPREP at snapshot)
        let mut global: HashMap<Hash28, u64> = HashMap::new();
        global.insert(pool(0x85), 5);

        // Un-seeded (the bug): empty peer map → m falls back to 0 → 5 > 1 → reject.
        let unseeded: HashMap<Hash28, u64> = HashMap::new();
        let m_unseeded = unseeded.get(&pool(0x85)).copied().unwrap_or(0);
        assert!(
            n > m_unseeded + 1,
            "un-seeded map reproduces the false rejection"
        );

        // Seeded (the fix): m = 5 → 5 > 6 is false → accept.
        let mut seeded: HashMap<Hash28, u64> = HashMap::new();
        seed_peer_counter_from_global(&mut seeded, &global, pool(0x85));
        let m_seeded = seeded.get(&pool(0x85)).copied().unwrap_or(0);
        assert!(
            n <= m_seeded + 1,
            "seeded map accepts the pool's snapshot counter"
        );
    }
}

#[cfg(test)]
mod forecast_park_tests {
    use super::*;
    use crate::node::ledger_view::LedgerView;
    use dugite_ledger::LedgerState;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::SlotNo;
    use std::time::Duration;

    /// Build a fresh `LedgerView` published into an `ArcSwap`, with the
    /// supplied tip slot + stability window. Used by the forecast tests to
    /// drive the helper without needing a full `Node`.
    fn make_view_swap(tip_slot: u64, stability_window: u64) -> Arc<arc_swap::ArcSwap<LedgerView>> {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.tip.point = if tip_slot == 0 {
            dugite_primitives::block::Point::Origin
        } else {
            dugite_primitives::block::Point::Specific(
                SlotNo(tip_slot),
                dugite_primitives::hash::Hash32::ZERO,
            )
        };
        state.stability_window_3kf = stability_window;
        let view = LedgerView::from_state(&state);
        Arc::new(arc_swap::ArcSwap::from_pointee(view))
    }

    /// A hang guard on the paused clock: a park waits on a timer, which the
    /// paused clock jumps to at once, so a header that parks fails at once.
    const PARK_HANG_GUARD: Duration = Duration::from_secs(10);

    /// Issue #654: a header well within the forecast horizon returns Ok
    /// without parking. On a paused clock every park waits on a timer, which
    /// moves the clock: "did not park" is "the clock did not move", whatever
    /// the CPU load.
    #[tokio::test(start_paused = true)]
    async fn forecast_within_horizon_returns_ok_immediately() {
        let view = make_view_swap(1_000, 100); // max_for = 1001 + 100 = 1101
        let (_tx, mut rx) = watch::channel(1_000u64);
        let cancel = CancellationToken::new();
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        let start = tokio::time::Instant::now();
        tokio::time::timeout(
            PARK_HANG_GUARD,
            forecast_park_or_disconnect(&peer, 1_050, &view, &mut rx, &cancel, None, 0),
        )
        .await
        .expect("slot 1050 is within [1000, 1101) and must not park")
        .expect("slot 1050 is within [1000, 1101)");
        assert_eq!(
            tokio::time::Instant::now(),
            start,
            "returned without parking"
        );
    }

    /// Byron's forecast from a ledger at Origin is `0 + 1 + 2k`, not `2k`:
    /// Haskell's `at` is `NotOrigin lastSlot` (0 at genesis), so its `Origin`
    /// arm is dead (`Byron/Ledger/Ledger.hs:316-323`). A header at slot `2k`
    /// is therefore in range; the exclusive bound is `2k + 1`.
    #[tokio::test(start_paused = true)]
    async fn byron_forecast_at_origin_reaches_two_k_inclusive() {
        let k = 100u64;
        let view = make_view_swap(0, 129_600);
        let (_tx, mut rx) = watch::channel(0u64);
        let cancel = CancellationToken::new();
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        let start = tokio::time::Instant::now();
        tokio::time::timeout(
            PARK_HANG_GUARD,
            forecast_park_with_window(&peer, 2 * k, &view, &mut rx, &cancel, None, 0, Some(k)),
        )
        .await
        .expect("slot 2k is within [0, 2k + 1) and must not park")
        .expect("in range");
        assert_eq!(
            tokio::time::Instant::now(),
            start,
            "slot 2k returned without parking"
        );
        // One past the bound parks (and is cancelled here).
        cancel.cancel();
        forecast_park_with_window(&peer, 2 * k + 1, &view, &mut rx, &cancel, None, 0, Some(k))
            .await
            .expect("cancel returns Ok");
    }

    /// Issue #654: a header past the horizon parks until the tip advances
    /// enough to bring it into range, then returns Ok. On a paused clock the
    /// only timers are the writer's 100 ms and the park's 60 s timeout, so the
    /// park returns at exactly 100 ms if, and only if, the tip advance woke it.
    #[tokio::test(start_paused = true)]
    async fn forecast_parks_then_wakes_on_tip_advance() {
        // tip=1000, sw=100 → max_for=1101 → slot 1500 is outside.
        let view = make_view_swap(1_000, 100);
        let (tx, mut rx) = watch::channel(1_000u64);
        let cancel = CancellationToken::new();
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let view_for_writer = Arc::clone(&view);

        // After 100ms: advance the tip to slot 1500 so max_for = 1601 and
        // slot 1500 becomes valid.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
            state.tip.point = dugite_primitives::block::Point::Specific(
                SlotNo(1_500),
                dugite_primitives::hash::Hash32::ZERO,
            );
            state.stability_window_3kf = 100;
            view_for_writer.store(Arc::new(LedgerView::from_state(&state)));
            let _ = tx.send(1_500);
        });

        let start = tokio::time::Instant::now();
        tokio::time::timeout(
            PARK_HANG_GUARD,
            forecast_park_or_disconnect(&peer, 1_500, &view, &mut rx, &cancel, None, 0),
        )
        .await
        .expect("the park ended within the hang guard")
        .expect("park should wake and succeed after tip advance");
        assert_eq!(
            tokio::time::Instant::now() - start,
            Duration::from_millis(100),
            "the park returned when the tip advanced"
        );
    }

    /// Issue #654: cancellation while parked returns `Ok(())` so the outer
    /// cancel handling can propagate.
    #[tokio::test]
    async fn forecast_park_returns_ok_on_cancel() {
        let view = make_view_swap(1_000, 100);
        let (_tx, mut rx) = watch::channel(1_000u64);
        let cancel = CancellationToken::new();
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });

        // Header slot 2000 is way outside; only cancel can break us out
        // (other than the 60s timeout we don't want to wait for).
        forecast_park_or_disconnect(&peer, 2_000, &view, &mut rx, &cancel, None, 0)
            .await
            .expect("cancel must short-circuit to Ok");
    }

    /// #sync-eval Fix 1: the pure timeout-selection gate. Behind the network
    /// tip by > a stability window ⇒ patient bulk bound; otherwise the tight
    /// at-tip bound. The comparison is strict (`>`), and both bounds are finite.
    #[test]
    fn forecast_park_timeout_selects_bound_by_tip_gap() {
        let sw = 100u64;
        // At/near tip: gap 0, gap < sw, gap == sw (strict >) → tight bound.
        assert_eq!(
            forecast_park_timeout(1_000, 1_000, sw),
            FORECAST_PARK_TIMEOUT
        );
        assert_eq!(
            forecast_park_timeout(1_050, 1_000, sw),
            FORECAST_PARK_TIMEOUT
        );
        assert_eq!(
            forecast_park_timeout(1_100, 1_000, sw),
            FORECAST_PARK_TIMEOUT,
            "gap == stability_window is NOT behind (strict >)"
        );
        // Behind: gap sw+1 and far behind → patient bulk bound.
        assert_eq!(
            forecast_park_timeout(1_101, 1_000, sw),
            FORECAST_PARK_TIMEOUT_BULK,
            "gap == stability_window + 1 ⇒ behind"
        );
        assert_eq!(
            forecast_park_timeout(50_000_000, 1_000, sw),
            FORECAST_PARK_TIMEOUT_BULK
        );
        // Unknown / stale network tip (0) or local ahead → tight bound, never panics.
        assert_eq!(forecast_park_timeout(0, 1_000, sw), FORECAST_PARK_TIMEOUT);
        // Both bounds finite (no infinite park is representable).
        assert!(
            FORECAST_PARK_TIMEOUT_BULK.as_secs() > 0 && FORECAST_PARK_TIMEOUT_BULK.as_secs() < 3600
        );
    }

    /// #sync-eval Fix 1: when we are far BEHIND the network tip (Praos
    /// from-genesis bulk sync), a header beyond the forecast horizon must NOT
    /// disconnect the peer at the tight 60s bound — that transient-stall churn
    /// collapsed the whole peer set in the live preprod repro. It must stay
    /// parked through `FORECAST_PARK_TIMEOUT` and only disconnect at the patient
    /// `FORECAST_PARK_TIMEOUT_BULK` (so the watchdog is still BOUNDED — a real
    /// wedge is surfaced, never an infinite silent park).
    ///
    /// On the pre-fix code this test FAILS: behind-tip used the same 60s bound,
    /// so the task returns `Err` shortly after 60s and the "still parked at 61s"
    /// assertion trips.
    #[tokio::test(start_paused = true)]
    async fn forecast_park_behind_network_tip_is_patient_then_bounded() {
        // tip=1000, sw=100 → max_for=1101 → header 5000 is beyond the horizon.
        let view = make_view_swap(1_000, 100);
        // network tip leads our local tip (1000) by far more than sw=100 ⇒
        // behind_network_tip = true ⇒ patient FORECAST_PARK_TIMEOUT_BULK.
        let network_tip = 1_000 + 100 + 50_000;
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        // tip_rx never advances (apply wedged): only the timeout can end the park.
        let (_tx, rx) = watch::channel(1_000u64);
        let cancel = CancellationToken::new();

        let handle = tokio::spawn(async move {
            let mut rx = rx;
            forecast_park_or_disconnect(&peer, 5_000, &view, &mut rx, &cancel, None, network_tip)
                .await
        });
        // Let the spawned task reach its internal sleep before advancing time.
        tokio::task::yield_now().await;

        // Past the at-tip 60s bound but well under the bulk 300s bound:
        // must still be parked (the fix — old code would have disconnected).
        tokio::time::advance(FORECAST_PARK_TIMEOUT + Duration::from_secs(5)).await;
        assert!(
            !handle.is_finished(),
            "behind network tip: must stay parked past the 60s at-tip bound, not disconnect"
        );

        // Past the bulk bound: the watchdog MUST fire (bounded — no infinite
        // silent park even though network_tip stayed far ahead the whole time).
        tokio::time::advance(FORECAST_PARK_TIMEOUT_BULK).await;
        let res = handle.await.expect("task joins");
        assert!(
            res.is_err(),
            "behind network tip: a genuinely wedged ledger must still disconnect at the bulk bound"
        );
    }

    /// #sync-eval Fix 1: when we are AT/near the network tip, a header beyond
    /// the horizon with no local progress is genuinely suspicious and must
    /// still disconnect at the tight 60s bound (behaviour preserved).
    #[tokio::test(start_paused = true)]
    async fn forecast_park_at_tip_disconnects_at_60s() {
        let view = make_view_swap(1_000, 100);
        // network tip within one stability window of local ⇒ behind=false ⇒ 60s.
        let network_tip = 1_000 + 50;
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let (_tx, rx) = watch::channel(1_000u64);
        let cancel = CancellationToken::new();

        let handle = tokio::spawn(async move {
            let mut rx = rx;
            forecast_park_or_disconnect(&peer, 5_000, &view, &mut rx, &cancel, None, network_tip)
                .await
        });
        tokio::task::yield_now().await;

        // Under 60s: still parked.
        tokio::time::advance(FORECAST_PARK_TIMEOUT - Duration::from_secs(5)).await;
        assert!(!handle.is_finished(), "at tip: parked until the 60s bound");
        // Past 60s: disconnects (and crucially does NOT wait the full 300s).
        tokio::time::advance(Duration::from_secs(10)).await;
        let res = handle.await.expect("task joins");
        assert!(res.is_err(), "at tip + silent: disconnect at the 60s bound");
    }

    /// Issue #654 P1.b: `extract_era_tag_from_wrapped_header` reads the
    /// HFC era tag from a valid Shelley+ wrap.
    #[test]
    fn extract_era_tag_reads_shelley_plus_wrap() {
        use minicbor::Encoder;
        for tag in [2u64, 3, 4, 5, 6, 7, 8] {
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).unwrap();
            enc.u64(tag).unwrap();
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(b"inner").unwrap();
            assert_eq!(
                extract_era_tag_from_wrapped_header(&buf),
                Some(tag),
                "era_tag {tag} should round-trip"
            );
        }
    }

    /// Byron N2N wrap returns None — its first element is a nested array,
    /// not a uint.
    #[test]
    fn extract_era_tag_rejects_byron_wrap() {
        use minicbor::Encoder;
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.array(2).unwrap(); // nested array (byron payload shape) — NOT a uint
        enc.u64(0).unwrap();
        enc.u64(100).unwrap();
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(b"byron-inner").unwrap();
        assert_eq!(extract_era_tag_from_wrapped_header(&buf), None);
    }

    /// A pre-Conway header is not eagerly VALIDATED (it returns `Ok(false)` once it decodes; see
    /// `eager_intake_refuses_a_header_with_trailing_bytes` for the real ones), but one whose
    /// payload does not decode is refused: Haskell's ChainSync codec decodes every header with
    /// `unwrapCBORinCBOR ((Right .) <$> decodeShelleyHeader)`, so a payload
    /// `decodeShelleyHeader` refuses is a codec error that disconnects the peer. The peer used to
    /// be kept and the undecodable header queued for fetch (only trailing bytes were refused).
    #[test]
    fn eager_validate_header_refuses_an_undecodable_pre_conway_header() {
        use minicbor::Encoder;
        use std::collections::HashMap;

        let consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        let state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let view = crate::node::ledger_view::LedgerView::from_state(&state);
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        // WIRE HFC indices (Byron combined at 0): 1=Shelley … 5=Babbage.
        for tag in [1u64, 2, 3, 4, 5] {
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).unwrap();
            enc.u64(tag).unwrap();
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(b"x").unwrap();

            let mut counters = HashMap::new();
            let result = eager_validate_header(&peer, &buf, 0, &consensus, &view, &mut counters);
            assert!(
                result.is_err(),
                "era_tag {tag}: an undecodable header must disconnect the peer (got {result:?})"
            );
            assert!(
                counters.is_empty(),
                "a refusal must not mutate peer counters"
            );
        }
    }

    /// ChainSync intake: a header that does not fill its `#6.24` payload, or bytes after the
    /// `[era, #6.24(bytes)]` wrapper, disconnect the peer in every Shelley-family era.
    ///
    /// Haskell decodes every ChainSync header with
    /// `decodeNodeToNode _ _ = unwrapCBORinCBOR ((Right .) <$> decodeShelleyHeader)`
    /// (ouroboros-consensus 5.4.0.1 `Shelley/Node/Serialisation.hs` L212); `fromSerialised`
    /// fails with "trailing bytes in CBOR-in-CBOR". Pre-Conway headers are not eagerly
    /// validated, so before the fix they were accepted and keyed by a hash over the junk.
    #[test]
    fn eager_intake_refuses_a_header_with_trailing_bytes() {
        use std::collections::HashMap;

        let consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        let state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let view = crate::node::ledger_view::LedgerView::from_state(&state);
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        // "allegra" is the Mary fixture: the repository has no real Allegra block, and the
        // header formats are the same.
        let header_of = |name: &str| -> Vec<u8> {
            let name = if name == "allegra" { "mary" } else { name };
            let path = format!(
                "{}/../dugite-serialization/tests/test_vectors/{name}.hex",
                env!("CARGO_MANIFEST_DIR")
            );
            let full = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
            let mut d = minicbor::Decoder::new(&full);
            d.array().unwrap();
            d.u64().unwrap();
            d.array().unwrap();
            let s = d.position();
            d.skip().unwrap();
            full[s..d.position()].to_vec()
        };
        let wrap = |wire: u64, header: &[u8]| -> Vec<u8> {
            let mut buf = Vec::new();
            let mut enc = minicbor::Encoder::new(&mut buf);
            enc.array(2).unwrap();
            enc.u64(wire).unwrap();
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(header).unwrap();
            buf
        };

        // Wire HFC indices: 1 Shelley, 2 Allegra, 3 Mary, 4 Alonzo, 5 Babbage, 6 Conway.
        for (name, wire) in [
            ("shelley", 1u64),
            ("allegra", 2),
            ("mary", 3),
            ("alonzo", 4),
            ("babbage", 5),
            ("conway", 6),
        ] {
            let header = header_of(name);
            let exact = eager_validate_header(
                &peer,
                &wrap(wire, &header),
                0,
                &consensus,
                &view,
                &mut HashMap::new(),
            );
            if wire < 6 {
                assert!(
                    matches!(exact, Ok(false)),
                    "{name}: the exact header passes intake (got {exact:?})"
                );
            }
            for junk in [&[0x00u8][..], &[0xf6], &[0x82, 0x00, 0x00]] {
                let mut padded = header.clone();
                padded.extend_from_slice(junk);
                let inside = eager_validate_header(
                    &peer,
                    &wrap(wire, &padded),
                    0,
                    &consensus,
                    &view,
                    &mut HashMap::new(),
                );
                assert!(
                    matches!(&inside, Err(e) if e.to_string().contains("DecoderErrorLeftover")),
                    "{name}: a header followed by {junk:02x?} inside tag 24 must be refused, \
                     got {inside:?}"
                );
                let mut outer = wrap(wire, &header);
                outer.extend_from_slice(junk);
                let after =
                    eager_validate_header(&peer, &outer, 0, &consensus, &view, &mut HashMap::new());
                assert!(
                    matches!(&after, Err(e) if e.to_string().contains("DecoderErrorLeftover")),
                    "{name}: bytes {junk:02x?} after the header wrapper must be refused, \
                     got {after:?}"
                );
            }
        }
    }

    /// A non-Byron header whose envelope is not `[era, #6.24(bstr)]` is a decoding failure
    /// (`dispatchDecoder`), not something to leave for the body apply.
    #[test]
    fn eager_validate_header_refuses_a_malformed_envelope() {
        use std::collections::HashMap;
        let consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        let state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let view = crate::node::ledger_view::LedgerView::from_state(&state);
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut counters = HashMap::new();

        let result =
            eager_validate_header(&peer, &[0xff, 0x00], 0, &consensus, &view, &mut counters);
        assert!(result.is_err(), "got {result:?}");
    }

    /// Issue #654 P1.b: Conway header CBOR that fails to decode returns
    /// `Err`, so the caller disconnects the peer with a labelled reason.
    /// (The valid-header round-trip is exercised via the integration
    /// path; here we just confirm the Err path fires.)
    #[test]
    fn eager_validate_header_errors_on_undecodable_conway_header() {
        use minicbor::Encoder;
        use std::collections::HashMap;

        let consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        let state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let view = crate::node::ledger_view::LedgerView::from_state(&state);
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        // Build wraps for the WIRE Conway (6) and Dijkstra (7) indices whose
        // inner bytes are not a valid header — the decoder must return Err
        // and eager_validate_header must propagate (i.e. the era gate lets
        // both through to the decode).
        for tag in [6u64, 7] {
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).unwrap();
            enc.u64(tag).unwrap();
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(b"garbage").unwrap();

            let mut counters = HashMap::new();
            let result = eager_validate_header(&peer, &buf, 0, &consensus, &view, &mut counters);
            assert!(
                result.is_err(),
                "undecodable wire-tag-{tag} header must Err (got {result:?})"
            );
        }
    }

    /// Issue #654: Byron headers bypass the forecast check entirely
    /// (PBFT doesn't use Praos forecast semantics).
    #[test]
    fn is_byron_wrapped_header_distinguishes_byron_from_shelley() {
        use minicbor::Encoder;
        // Shelley+ HFC wrap: [era_tag(uint), tag24(bytes)]
        let mut shelley = Vec::new();
        let mut enc = Encoder::new(&mut shelley);
        enc.array(2).unwrap();
        enc.u64(6).unwrap(); // Babbage era
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(b"inner").unwrap();
        assert!(
            !is_byron_wrapped_header(&shelley),
            "Shelley+ wrap must NOT be classified as Byron"
        );

        // Byron N2N wrap is array(2) with era_id=0 + complex payload.
        // We don't need to construct a fully-valid one for this predicate
        // test — just verify the negative path; `unwrap_byron_n2n_header`
        // has its own positive-path coverage elsewhere.
        let not_byron: &[u8] = &[];
        assert!(!is_byron_wrapped_header(not_byron));
    }
}

#[cfg(test)]
mod chainsync_task_tests {
    use super::*;

    /// `classify_intersect_response` must map every `ChainSyncMessage` variant
    /// correctly: only `MsgIntersectFound`/`NotFound` are legitimate replies in
    /// StIntersect; the three server next-phase responses are stale residue to
    /// discard; everything else is a protocol violation. (Drives the stale-
    /// RollForward-on-reused-mux fix.)
    #[test]
    fn classify_intersect_response_covers_all_variants() {
        let found = ChainSyncMessage::MsgIntersectFound {
            point: CodecPoint::Origin,
            tip_slot: 1,
            tip_hash: [0u8; 32],
            tip_block_number: 1,
        };
        let not_found = ChainSyncMessage::MsgIntersectNotFound {
            tip_slot: 1,
            tip_hash: [0u8; 32],
            tip_block_number: 1,
        };
        let roll_fwd = ChainSyncMessage::MsgRollForward {
            header: vec![],
            tip_slot: 1,
            tip_hash: [0u8; 32],
            tip_block_number: 1,
        };
        let roll_back = ChainSyncMessage::MsgRollBackward {
            point: CodecPoint::Origin,
            tip_slot: 1,
            tip_hash: [0u8; 32],
            tip_block_number: 1,
        };
        assert_eq!(classify_intersect_response(&found), IntersectOutcome::Found);
        assert_eq!(
            classify_intersect_response(&not_found),
            IntersectOutcome::NotFound
        );
        // The three stale next-phase responses (reused-mux residue):
        assert_eq!(
            classify_intersect_response(&roll_fwd),
            IntersectOutcome::StaleNextPhase
        );
        assert_eq!(
            classify_intersect_response(&roll_back),
            IntersectOutcome::StaleNextPhase
        );
        assert_eq!(
            classify_intersect_response(&ChainSyncMessage::MsgAwaitReply),
            IntersectOutcome::StaleNextPhase
        );
        // Client-agency / terminal messages are genuine violations here:
        assert_eq!(
            classify_intersect_response(&ChainSyncMessage::MsgRequestNext),
            IntersectOutcome::Invalid
        );
        assert_eq!(
            classify_intersect_response(&ChainSyncMessage::MsgFindIntersect(vec![])),
            IntersectOutcome::Invalid
        );
        assert_eq!(
            classify_intersect_response(&ChainSyncMessage::MsgDone),
            IntersectOutcome::Invalid
        );
    }

    /// Build a `MuxChannel` whose ingress is preloaded with the given complete
    /// CBOR frames (each a `cs_encode`d `ChainSyncMessage`), then closed. Lets
    /// `read_intersect_reply` be driven without a live mux/egress.
    fn preload_chainsync_channel(frames: Vec<Vec<u8>>) -> dugite_network::MuxChannel {
        use dugite_network::{Direction, MuxChannel};
        type Bytes = tokio_util::bytes::Bytes;
        let (egress_tx, _egress_rx) = tokio::sync::mpsc::channel::<(u16, Direction, Bytes)>(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel::<Bytes>(64);
        for f in frames {
            ingress_tx
                .try_send(Bytes::from(f))
                .expect("preload ingress");
        }
        drop(ingress_tx); // close after preloading; recv yields buffered frames first
        MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65_536,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
    }

    fn test_addr() -> std::net::SocketAddr {
        "127.0.0.1:3001".parse().unwrap()
    }

    fn window_test_hash(n: u64) -> dugite_primitives::hash::Hash32 {
        let mut b = [0u8; 32];
        b[24..].copy_from_slice(&n.to_be_bytes());
        dugite_primitives::hash::Hash32::from_bytes(b)
    }

    /// Blocks 1..=10 immutable, 11..=100 volatile, slot = block number.
    fn window_test_chain() -> (tempfile::TempDir, Arc<RwLock<dugite_storage::ChainDB>>) {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::time::{BlockNo, SlotNo};
        let h = window_test_hash;
        let dir = tempfile::tempdir().unwrap();
        let mut db = dugite_storage::ChainDB::open(dir.path()).unwrap();
        let imm: Vec<Hash32> = (1..=10).map(h).collect();
        let batch: Vec<(SlotNo, &Hash32, BlockNo, &[u8], bool)> = imm
            .iter()
            .enumerate()
            .map(|(i, hh)| {
                let n = i as u64 + 1;
                (SlotNo(n), hh, BlockNo(n), b"imm".as_ref(), false)
            })
            .collect();
        db.put_blocks_batch(&batch).unwrap();
        for n in 11..=100u64 {
            db.add_block(h(n), SlotNo(n), BlockNo(n), h(n - 1), vec![0])
                .unwrap();
        }
        (dir, Arc::new(RwLock::new(db)))
    }

    /// The CSJ promoted-peer re-intersection offers the selected tip, then
    /// Haskell's `mkOffsets` points over the k window, then the immutable tip.
    /// The expected offsets are built from the quoted formula
    /// (`[0] ++ takeWhile (< l) [fib n | n <- [2 ..]] ++ [l]`, ouroboros-consensus
    /// 5.4.0.1 `MiniProtocol/ChainSync/Client.hs` L2045-2049), not from
    /// `mk_offsets`.
    #[tokio::test]
    async fn csj_reintersect_offers_the_mkoffsets_window() {
        use dugite_network::{Direction, MuxChannel};
        type Bytes = tokio_util::bytes::Bytes;
        let (_dir, chain_db) = window_test_chain();
        let h = window_test_hash;
        let (egress_tx, mut egress_rx) = tokio::sync::mpsc::channel::<(u16, Direction, Bytes)>(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel::<Bytes>(8);
        ingress_tx
            .try_send(Bytes::from(cs_encode(
                &ChainSyncMessage::MsgIntersectFound {
                    point: CodecPoint::Specific(60, *h(60).as_bytes()),
                    tip_slot: 120,
                    tip_hash: [9; 32],
                    tip_block_number: 120,
                },
            )))
            .unwrap();
        let mut channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65_536,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let peer_state = crate::genesis_peer_state::PeerStateRegistry::new()
            .register(test_addr(), crate::genesis_peer_state::FragAnchor::Origin);
        let found =
            reintersect_promoted_peer(&mut channel, test_addr(), &chain_db, &peer_state, 40, false)
                .await
                .unwrap();
        assert_eq!(found, Some(CodecPoint::Specific(60, *h(60).as_bytes())));

        let (_, _, frame) = egress_rx.recv().await.unwrap();
        let ChainSyncMessage::MsgFindIntersect(offered) = cs_decode(&frame).unwrap() else {
            panic!("expected MsgFindIntersect");
        };
        // 90 volatile blocks (> k = 40), so l = 40.
        let l = 40u64;
        let mut fibs = vec![0u64, 1];
        while *fibs.last().unwrap() < l {
            let n = fibs.len();
            fibs.push(fibs[n - 1] + fibs[n - 2]);
        }
        let mut offsets = vec![0u64];
        offsets.extend(fibs.iter().skip(2).copied().take_while(|f| *f < l));
        offsets.push(l);
        let mut expected: Vec<CodecPoint> = offsets
            .iter()
            .map(|o| CodecPoint::Specific(100 - o, *h(100 - o).as_bytes()))
            .collect();
        expected.push(CodecPoint::Specific(10, *h(10).as_bytes()));
        assert_eq!(offered, expected);
    }

    /// A promoted peer that shares no block within k of our tip any more is
    /// Haskell's `NoMoreIntersection`, not a failure: it answers
    /// `MsgIntersectNotFound`, or finds the immutable tip, which dugite offers
    /// too, below the window. While our ledger recovers, one that has blocks we
    /// do not is followed from there.
    #[tokio::test]
    async fn csj_reintersect_ends_without_an_intersection_within_k() {
        let (_dir, chain_db) = window_test_chain();
        let ours = *window_test_hash(30).as_bytes();
        let immutable = CodecPoint::Specific(10, *window_test_hash(10).as_bytes());
        let found = |tip_hash| ChainSyncMessage::MsgIntersectFound {
            point: immutable.clone(),
            tip_slot: 120,
            tip_hash,
            tip_block_number: 120,
        };
        let not_found = ChainSyncMessage::MsgIntersectNotFound {
            tip_slot: 120,
            tip_hash: [9; 32],
            tip_block_number: 120,
        };
        for (reply, recovering, expected) in [
            (not_found, false, None),
            (found([9; 32]), false, None),
            (found(ours), true, None),
            (found([9; 32]), true, Some(immutable.clone())),
        ] {
            let (mut channel, _egress) = preload_chainsync_channel_with_egress(vec![enc(&reply)]);
            let peer_state = crate::genesis_peer_state::PeerStateRegistry::new()
                .register(test_addr(), crate::genesis_peer_state::FragAnchor::Origin);
            let point = reintersect_promoted_peer(
                &mut channel,
                test_addr(),
                &chain_db,
                &peer_state,
                40,
                recovering,
            )
            .await
            .expect("the peer did not fail");
            assert_eq!(point, expected, "{reply:?} {recovering}");
        }
    }

    /// A channel to a server that never answers: what we send, and the sender that
    /// keeps the channel open.
    #[allow(clippy::type_complexity)]
    fn silent_server() -> (
        dugite_network::MuxChannel,
        tokio::sync::mpsc::Receiver<(u16, dugite_network::Direction, tokio_util::bytes::Bytes)>,
        tokio::sync::mpsc::Sender<tokio_util::bytes::Bytes>,
    ) {
        let (egress_tx, egress_rx) = tokio::sync::mpsc::channel(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel(8);
        let channel = dugite_network::MuxChannel::new(
            2,
            dugite_network::Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65_536,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }

    /// `StIntersect` has the limit `shortWait`, 10 s (cardano-diffusion 1.4.1.0
    /// `ChainSync/Codec/TimeLimits.hs`), wherever we send `MsgFindIntersect`. A
    /// silent server has failed then.
    #[tokio::test(start_paused = true)]
    async fn a_silent_server_has_ten_seconds_to_answer_find_intersect() {
        use crate::genesis_peer_state::{CandidateFragment, FragAnchor, PeerStateRegistry};
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
        let peer_state = PeerStateRegistry::new().register(test_addr(), FragAnchor::Origin);
        let timed = |start: tokio::time::Instant, failed: bool, what: &str| {
            assert!(failed, "{what}: a failure");
            let took = start.elapsed();
            assert!(
                took >= LIMIT && took < LIMIT + std::time::Duration::from_millis(100),
                "{what}: {took:?}"
            );
        };
        let hour = std::time::Duration::from_secs(3600);

        // The client's own intersection, also after residue of an earlier run.
        for residue in [false, true] {
            let (mut channel, _sent, server) = silent_server();
            if residue {
                let msg = enc(&ChainSyncMessage::MsgAwaitReply);
                server.send(msg.into()).await.unwrap();
            }
            let metrics = crate::metrics::NodeMetrics::new();
            let start = tokio::time::Instant::now();
            let read = read_intersect_reply_with_tip(&mut channel, test_addr(), 8, &metrics);
            let result = tokio::time::timeout(hour, read).await.expect("a limit");
            timed(start, result.is_err(), "the client");
        }

        // A jump.
        let csj = crate::csj::CsjRegistry::new(true, 100);
        let origin = crate::genesis_peer_state::WithOrigin::Origin;
        let dynamo: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        csj.register(dynamo, false, origin);
        csj.update_jump_info(
            &dynamo,
            CandidateFragment::new(FragAnchor::Point(50, [5; 32])),
        );
        let notify = csj.register(test_addr(), false, origin);
        let (mut channel, _sent, _server) = silent_server();
        let stop = CancellationToken::new();
        let start = tokio::time::Instant::now();
        let jump = run_csj_jumper_loop(
            &mut channel,
            test_addr(),
            &csj,
            &notify,
            &peer_state,
            21_600,
            &stop,
        );
        let result = tokio::time::timeout(hour, jump).await.expect("a limit");
        timed(start, result.is_err(), "a jump");

        // A promoted jumper.
        let (_dir, chain_db) = window_test_chain();
        let (mut channel, _sent, _server) = silent_server();
        let start = tokio::time::Instant::now();
        let again =
            reintersect_promoted_peer(&mut channel, test_addr(), &chain_db, &peer_state, 40, false);
        let result = tokio::time::timeout(hour, again).await.expect("a limit");
        timed(start, result.is_err(), "a promoted jumper");
    }

    /// Asked to stop while its jump is unanswered, a jumper collects the answer:
    /// `MsgDone` may not be sent before. Asked before that, it does not jump.
    #[tokio::test(start_paused = true)]
    async fn a_jumper_asked_to_stop_collects_the_answer_to_its_jump() {
        use crate::genesis_peer_state::{CandidateFragment, FragAnchor, PeerStateRegistry};
        use dugite_network::{Direction, MuxChannel};
        let csj = crate::csj::CsjRegistry::new(true, 100);
        let origin = crate::genesis_peer_state::WithOrigin::Origin;
        let dynamo: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        csj.register(dynamo, false, origin);
        csj.update_jump_info(
            &dynamo,
            CandidateFragment::new(FragAnchor::Point(50, [5; 32])),
        );
        let notify = csj.register(test_addr(), false, origin);
        let peer_state = PeerStateRegistry::new().register(test_addr(), FragAnchor::Origin);
        let (egress_tx, mut egress_rx) = tokio::sync::mpsc::channel(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel(8);
        let mut channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65_536,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let stop = CancellationToken::new();
        let answered = std::sync::atomic::AtomicBool::new(false);
        let server = async {
            let _find = egress_rx.recv().await.expect("the jump");
            stop.cancel();
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            answered.store(true, std::sync::atomic::Ordering::SeqCst);
            ingress_tx
                .send(tokio_util::bytes::Bytes::from(enc(
                    &ChainSyncMessage::MsgIntersectNotFound {
                        tip_slot: 40,
                        tip_hash: [4; 32],
                        tip_block_number: 40,
                    },
                )))
                .await
                .unwrap();
        };
        let client = run_csj_jumper_loop(
            &mut channel,
            test_addr(),
            &csj,
            &notify,
            &peer_state,
            21_600,
            &stop,
        );
        let (exit, ()) = tokio::join!(client, server);
        assert_eq!(exit.unwrap(), JumperExit::Done);
        assert!(answered.load(std::sync::atomic::Ordering::SeqCst));
        assert!(egress_rx.try_recv().is_err(), "no further jump");
    }

    fn enc(msg: &ChainSyncMessage) -> Vec<u8> {
        cs_encode(msg)
    }

    fn stale_roll_forward() -> Vec<u8> {
        enc(&ChainSyncMessage::MsgRollForward {
            // `[6, #6.24(h'00')]`: a well-formed HFC header envelope; the content is irrelevant
            // (the response is discarded), but the N2N codec checks the envelope.
            header: vec![0x82, 0x06, 0xd8, 0x18, 0x41, 0x00],
            tip_slot: 9,
            tip_hash: [1u8; 32],
            tip_block_number: 9,
        })
    }

    // ─── #910 — pipeline depth is bounded by the known gap ─────────────────

    /// The pipeline may never run deeper than the peer's known block backlog.
    ///
    /// This is what makes drain-before-`MsgDone` terminate: at the tip
    /// (`gap == 0`) exactly one request is outstanding, so a demotion drains in
    /// one message instead of waiting for 200-300 blocks to be minted.
    #[test]
    fn pipeline_target_depth_is_gap_bounded_with_a_floor_of_one() {
        // At tip: Haskell's `Request` case — one non-pipelined request.
        assert_eq!(pipeline_target_depth(0, 300), 1);
        // Small backlog: pipeline exactly the backlog, not the high mark.
        assert_eq!(pipeline_target_depth(1, 300), 1);
        assert_eq!(pipeline_target_depth(7, 300), 7);
        assert_eq!(pipeline_target_depth(299, 300), 299);
        // Bulk sync: clamped at the high mark, so throughput is unchanged.
        assert_eq!(pipeline_target_depth(300, 300), 300);
        assert_eq!(pipeline_target_depth(5_000_000, 300), 300);
        // Operator-lowered depth is still honoured.
        assert_eq!(pipeline_target_depth(5_000_000, 32), 32);
    }

    // ─── #910 — drain to zero, then MsgDone ────────────────────────────────

    fn roll_forward_frame() -> Vec<u8> {
        stale_roll_forward()
    }

    /// Like `preload_chainsync_channel` but keeps the egress receiver alive so
    /// the test can assert what the drain actually put on the wire.
    #[allow(clippy::type_complexity)]
    fn preload_chainsync_channel_with_egress(
        frames: Vec<Vec<u8>>,
    ) -> (
        dugite_network::MuxChannel,
        tokio::sync::mpsc::Receiver<(u16, dugite_network::Direction, tokio_util::bytes::Bytes)>,
    ) {
        use dugite_network::{Direction, MuxChannel};
        type Bytes = tokio_util::bytes::Bytes;
        let (egress_tx, egress_rx) = tokio::sync::mpsc::channel::<(u16, Direction, Bytes)>(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel::<Bytes>(64);
        for f in frames {
            ingress_tx
                .try_send(Bytes::from(f))
                .expect("preload ingress");
        }
        drop(ingress_tx);
        let ch = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65_536,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (ch, egress_rx)
    }

    /// Assert that the only thing the drain wrote was a single `MsgDone`.
    fn assert_sent_only_msg_done(
        egress_rx: &mut tokio::sync::mpsc::Receiver<(
            u16,
            dugite_network::Direction,
            tokio_util::bytes::Bytes,
        )>,
    ) {
        let (_, _, frame) = egress_rx.try_recv().expect("drain must send MsgDone");
        assert!(
            matches!(cs_decode(&frame), Ok(ChainSyncMessage::MsgDone)),
            "drain must terminate the instance with MsgDone"
        );
        assert!(
            egress_rx.try_recv().is_err(),
            "the drain must not send anything else (no MsgRequestNext refills)"
        );
    }

    /// The drain consumes exactly `outstanding` depth-consuming responses and
    /// then sends `MsgDone` — Haskell's `drainThePipe` followed by the
    /// depth-`Z`-only `SendMsgDone`.
    #[tokio::test]
    async fn drain_consumes_outstanding_then_sends_done() {
        let (mut ch, mut egress) = preload_chainsync_channel_with_egress(vec![
            roll_forward_frame(),
            roll_forward_frame(),
            roll_forward_frame(),
        ]);
        let discarded = drain_pipeline_and_terminate(&mut ch, test_addr(), 3, None)
            .await
            .expect("drain must succeed when every response is available");
        assert_eq!(discarded, 3);
        assert_sent_only_msg_done(&mut egress);
    }

    /// `MsgAwaitReply` does NOT consume a pipelined request — the server still
    /// owes the eventual roll — so the drain must keep reading past it. This is
    /// the accounting the main loop uses, and getting it wrong is what made the
    /// old residue bound (`DUGITE_PIPELINE_DEPTH + 16`) undersized: near the tip
    /// one request can yield two frames.
    #[tokio::test]
    async fn drain_does_not_count_await_reply_against_the_pipeline_depth() {
        let (mut ch, mut egress) = preload_chainsync_channel_with_egress(vec![
            enc(&ChainSyncMessage::MsgAwaitReply),
            roll_forward_frame(),
        ]);
        let discarded = drain_pipeline_and_terminate(&mut ch, test_addr(), 1, None)
            .await
            .expect("AwaitReply then the roll must satisfy one outstanding request");
        assert_eq!(discarded, 2, "both frames are discarded");
        assert_sent_only_msg_done(&mut egress);
    }

    /// The server may not end the protocol: `MsgDone` is the client's. Haskell's
    /// codec does not decode it in `StNext`.
    #[tokio::test]
    async fn drain_rejects_a_done_from_the_server() {
        let mut ch = preload_chainsync_channel(vec![enc(&ChainSyncMessage::MsgDone)]);
        let err = drain_pipeline_and_terminate(&mut ch, test_addr(), 5, None)
            .await
            .expect_err("MsgDone has client agency");
        assert!(err.to_string().contains("unexpected message"));
    }

    /// Run a drain of `outstanding` against a server that sends `frames`, each
    /// after its wait. Returns when the drain ended and whether it succeeded.
    async fn drain_from(
        outstanding: usize,
        awaiting_since: Option<tokio::time::Instant>,
        frames: Vec<(u64, Vec<u8>)>,
    ) -> (std::time::Duration, bool) {
        use dugite_network::{Direction, MuxChannel};
        let (egress_tx, _egress_rx) = tokio::sync::mpsc::channel(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel(8);
        let mut ch = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65_536,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let server = async {
            for (after, frame) in frames {
                tokio::time::sleep(std::time::Duration::from_secs(after)).await;
                let _ = ingress_tx.send(tokio_util::bytes::Bytes::from(frame)).await;
            }
            std::future::pending::<()>().await;
        };
        let start = tokio::time::Instant::now();
        tokio::select! {
            r = drain_pipeline_and_terminate(&mut ch, test_addr(), outstanding, awaiting_since) => {
                (start.elapsed(), r.is_ok())
            }
            _ = server => unreachable!(),
        }
    }

    /// `terminateAfterDrain` runs under the time limits of `StNext`: 10 s for
    /// each reply, and 601-911 s after `MsgAwaitReply`. A silent server does not
    /// hold its hot place longer.
    #[tokio::test(start_paused = true)]
    async fn drain_holds_the_server_to_the_time_limits_of_the_protocol() {
        let await_reply = || enc(&ChainSyncMessage::MsgAwaitReply);
        let secs = |d: std::time::Duration| d.as_secs();
        // Silent from the start, and after a reply.
        let (took, ok) = drain_from(3, None, vec![]).await;
        assert!(!ok && secs(took) == 10, "{took:?}");
        let (took, ok) = drain_from(3, None, vec![(9, roll_forward_frame())]).await;
        assert!(!ok && secs(took) == 19, "{took:?}");
        // Each reply has its own 10 s.
        let replies = vec![(9, roll_forward_frame()), (9, roll_forward_frame())];
        let (took, ok) = drain_from(2, None, replies).await;
        assert!(ok && secs(took) == 18, "{took:?}");
        // At its tip it has until its next block.
        let block = vec![(1, await_reply()), (590, roll_forward_frame())];
        let (took, ok) = drain_from(1, None, block).await;
        assert!(ok && secs(took) == 591, "{took:?}");
        let (took, ok) = drain_from(1, None, vec![(0, await_reply())]).await;
        assert!(!ok && (601..=911).contains(&secs(took)), "{took:?}");
        // It cannot start that wait again.
        let twice = vec![(1, await_reply()), (500, await_reply())];
        let (took, ok) = drain_from(1, None, twice).await;
        assert!(!ok && secs(took) == 501, "{took:?}");
        // It said so before the drain: the time since then counts.
        let since = tokio::time::Instant::now();
        tokio::time::sleep(std::time::Duration::from_secs(500)).await;
        let (took, ok) = drain_from(1, Some(since), vec![]).await;
        assert!(!ok && (101..=411).contains(&secs(took)), "{took:?}");
        let (took, ok) = drain_from(1, Some(since), vec![]).await;
        assert!(!ok && (10..=411).contains(&secs(took)), "{took:?}");
        // A second request after the block starts at 10 s.
        let since = tokio::time::Instant::now();
        let (took, ok) = drain_from(2, Some(since), vec![(20, roll_forward_frame())]).await;
        assert!(!ok && secs(took) == 30, "{took:?}");
    }

    /// Nothing outstanding → straight to `MsgDone`, no reads at all. (The
    /// channel is empty and closed; a drain that tried to read would error.)
    #[tokio::test]
    async fn drain_with_empty_pipeline_sends_done_immediately() {
        let (mut ch, mut egress) = preload_chainsync_channel_with_egress(vec![]);
        let discarded = drain_pipeline_and_terminate(&mut ch, test_addr(), 0, None)
            .await
            .expect("an already-empty pipeline drains trivially");
        assert_eq!(discarded, 0);
        assert_sent_only_msg_done(&mut egress);
    }

    /// A drain that cannot complete must FAIL rather than silently leaving
    /// residue behind — that failure is what makes `demote_to_warm` escalate to
    /// a TCP close instead of reusing the mux.
    #[tokio::test]
    async fn drain_fails_when_responses_are_missing() {
        // One response available, two outstanding: the channel then closes.
        let mut ch = preload_chainsync_channel(vec![roll_forward_frame()]);
        let err = drain_pipeline_and_terminate(&mut ch, test_addr(), 2, None)
            .await
            .expect_err("an incomplete drain must not report success");
        let msg = err.to_string();
        assert!(
            msg.contains("drain"),
            "error must identify the drain, got: {msg}"
        );
    }

    /// A wire-state violation during the drain is still a violation.
    #[tokio::test]
    async fn drain_rejects_a_client_agency_message() {
        let mut ch = preload_chainsync_channel(vec![enc(&ChainSyncMessage::MsgRequestNext)]);
        let err = drain_pipeline_and_terminate(&mut ch, test_addr(), 1, None)
            .await
            .expect_err("MsgRequestNext has client agency and is never a response");
        assert!(err.to_string().contains("unexpected message"));
    }

    // ─── #908(b) — NotFound is the same verdict as an Origin intersection ───

    /// `MsgIntersectNotFound` for every point (the deepest retry set always ends
    /// in `Origin`) means the peer can only serve us from genesis — exactly what
    /// an `Origin` intersection means. Pre-#908 the `None` case fell through to
    /// "syncing from Origin", so the ForkTooDeep verdict was only reached if the
    /// peer went on to deliver a genesis-region header; in the observed preprod
    /// flap it hung up first, no failure was ever classified, and the governor
    /// re-promoted it 2-6 s later, indefinitely.
    #[test]
    fn intersection_none_is_treated_like_origin() {
        assert!(
            intersection_is_genesis_only(None),
            "IntersectNotFound for every offered point == genesis-only"
        );
        assert!(intersection_is_genesis_only(Some(&CodecPoint::Origin)));
        assert!(
            !intersection_is_genesis_only(Some(&CodecPoint::Specific(42, [3u8; 32]))),
            "a real intersection is usable"
        );
    }

    /// THE BUG REPRO: a stale `MsgRollForward` (prior-session residue on a
    /// reused mux) is discarded, then the real `MsgIntersectFound` is returned.
    /// Pre-fix this hit the `unexpected response` error and tore the peer down.
    #[tokio::test]
    async fn read_intersect_reply_discards_one_stale_rollforward_then_found() {
        let found = enc(&ChainSyncMessage::MsgIntersectFound {
            point: CodecPoint::Origin,
            tip_slot: 10,
            tip_hash: [2u8; 32],
            tip_block_number: 10,
        });
        let mut ch = preload_chainsync_channel(vec![stale_roll_forward(), found]);
        let res = read_intersect_reply(
            &mut ch,
            test_addr(),
            16,
            &crate::metrics::NodeMetrics::new(),
        )
        .await;
        assert!(
            matches!(res, Ok(Some(_))),
            "stale RollForward must be discarded then IntersectFound returned, got {res:?}"
        );
    }

    /// The intersection reply records the peer's advertised tip in
    /// `max_peer_tip_slot` (the `dugite_max_peer_tip_slot` gauge, display
    /// only: no forging or "at tip" decision reads it).
    #[tokio::test]
    async fn read_intersect_reply_seeds_peer_tip_from_intersection() {
        let metrics = crate::metrics::NodeMetrics::new();
        assert_eq!(
            metrics.max_advertised_peer_tip_untrusted(),
            0,
            "precondition: no peer tip yet"
        );

        let found = enc(&ChainSyncMessage::MsgIntersectFound {
            point: CodecPoint::Origin,
            tip_slot: 65,
            tip_hash: [7u8; 32],
            tip_block_number: 28,
        });
        let mut ch = preload_chainsync_channel(vec![found]);
        let res = read_intersect_reply(&mut ch, test_addr(), 16, &metrics).await;
        assert!(
            matches!(res, Ok(Some(_))),
            "expected IntersectFound, got {res:?}"
        );
        assert_eq!(
            metrics.max_advertised_peer_tip_untrusted(),
            65,
            "IntersectFound.tip_slot must seed max_peer_tip_slot"
        );

        // IntersectNotFound also carries the peer's tip — record it too, and
        // keep the monotonic max.
        let not_found = enc(&ChainSyncMessage::MsgIntersectNotFound {
            tip_slot: 90,
            tip_hash: [8u8; 32],
            tip_block_number: 40,
        });
        let mut ch = preload_chainsync_channel(vec![not_found]);
        assert!(matches!(
            read_intersect_reply(&mut ch, test_addr(), 16, &metrics).await,
            Ok(None)
        ));
        assert_eq!(
            metrics.max_advertised_peer_tip_untrusted(),
            90,
            "IntersectNotFound must seed it too"
        );

        // Monotonic: a lower tip must not regress the recorded max.
        let older = enc(&ChainSyncMessage::MsgIntersectFound {
            point: CodecPoint::Origin,
            tip_slot: 12,
            tip_hash: [9u8; 32],
            tip_block_number: 6,
        });
        let mut ch = preload_chainsync_channel(vec![older]);
        let _ = read_intersect_reply(&mut ch, test_addr(), 16, &metrics).await;
        assert_eq!(
            metrics.max_advertised_peer_tip_untrusted(),
            90,
            "peer tip must stay monotonic"
        );
    }

    /// Issue #904 — a block producer restarted onto a stalled chain, at the
    /// pure-gate level, now judged as Haskell judges it: by its OWN tip
    /// against the wall clock, with no peer tip.
    ///
    /// Our tip is slot 65 and nothing else forges. Inside the forecast range
    /// (`wall < 65 + 1 + 3k/f`) the node must check leadership: it is what
    /// would produce the next block. Past it, Haskell's forge loop leaves at
    /// `TraceNoLedgerView` (`NodeKernel/Forge.hs:343-351`), and so does ours;
    /// #904's own numbers (wall clock 817, 752 slots on) are past it, where
    /// `try_forge_block_at`'s `TraceNoLedgerView` step refused them before this
    /// gate changed too.
    #[test]
    fn forge_gate_does_not_wedge_when_at_a_stalled_chain_tip() {
        use crate::node::should_skip_forge_for_catch_up;
        let stability_window = 240; // ceil(3k/f) for devnet k=40 f=0.5
        let tip_slot = Some(65);

        // The devnet round's 90 s stop: well inside the range.
        assert!(!should_skip_forge_for_catch_up(
            tip_slot,
            65 + 150,
            stability_window
        ));
        // Last forecastable slot: 65 + 240 (maxFor = 65 + 1 + 240, exclusive).
        assert!(!should_skip_forge_for_catch_up(
            tip_slot,
            65 + 240,
            stability_window
        ));
        // First slot without a ledger view.
        assert!(should_skip_forge_for_catch_up(
            tip_slot,
            65 + 241,
            stability_window
        ));
        assert!(should_skip_forge_for_catch_up(
            tip_slot,
            817,
            stability_window
        ));
    }

    /// A clean connection (only the intersect reply) is byte-identical behavior.
    #[tokio::test]
    async fn read_intersect_reply_clean_found_and_not_found() {
        let found = enc(&ChainSyncMessage::MsgIntersectFound {
            point: CodecPoint::Origin,
            tip_slot: 5,
            tip_hash: [0u8; 32],
            tip_block_number: 5,
        });
        let mut ch = preload_chainsync_channel(vec![found]);
        assert!(matches!(
            read_intersect_reply(
                &mut ch,
                test_addr(),
                16,
                &crate::metrics::NodeMetrics::new()
            )
            .await,
            Ok(Some(_))
        ));

        let not_found = enc(&ChainSyncMessage::MsgIntersectNotFound {
            tip_slot: 5,
            tip_hash: [0u8; 32],
            tip_block_number: 5,
        });
        let mut ch = preload_chainsync_channel(vec![not_found]);
        assert!(matches!(
            read_intersect_reply(
                &mut ch,
                test_addr(),
                16,
                &crate::metrics::NodeMetrics::new()
            )
            .await,
            Ok(None)
        ));
    }

    /// Multiple stale next-phase variants (RollBackward + AwaitReply) discarded
    /// before the real NotFound.
    #[tokio::test]
    async fn read_intersect_reply_discards_rollback_and_awaitreply_then_not_found() {
        let rb = enc(&ChainSyncMessage::MsgRollBackward {
            point: CodecPoint::Origin,
            tip_slot: 1,
            tip_hash: [0u8; 32],
            tip_block_number: 1,
        });
        let await_reply = enc(&ChainSyncMessage::MsgAwaitReply);
        let nf = enc(&ChainSyncMessage::MsgIntersectNotFound {
            tip_slot: 2,
            tip_hash: [0u8; 32],
            tip_block_number: 2,
        });
        let mut ch = preload_chainsync_channel(vec![rb, await_reply, nf]);
        assert!(matches!(
            read_intersect_reply(
                &mut ch,
                test_addr(),
                16,
                &crate::metrics::NodeMetrics::new()
            )
            .await,
            Ok(None)
        ));
    }

    /// Beyond `max_stale_discard` (16 here) the reader fails fast (→ reconnect),
    /// not an infinite spin on a genuinely broken peer.
    #[tokio::test]
    async fn read_intersect_reply_exceeds_stale_bound_errors() {
        let frames: Vec<Vec<u8>> = (0..17).map(|_| stale_roll_forward()).collect();
        let mut ch = preload_chainsync_channel(frames);
        let res = read_intersect_reply(
            &mut ch,
            test_addr(),
            16,
            &crate::metrics::NodeMetrics::new(),
        )
        .await;
        let err = res.expect_err("17 stale frames must exceed the bound and error");
        assert!(
            format!("{err:?}").contains("giving up"),
            "expected a give-up error, got: {err:?}"
        );
    }

    /// A genuine protocol violation (client-agency/terminal message in
    /// StIntersect) errors immediately, NOT tolerated.
    #[tokio::test]
    async fn read_intersect_reply_genuine_violation_errors_immediately() {
        let mut ch = preload_chainsync_channel(vec![enc(&ChainSyncMessage::MsgDone)]);
        let res = read_intersect_reply(
            &mut ch,
            test_addr(),
            16,
            &crate::metrics::NodeMetrics::new(),
        )
        .await;
        let err = res.expect_err("MsgDone in StIntersect is a violation");
        assert!(
            format!("{err:?}").contains("unexpected response"),
            "expected the unexpected-response error, got: {err:?}"
        );
    }

    /// Verify extract_hash_from_header produces a 32-byte array.
    #[test]
    fn test_extract_hash_from_header() {
        let header = vec![0x82, 0x01, 0x02]; // arbitrary CBOR
        let hash = extract_hash_from_header(&header);
        // Should be a valid 32-byte blake2b-256 hash.
        assert_eq!(hash.len(), 32);
        // Same input should produce the same hash (deterministic).
        assert_eq!(hash, extract_hash_from_header(&header));
    }

    /// Verify extract_slot_from_wrapped_header returns None for invalid CBOR.
    #[test]
    fn test_extract_slot_invalid_cbor() {
        assert_eq!(extract_slot_from_wrapped_header(&[], 0), None);
        assert_eq!(extract_slot_from_wrapped_header(&[0x00], 0), None);
    }

    /// Verifies `should_refill_pipeline` enforces hysteresis-gated
    /// wire-level backpressure on the ChainSync pipeline.
    ///
    /// Regression test for the preprod 2026-05-10 stall: when the previous
    /// silent `drain(..)` cap on `pending_headers` removed unfetched headers
    /// to keep the buffer at 10_000, the dropped headers created permanent
    /// chain gaps that `chain_sel` could never bridge — every reconnecting
    /// peer's fragment was drained too, so no peer ever held the full
    /// sequence.  The fix replaces silent drops with refusal-to-refill at
    /// `PENDING_HEADERS_PAUSE`, with hysteresis at `PENDING_HEADERS_RESUME`
    /// preventing per-block thrashing once the throttle clears.
    #[test]
    fn test_should_refill_pipeline_hysteresis() {
        let high_mark = 300;
        let low_mark = high_mark * 2 / 3; // 200
        let mut throttled = false;

        // Fresh state, well under PAUSE, in-flight low → refill.
        assert!(should_refill_pipeline(
            false,
            100,
            low_mark,
            100,
            &mut throttled
        ));
        assert!(!throttled);

        // Pipeline still full (outstanding > low_mark) → don't refill.
        assert!(!should_refill_pipeline(
            false,
            250,
            low_mark,
            100,
            &mut throttled
        ));
        assert!(!throttled);

        // At tip → don't refill regardless of room.
        assert!(!should_refill_pipeline(
            true,
            0,
            low_mark,
            0,
            &mut throttled
        ));
        assert!(!throttled);

        // In hysteresis band, not yet throttled → still refill.
        assert!(should_refill_pipeline(
            false,
            100,
            low_mark,
            (PENDING_HEADERS_RESUME + PENDING_HEADERS_PAUSE) / 2,
            &mut throttled,
        ));
        assert!(!throttled);

        // Hits PAUSE → throttle on, no refill.
        assert!(!should_refill_pipeline(
            false,
            100,
            low_mark,
            PENDING_HEADERS_PAUSE,
            &mut throttled,
        ));
        assert!(throttled);

        // Drops back into hysteresis band → throttle stays on (sticky).
        assert!(!should_refill_pipeline(
            false,
            100,
            low_mark,
            (PENDING_HEADERS_RESUME + PENDING_HEADERS_PAUSE) / 2,
            &mut throttled,
        ));
        assert!(throttled);

        // Drops below RESUME → throttle clears, refill resumes.
        assert!(should_refill_pipeline(
            false,
            100,
            low_mark,
            PENDING_HEADERS_RESUME - 1,
            &mut throttled,
        ));
        assert!(!throttled);

        // PAUSE > RESUME (compile-time sanity — hysteresis only works
        // with strictly ordered thresholds).
        const _: () = assert!(PENDING_HEADERS_PAUSE > PENDING_HEADERS_RESUME);
    }

    /// Sanity: the helper never refills above `low_mark` even at zero
    /// pending — the pipeline gate is independent of the buffer gate.
    #[test]
    fn test_should_refill_pipeline_respects_low_mark() {
        let mut throttled = false;
        // outstanding == low_mark → refill.
        assert!(should_refill_pipeline(false, 200, 200, 0, &mut throttled));
        // outstanding > low_mark → no refill.
        assert!(!should_refill_pipeline(false, 201, 200, 0, &mut throttled));
    }

    /// Verify to_codec_point / from_codec_point round-trip.
    #[test]
    fn test_point_roundtrip() {
        let origin = Point::Origin;
        assert_eq!(from_codec_point(&to_codec_point(&origin)), origin);

        let specific = Point::Specific(
            dugite_primitives::time::SlotNo(42),
            dugite_primitives::hash::Hash32::from_bytes([0xAB; 32]),
        );
        assert_eq!(from_codec_point(&to_codec_point(&specific)), specific);
    }

    /// Regression test for the ChainSel fork-switch stall bug (2026-04-26):
    /// `prune_already_known_pending_headers` MUST keep fork headers whose
    /// hash differs from anything in the ChainDB, even when their slot is
    /// at or below the local ledger / chain tip.  The previous slot-based
    /// filter dropped them and stranded the node on the abandoned fork
    /// after a single-peer `MsgRollBackward` at the live tip.
    #[test]
    fn test_prune_keeps_fork_headers_at_or_below_applied_slot() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::time::{BlockNo, SlotNo};

        let dir = tempfile::tempdir().unwrap();
        let mut chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();

        // Populate the local chain with three blocks ending at slot 200.
        let hash = |seed: u8| {
            let mut bytes = [0u8; 32];
            bytes[31] = seed;
            Hash32::from_bytes(bytes)
        };
        let h_a = hash(1);
        let h_b = hash(2);
        let h_c = hash(3);
        chain_db
            .add_block(h_a, SlotNo(100), BlockNo(50), Hash32::ZERO, b"a".to_vec())
            .unwrap();
        chain_db
            .add_block(h_b, SlotNo(150), BlockNo(51), h_a, b"b".to_vec())
            .unwrap();
        chain_db
            .add_block(h_c, SlotNo(200), BlockNo(52), h_b, b"c".to_vec())
            .unwrap();

        // Pending headers from a peer that rolled back to slot 150 (h_b)
        // and is now extending a competing fork:
        //   - fork-N at slot 175 (NEW hash, slot < applied tip 200)
        //   - fork-N+1 at slot 220 (NEW hash, slot > applied tip)
        //   - h_b (already in chain_db) — should be dropped
        let fork_root = [0xAAu8; 32];
        let fork_child = [0xBBu8; 32];
        let mut h_b_arr = [0u8; 32];
        h_b_arr.copy_from_slice(h_b.as_ref());
        let mut headers: Vec<PendingHeader> = vec![
            PendingHeader {
                slot: 175,
                hash: fork_root,
                header_cbor: vec![0xF6],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 220,
                hash: fork_child,
                header_cbor: vec![0xF6],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 150,
                hash: h_b_arr,
                header_cbor: vec![0xF6],
                body_size: None,
                prev_hash: None,
            },
        ];

        prune_already_known_pending_headers(&mut headers, &chain_db);

        // h_b is in chain_db → dropped.  The two fork headers must remain
        // even though the first one (slot 175) is BELOW our applied tip
        // (slot 200).  This is exactly the case that broke the prior
        // `h.slot > applied_slot` filter.
        let kept_hashes: Vec<[u8; 32]> = headers.iter().map(|h| h.hash).collect();
        assert!(
            kept_hashes.contains(&fork_root),
            "fork header at slot 175 (≤ applied tip) must be retained: kept={kept_hashes:?}"
        );
        assert!(
            kept_hashes.contains(&fork_child),
            "fork header at slot 220 must be retained"
        );
        assert!(
            !kept_hashes.contains(&h_b_arr),
            "header for block already in chain_db must be dropped"
        );
        assert_eq!(headers.len(), 2);
    }

    /// Verify that extract_slot_from_wrapped_header correctly parses a
    /// Shelley+ wrapped header: [era_tag, tag24(header_bytes)].
    #[test]
    fn test_extract_slot_shelley_header() {
        use minicbor::Encoder;

        // Build a fake Shelley wrapped header:
        // Outer: array(2) [era_tag=1, tag24(inner_bytes)]
        // Inner: array(2) [array(N) [block_number=100, slot=12345, ...], signature]
        let mut inner_buf = Vec::new();
        let mut inner_enc = Encoder::new(&mut inner_buf);
        inner_enc.array(2).unwrap(); // outer: [header_body, signature]
        inner_enc.array(3).unwrap(); // header_body: [block_number, slot, prev_hash]
        inner_enc.u64(100).unwrap(); // block_number
        inner_enc.u64(12345).unwrap(); // slot
        inner_enc.bytes(&[0u8; 32]).unwrap(); // prev_hash (placeholder)
        inner_enc.bytes(&[0u8; 64]).unwrap(); // signature (placeholder)

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap(); // [era_tag, tag24(inner)]
        enc.u64(1).unwrap(); // Shelley era tag
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(&inner_buf).unwrap();

        assert_eq!(extract_slot_from_wrapped_header(&buf, 0), Some(12345));
    }

    // -----------------------------------------------------------------------
    // k-block rollback limit logic tests
    // -----------------------------------------------------------------------
    //
    // The chainsync_client_task checks:
    //   depth_slots = ledger_slot - rollback_slot
    //   if depth_slots > security_param * 2 → disconnect peer
    //
    // These tests exercise the threshold arithmetic directly so we can verify
    // the boundary conditions without spinning up a full peer connection.

    /// Compute the rollback depth in slots and compare against the threshold.
    /// Returns `true` if the rollback EXCEEDS the k-limit (should disconnect).
    fn rollback_exceeds_k_limit(ledger_slot: u64, rollback_slot: u64, security_param: u64) -> bool {
        if ledger_slot > rollback_slot {
            let depth_slots = ledger_slot - rollback_slot;
            let threshold = security_param.saturating_mul(2);
            depth_slots > threshold
        } else {
            false
        }
    }

    /// A shallow rollback (1 slot) must never trigger the limit.
    #[test]
    fn test_k_rollback_shallow_ok() {
        // Mainnet k=2160
        assert!(!rollback_exceeds_k_limit(1000, 999, 2160));
        // Preview k=432
        assert!(!rollback_exceeds_k_limit(1000, 999, 432));
    }

    /// Rollback to exactly the threshold boundary: depth == 2k (not over).
    #[test]
    fn test_k_rollback_at_boundary_ok() {
        let k: u64 = 432; // preview
        let ledger_slot = k * 2; // exactly at threshold
        let rollback_slot = 0;
        // depth = 2k, threshold = 2k → NOT > → ok
        assert!(!rollback_exceeds_k_limit(ledger_slot, rollback_slot, k));
    }

    /// Rollback one slot beyond the threshold must trigger the limit.
    #[test]
    fn test_k_rollback_one_over_limit() {
        let k: u64 = 432;
        let ledger_slot = k * 2 + 1; // one over
        let rollback_slot = 0;
        // depth = 2k+1 > threshold=2k → must disconnect
        assert!(rollback_exceeds_k_limit(ledger_slot, rollback_slot, k));
    }

    /// Rolling back to the same slot as the ledger tip is never an error.
    #[test]
    fn test_k_rollback_same_slot_ok() {
        assert!(!rollback_exceeds_k_limit(1000, 1000, 432));
    }

    /// Rolling back to a LATER slot (peer confusion / no-op) is not an error.
    #[test]
    fn test_k_rollback_ahead_of_ledger_ok() {
        // rollback_slot > ledger_slot should not trigger the limit.
        assert!(!rollback_exceeds_k_limit(1000, 2000, 432));
    }

    /// Mainnet k=2160: a 5000-slot deep rollback exceeds 2*2160=4320.
    #[test]
    fn test_k_rollback_mainnet_deep_exceeds() {
        assert!(rollback_exceeds_k_limit(10_000, 5_000, 2160));
    }

    /// Mainnet k=2160: a 4000-slot rollback is within 2*2160=4320.
    #[test]
    fn test_k_rollback_mainnet_within_limit() {
        assert!(!rollback_exceeds_k_limit(10_000, 6_001, 2160));
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #552: known_points construction for ChainSync MsgFindIntersect
    // ─────────────────────────────────────────────────────────────────────────

    use dugite_primitives::hash::Hash32 as TestHash32;
    use dugite_primitives::time::SlotNo as TestSlotNo;

    /// Helper: build a `Point::Specific` from a slot number and a single-byte
    /// hash seed (rest zero).
    fn pt(slot: u64, seed: u8) -> Point {
        let mut bytes = [0u8; 32];
        bytes[31] = seed;
        Point::Specific(TestSlotNo(slot), TestHash32::from_bytes(bytes))
    }

    /// Empty chain (everything Origin / empty) yields exactly `[Origin]`.
    #[test]
    fn known_points_empty_chain() {
        let pts = build_known_points(&KnownPointsInputs::default());
        assert_eq!(pts, vec![Point::Origin]);
    }

    /// Only the ImmutableDB tip is known (no volatile, no ledger): list is
    /// `[imm_tip, Origin]`.  This is the "fresh after Mithril import" case.
    #[test]
    fn known_points_only_immutable_tip() {
        let imm = pt(100, 1);
        let pts = build_known_points(&KnownPointsInputs {
            immutable_tip: Some(imm.clone()),
            ..Default::default()
        });
        assert_eq!(pts, vec![imm, Point::Origin]);
    }

    /// Immutable tip + ledger tip both present and distinct: both appear,
    /// ledger tip first (newest-first ordering), immutable tip after.
    #[test]
    fn known_points_immutable_and_ledger_tip_distinct() {
        let imm = pt(100, 1);
        let ledger = pt(200, 2);
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: ledger.clone(),
            immutable_tip: Some(imm.clone()),
            ..Default::default()
        });
        assert_eq!(pts, vec![ledger, imm, Point::Origin]);
    }

    /// When the immutable tip equals the ledger tip (no volatile blocks
    /// above the immutable anchor — common when the volatile DB is empty),
    /// the duplicate is collapsed.
    #[test]
    fn known_points_immutable_equals_ledger_tip() {
        let p = pt(100, 1);
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: p.clone(),
            immutable_tip: Some(p.clone()),
            ..Default::default()
        });
        assert_eq!(pts, vec![p, Point::Origin]);
    }

    /// Deep chain: immutable tip + ledger tip + several volatile points +
    /// deep historical anchors all appear in order, no duplicates, Origin
    /// last.  This is the steady-state case that issue #552 is about.
    #[test]
    fn known_points_deep_chain() {
        let imm = pt(1000, 10);
        let v0 = pt(1100, 11);
        let v1 = pt(1050, 12);
        let v2 = pt(1010, 13);
        let ledger = v0.clone();
        let deep0 = pt(900, 20);
        let deep1 = pt(800, 21);

        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: ledger.clone(),
            volatile_chain_points: vec![v0.clone(), v1.clone(), v2.clone()],
            immutable_tip: Some(imm.clone()),
            deep_historical: vec![deep0.clone(), deep1.clone()],
            chain_diverged: false,
        });

        // Newest-first: [ledger(=v0), v1, v2, imm, deep0, deep1, Origin].
        assert_eq!(pts, vec![ledger, v1, v2, imm, deep0, deep1, Point::Origin]);
    }

    /// Acceptance condition for issue #552: when the local ledger is well
    /// past origin and the immutable tip is non-Origin, the immutable tip
    /// MUST appear in the known_points list.  Without this, a peer behind
    /// our ledger tip but ahead of our immutable tip cannot intersect.
    #[test]
    fn known_points_issue_552_always_includes_immutable_tip() {
        // Volatile points clustered near ledger tip (slot 2000).
        let imm = pt(1000, 1);
        let volatile: Vec<Point> = (0..10).map(|i| pt(1990 + i as u64, 100 + i)).collect();
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: pt(2000, 200),
            volatile_chain_points: volatile,
            immutable_tip: Some(imm.clone()),
            deep_historical: vec![],
            chain_diverged: false,
        });

        assert!(
            pts.contains(&imm),
            "issue #552: immutable tip must be in known_points: {pts:?}"
        );
        assert_eq!(*pts.last().unwrap(), Point::Origin);
    }

    /// `chain_diverged = true`: volatile points must be excluded but the
    /// immutable tip and deep historical anchors must still be offered.
    #[test]
    fn known_points_chain_diverged_skips_volatile() {
        let imm = pt(1000, 1);
        let v_orphan = pt(1100, 99);
        let deep = pt(800, 20);
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: pt(950, 10),
            volatile_chain_points: vec![v_orphan.clone()],
            immutable_tip: Some(imm.clone()),
            deep_historical: vec![deep.clone()],
            chain_diverged: true,
        });

        assert!(pts.contains(&imm));
        assert!(pts.contains(&deep));
        assert!(
            !pts.contains(&v_orphan),
            "diverged volatile blocks must NOT be offered as intersection candidates: {pts:?}"
        );
        assert_eq!(*pts.last().unwrap(), Point::Origin);
    }

    /// Issue #927: when the ledger tip is BEHIND the immutable tip (crash
    /// recovery, index hole per #926, replay apply-failure), the offer must
    /// stay newest-first BY SLOT — the immutable tip must precede the stale
    /// ledger tip. With the old ledger-tip-first order every up-to-date peer
    /// intersected at the stale ledger tip, and the #699 guard then
    /// disconnected the peer's mandatory initial rollback to that exact
    /// point — an all-peer flap loop with HAA permanently lost.
    #[test]
    fn known_points_stale_ledger_tip_orders_immutable_first() {
        let imm = pt(129_476_005, 1);
        let stale_ledger = pt(129_437_577, 2);
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: stale_ledger.clone(),
            volatile_chain_points: vec![],
            immutable_tip: Some(imm.clone()),
            deep_historical: vec![],
            chain_diverged: false,
        });
        assert_eq!(pts, vec![imm, stale_ledger, Point::Origin]);
    }

    /// Issue #927 companion: in the stale-ledger state the volatile points
    /// (anchored at the immutable tip, so above it) still lead the list,
    /// followed by the immutable tip, then the stale ledger tip.
    #[test]
    fn known_points_stale_ledger_tip_keeps_volatile_first() {
        let imm = pt(1000, 1);
        let stale_ledger = pt(900, 2);
        let v0 = pt(1100, 11);
        let v1 = pt(1050, 12);
        let deep = pt(500, 20);
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: stale_ledger.clone(),
            volatile_chain_points: vec![v0.clone(), v1.clone()],
            immutable_tip: Some(imm.clone()),
            deep_historical: vec![deep.clone()],
            chain_diverged: false,
        });
        assert_eq!(pts, vec![v0, v1, imm, stale_ledger, deep, Point::Origin]);
    }

    /// #927 guard exemption: the initial rollback to the exact agreed
    /// intersection at-or-above the ledger tip is exempt; everything else
    /// keeps the #699 disconnect.
    #[test]
    fn exempt_initial_agreed_rollback_scoping() {
        let h1 = [1u8; 32];
        let h2 = [2u8; 32];
        let agreed = Some((900, h1));

        // The #927 wedge shape: initial rollback to the agreed intersection
        // (our stale ledger tip at slot 900, ledger_tip_slot == 900).
        assert!(is_exempt_initial_agreed_rollback(
            true,
            900,
            Some(h1),
            agreed,
            900
        ));

        // Mid-stream rollback to the same point: NOT exempt (#699 authority).
        assert!(!is_exempt_initial_agreed_rollback(
            false,
            900,
            Some(h1),
            agreed,
            900
        ));

        // Initial rollback to a DIFFERENT point than agreed (lying server):
        // not exempt — slot mismatch and hash mismatch each guard alone.
        assert!(!is_exempt_initial_agreed_rollback(
            true,
            899,
            Some(h1),
            agreed,
            800
        ));
        assert!(!is_exempt_initial_agreed_rollback(
            true,
            900,
            Some(h2),
            agreed,
            800
        ));

        // Agreed intersection BELOW the ledger tip (#699 divergent-peer
        // stall shape — deep-historical anchor): not exempt.
        assert!(!is_exempt_initial_agreed_rollback(
            true,
            500,
            Some(h1),
            Some((500, h1)),
            900
        ));

        // Origin rollback / no agreed intersection: never exempt.
        assert!(!is_exempt_initial_agreed_rollback(true, 0, None, agreed, 0));
        assert!(!is_exempt_initial_agreed_rollback(
            true,
            900,
            Some(h1),
            None,
            900
        ));
    }

    /// Duplicates across inputs are dropped (first occurrence wins).
    #[test]
    fn known_points_drops_duplicates() {
        let p1 = pt(100, 1);
        let p2 = pt(200, 2);
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: p2.clone(),
            volatile_chain_points: vec![p1.clone(), p2.clone(), p1.clone()],
            immutable_tip: Some(p1.clone()),
            deep_historical: vec![p1.clone(), p2.clone()],
            chain_diverged: false,
        });

        // Each non-Origin point appears at most once.
        let p1_count = pts.iter().filter(|p| **p == p1).count();
        let p2_count = pts.iter().filter(|p| **p == p2).count();
        assert_eq!(p1_count, 1, "p1 deduped: {pts:?}");
        assert_eq!(p2_count, 1, "p2 deduped: {pts:?}");
        // Origin appears exactly once at the end.
        assert_eq!(
            pts.iter().filter(|p| **p == Point::Origin).count(),
            1,
            "Origin appears exactly once: {pts:?}"
        );
        assert_eq!(*pts.last().unwrap(), Point::Origin);
    }

    /// `Point::Origin` passed in any of the input fields is filtered out (we
    /// don't want to offer Origin twice).
    #[test]
    fn known_points_filters_explicit_origin_inputs() {
        let p = pt(100, 1);
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: Point::Origin,
            volatile_chain_points: vec![Point::Origin, p.clone(), Point::Origin],
            immutable_tip: Some(Point::Origin),
            deep_historical: vec![Point::Origin],
            chain_diverged: false,
        });
        // Only `p` and the final Origin should remain.
        assert_eq!(pts, vec![p, Point::Origin]);
    }

    /// The point list is bounded — pathologically large inputs are
    /// truncated to `MAX_KNOWN_POINTS` (last slot reserved for Origin).
    #[test]
    fn known_points_bounded_by_max_known_points() {
        // Build many distinct points.
        let huge: Vec<Point> = (0..200u64).map(|i| pt(i, (i % 250) as u8 + 1)).collect();
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: pt(999, 250),
            volatile_chain_points: huge,
            immutable_tip: Some(pt(500, 251)),
            deep_historical: vec![],
            chain_diverged: false,
        });
        assert!(
            pts.len() <= MAX_KNOWN_POINTS,
            "expected <= {} points, got {}: {:?}",
            MAX_KNOWN_POINTS,
            pts.len(),
            pts
        );
        assert_eq!(*pts.last().unwrap(), Point::Origin);
    }

    /// Integration test for issue #552 acceptance criterion: build a real
    /// `ChainDB` whose state mirrors "synced to current preview tip" — many
    /// volatile blocks above an immutable anchor — and verify that the
    /// known_points list we would offer in `MsgFindIntersect` includes the
    /// ImmutableDB tip.
    ///
    /// Before the fix, the "ledger leads" branch built `[ledger_tip,
    /// last 10 volatile points, Origin]`, omitting the immutable tip.  A peer
    /// whose chain was behind us by more than ~10 volatile blocks would have
    /// zero overlap with that list and the intersection would collapse to
    /// Origin.  After the fix, the immutable tip is *always* included.
    #[test]
    fn known_points_integration_peer_behind_local_tip() {
        use dugite_primitives::hash::Hash32 as PH;
        use dugite_primitives::time::{BlockNo, SlotNo};

        let dir = tempfile::tempdir().unwrap();
        let mut chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();

        // Helper for generating distinct test block hashes.
        let make_hash = |seed: u8| {
            let mut bytes = [0u8; 32];
            bytes[31] = seed;
            PH::from_bytes(bytes)
        };

        // Stage 1: lay down an immutable anchor at slot 100 (block 1).
        let imm_hash = make_hash(1);
        chain_db
            .put_blocks_batch(&[(SlotNo(100), &imm_hash, BlockNo(1), b"imm".as_ref(), false)])
            .unwrap();

        // Stage 2: extend with 15 volatile blocks (slots 200..3200, blocks
        // 2..16) — peer is behind us, so none of these will match its chain.
        let mut prev = imm_hash;
        for i in 0..15u8 {
            let h = make_hash(10 + i);
            let slot = SlotNo(200 + (i as u64) * 200);
            chain_db
                .add_block(h, slot, BlockNo(2 + i as u64), prev, vec![i])
                .unwrap();
            prev = h;
        }
        let ledger_tip_hash = prev;
        let ledger_tip = Point::Specific(SlotNo(200 + 14 * 200), ledger_tip_hash);

        // Snapshot the same fields chainsync_client_task uses.
        let volatile_chain_points = dugite_storage::chain_db::select_intersection_points(
            &chain_db.intersection_window(2160),
            2160,
        );
        let immutable_tip = chain_db.get_immutable_tip_point();
        assert!(
            immutable_tip.is_some(),
            "test setup: ChainDB should have an immutable tip"
        );

        let deep_historical: Vec<Point> = chain_db
            .get_immutable_historical_points(DEEP_HISTORICAL_DEPTH)
            .into_iter()
            .map(|(slot, h)| Point::Specific(SlotNo(slot), h))
            .collect();

        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: ledger_tip.clone(),
            volatile_chain_points,
            immutable_tip: immutable_tip.clone(),
            deep_historical,
            chain_diverged: false,
        });

        // ─── Issue #552 acceptance: immutable tip MUST be present. ────────
        let imm_pt = immutable_tip.unwrap();
        assert!(
            pts.contains(&imm_pt),
            "issue #552: immutable tip {imm_pt:?} must be offered in known_points: {pts:?}"
        );

        // ─── Defense-in-depth checks for the rest of the list shape. ──────
        // Ledger tip is offered (any peer at our tip can intersect).
        assert!(
            pts.contains(&ledger_tip),
            "ledger tip {ledger_tip:?} must be offered: {pts:?}"
        );
        // Origin is the final fallback (so even a peer with no overlap can
        // sync from genesis).
        assert_eq!(*pts.last().unwrap(), Point::Origin);
        // Bounded length (sanity).
        assert!(pts.len() <= MAX_KNOWN_POINTS);

        // ─── Simulate "peer is k blocks behind us": construct a candidate
        //     point that matches the immutable anchor (which the peer DOES
        //     know about) and verify the peer's MsgIntersectFound would
        //     succeed against our offered list.
        // This is the actual recovery path: peer's MsgFindIntersect response
        // anchors at our immutable tip, RollForward stream resumes from
        // there, tip-age stops growing.
        let peer_known_hashes: std::collections::HashSet<&PH> =
            std::iter::once(&imm_hash).collect();
        let intersection: Option<&Point> = pts
            .iter()
            .find(|p| p.hash().is_some_and(|h| peer_known_hashes.contains(h)));
        assert!(
            intersection.is_some(),
            "peer behind us (only knows immutable anchor) must find intersection \
             in our offered list: {pts:?}"
        );
        assert_eq!(intersection.unwrap(), &imm_pt);
    }

    /// Ordering: the list is NEWEST-FIRST so an up-to-date peer intersects at
    /// our tip (not the immutable tip, which would force a re-stream of the
    /// whole volatile window).  `MsgFindIntersect` returns the first listed
    /// point the peer has, so the newest point (the ledger tip) must come
    /// first; the immutable tip is still present (issue #552) but lower in the
    /// list as the behind-peer fallback.
    #[test]
    fn known_points_newest_first_ledger_tip_leads_immutable_present() {
        let imm = pt(1000, 10);
        let ledger = pt(2000, 20);
        let pts = build_known_points(&KnownPointsInputs {
            ledger_tip: ledger.clone(),
            volatile_chain_points: vec![pt(1990, 30), pt(1980, 31)],
            immutable_tip: Some(imm.clone()),
            deep_historical: vec![pt(900, 40)],
            chain_diverged: false,
        });
        // First non-Origin entry is our newest point (the ledger tip).
        assert_eq!(
            pts[0], ledger,
            "ledger tip must lead (newest-first): {pts:?}"
        );
        // Immutable tip is still offered (issue #552) — just not first.
        assert!(
            pts.contains(&imm),
            "imm tip must still be present (#552): {pts:?}"
        );
        let ledger_idx = pts.iter().position(|p| p == &ledger).unwrap();
        let imm_idx = pts.iter().position(|p| p == &imm).unwrap();
        assert!(
            ledger_idx < imm_idx,
            "ledger tip must precede immutable tip: {pts:?}"
        );
    }
}

// ─── proptest: known_points construction invariants (Issue #552) ─────────────

#[cfg(test)]
mod known_points_proptests {
    use super::*;
    use proptest::prelude::*;

    fn arb_point() -> impl Strategy<Value = Point> {
        prop_oneof![
            Just(Point::Origin),
            (1u64..1_000_000u64, any::<[u8; 32]>()).prop_map(|(s, h)| {
                Point::Specific(
                    dugite_primitives::time::SlotNo(s),
                    dugite_primitives::hash::Hash32::from_bytes(h),
                )
            }),
        ]
    }

    fn arb_opt_point() -> impl Strategy<Value = Option<Point>> {
        prop_oneof![Just(None), arb_point().prop_map(Some),]
    }

    fn arb_inputs() -> impl Strategy<Value = KnownPointsInputs> {
        (
            arb_point(),
            proptest::collection::vec(arb_point(), 0..20),
            arb_opt_point(),
            proptest::collection::vec(arb_point(), 0..20),
            any::<bool>(),
        )
            .prop_map(
                |(ledger_tip, volatile, immutable_tip, deep_historical, chain_diverged)| {
                    KnownPointsInputs {
                        ledger_tip,
                        volatile_chain_points: volatile,
                        immutable_tip,
                        deep_historical,
                        chain_diverged,
                    }
                },
            )
    }

    proptest! {
        /// Issue #552 invariant: if the immutable tip is non-Origin, the
        /// known_points list MUST contain it (regardless of any other input
        /// state — divergence, deep history, large volatile slates, etc.).
        ///
        /// This is the property that previously broke: when a peer was behind
        /// our ledger tip, the constructed list omitted the immutable tip
        /// and the intersection collapsed to Origin.
        #[test]
        fn prop_immutable_tip_always_present_when_non_origin(inp in arb_inputs()) {
            let pts = build_known_points(&inp);
            if let Some(ref imm) = inp.immutable_tip {
                if *imm != Point::Origin {
                    prop_assert!(
                        pts.contains(imm),
                        "immutable tip {imm:?} must be in known_points {pts:?}"
                    );
                }
            }
        }

        /// The list always ends in `Point::Origin` (so the peer has a final
        /// fallback to sync from genesis when nothing else matches).
        #[test]
        fn prop_origin_always_last(inp in arb_inputs()) {
            let pts = build_known_points(&inp);
            prop_assert!(!pts.is_empty());
            prop_assert_eq!(pts.last().cloned(), Some(Point::Origin));
        }

        /// `Point::Origin` appears exactly once in the output (only as the
        /// final fallback, never via any of the input slots).
        #[test]
        fn prop_origin_appears_exactly_once(inp in arb_inputs()) {
            let pts = build_known_points(&inp);
            let n = pts.iter().filter(|p| **p == Point::Origin).count();
            prop_assert_eq!(n, 1);
        }

        /// No duplicates in the output list.
        #[test]
        fn prop_no_duplicates(inp in arb_inputs()) {
            let pts = build_known_points(&inp);
            let mut sorted = pts.clone();
            sorted.sort();
            sorted.dedup();
            prop_assert_eq!(sorted.len(), pts.len(), "duplicates: {:?}", pts);
        }

        /// Length bound: never exceeds `MAX_KNOWN_POINTS`.
        #[test]
        fn prop_bounded_length(inp in arb_inputs()) {
            let pts = build_known_points(&inp);
            prop_assert!(pts.len() <= MAX_KNOWN_POINTS);
        }

        /// When `chain_diverged = true`, no volatile point appears in the
        /// output (volatile blocks may be orphan fork blocks; we MUST NOT
        /// offer them as intersection candidates).
        #[test]
        fn prop_diverged_excludes_volatile(inp in arb_inputs()) {
            if !inp.chain_diverged {
                return Ok(());
            }
            let pts = build_known_points(&inp);
            for v in &inp.volatile_chain_points {
                if *v == Point::Origin {
                    continue;
                }
                // The same point COULD also be the ledger/immutable tip; in
                // that case its presence is fine.  Only flag if it's *only*
                // present as a volatile point.
                let elsewhere = inp.immutable_tip.as_ref() == Some(v)
                    || inp.ledger_tip == *v
                    || inp.deep_historical.contains(v);
                if !elsewhere {
                    prop_assert!(
                        !pts.contains(v),
                        "diverged volatile point {v:?} leaked into output {pts:?}"
                    );
                }
            }
        }
    }
}

// ─── Additional unit tests ────────────────────────────────────────────────────

#[cfg(test)]
mod additional_sync_tests {
    use super::*;
    use crate::node::connection_lifecycle::select_headers_to_fetch;
    use dugite_primitives::block::{
        Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput,
    };
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, SlotNo};

    // ── Helper: build a minimal Block for genesis-validation tests ────────────

    fn make_block(
        era: Era,
        block_number: u64,
        slot: u64,
        header_hash: Hash32,
        prev_hash: Hash32,
    ) -> Block {
        Block {
            header: BlockHeader {
                header_hash,
                prev_hash,
                issuer_vkey: vec![],
                vrf_vkey: vec![],
                vrf_result: VrfOutput {
                    output: vec![],
                    proof: vec![],
                },
                block_number: BlockNo(block_number),
                slot: SlotNo(slot),
                epoch_nonce: Hash32::from_bytes([0u8; 32]),
                body_size: 0,
                body_hash: Hash32::from_bytes([0u8; 32]),
                operational_cert: OperationalCert {
                    hot_vkey: vec![],
                    sequence_number: 0,
                    kes_period: 0,
                    sigma: vec![],
                },
                protocol_version: ProtocolVersion { major: 9, minor: 0 },
                kes_signature: vec![],
                nonce_vrf_output: vec![],
                nonce_vrf_proof: vec![],
                header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
                prev_nonce: None,
            },
            transactions: vec![],
            era,
            raw_cbor: None,
            byron: None,
        }
    }

    // ── validate_genesis_blocks ───────────────────────────────────────────────

    /// Empty slice must always succeed regardless of configured hashes.
    #[test]
    fn validate_genesis_empty_slice_ok() {
        let expected = Hash32::from_bytes([0xAB; 32]);
        assert!(validate_genesis_blocks(&[], Some(&expected), Some(&expected)).is_ok());
        assert!(validate_genesis_blocks(&[], None, None).is_ok());
    }

    /// Non-genesis first block (block_number > 0) must skip validation and succeed.
    #[test]
    fn validate_genesis_non_genesis_block_skipped() {
        let wrong_hash = Hash32::from_bytes([0xFF; 32]);
        let block = make_block(
            Era::Byron,
            1, // block_number=1, not genesis
            0,
            Hash32::from_bytes([0xAA; 32]),
            Hash32::ZERO,
        );
        // Even if expected hash is wrong, non-genesis blocks skip validation.
        assert!(validate_genesis_blocks(&[block], Some(&wrong_hash), None).is_ok());
    }

    /// Byron EBB at block_number=0 with correct hash must pass.
    #[test]
    fn validate_genesis_byron_correct_hash_ok() {
        let hash = Hash32::from_bytes([0x11; 32]);
        let block = make_block(Era::Byron, 0, 0, hash, Hash32::ZERO);
        // The hash() method on Block returns &header.header_hash.
        // We pass the same value as the expected — must succeed.
        let result =
            validate_genesis_blocks(std::slice::from_ref(&block), Some(block.hash()), None);
        assert!(
            result.is_ok(),
            "correct Byron genesis hash must pass: {result:?}"
        );
    }

    /// Byron EBB at block_number=0 with wrong expected hash must fail.
    #[test]
    fn validate_genesis_byron_wrong_hash_fails() {
        let actual_hash = Hash32::from_bytes([0x11; 32]);
        let expected_hash = Hash32::from_bytes([0x22; 32]);
        let block = make_block(Era::Byron, 0, 0, actual_hash, Hash32::ZERO);
        let result = validate_genesis_blocks(&[block], Some(&expected_hash), None);
        assert!(
            result.is_err(),
            "mismatched Byron genesis hash must return Err"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Byron genesis block hash mismatch"),
            "error message should mention mismatch; got: {msg}"
        );
    }

    /// Byron EBB with no expected hash configured must succeed (just a warning).
    #[test]
    fn validate_genesis_byron_no_expected_hash_ok() {
        let block = make_block(
            Era::Byron,
            0,
            0,
            Hash32::from_bytes([0x11; 32]),
            Hash32::ZERO,
        );
        assert!(validate_genesis_blocks(&[block], None, None).is_ok());
    }

    /// Shelley-first chain (block_number=0, era=Shelley): correct prev_hash passes.
    #[test]
    fn validate_genesis_shelley_correct_prev_hash_ok() {
        let shelley_genesis_hash = Hash32::from_bytes([0x33; 32]);
        let block = make_block(
            Era::Shelley,
            0,
            0,
            Hash32::from_bytes([0xAA; 32]),
            shelley_genesis_hash, // prev_hash == shelley genesis hash
        );
        let result = validate_genesis_blocks(&[block], None, Some(&shelley_genesis_hash));
        assert!(
            result.is_ok(),
            "correct Shelley genesis prev_hash must pass: {result:?}"
        );
    }

    /// Shelley-first chain (block_number=0): wrong prev_hash must fail.
    #[test]
    fn validate_genesis_shelley_wrong_prev_hash_fails() {
        let shelley_genesis_hash = Hash32::from_bytes([0x33; 32]);
        let wrong_prev = Hash32::from_bytes([0x44; 32]);
        let block = make_block(
            Era::Shelley,
            0,
            0,
            Hash32::from_bytes([0xAA; 32]),
            wrong_prev, // wrong prev_hash
        );
        let result = validate_genesis_blocks(&[block], None, Some(&shelley_genesis_hash));
        assert!(
            result.is_err(),
            "mismatched Shelley genesis hash must return Err"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Shelley genesis hash mismatch"),
            "error should mention Shelley mismatch; got: {msg}"
        );
    }

    /// Shelley-first chain with no expected Shelley hash: must succeed (just a warning).
    #[test]
    fn validate_genesis_shelley_no_expected_hash_ok() {
        let block = make_block(
            Era::Shelley,
            0,
            0,
            Hash32::from_bytes([0xAA; 32]),
            Hash32::from_bytes([0x99; 32]),
        );
        assert!(validate_genesis_blocks(&[block], None, None).is_ok());
    }

    // ── unwrap_hfc_header ─────────────────────────────────────────────────────

    /// Build a minimal valid HFC-wrapped header and verify unwrapping works.
    #[test]
    fn unwrap_hfc_header_valid_returns_inner_bytes() {
        use minicbor::Encoder;
        let inner_bytes = b"fake_inner_header";
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(2).unwrap(); // era_tag=2 (Shelley)
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(inner_bytes).unwrap();

        let result = unwrap_hfc_header(&buf);
        assert_eq!(result, Some(inner_bytes.as_ref()));
    }

    /// CBOR that is NOT an array(2) returns None (not HFC format).
    #[test]
    fn unwrap_hfc_header_not_array2_returns_none() {
        use minicbor::Encoder;
        // array(3) is not HFC
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(3).unwrap();
        enc.u64(1).unwrap();
        enc.u64(2).unwrap();
        enc.u64(3).unwrap();
        assert_eq!(unwrap_hfc_header(&buf), None);
    }

    /// Empty CBOR returns None.
    #[test]
    fn unwrap_hfc_header_empty_returns_none() {
        assert_eq!(unwrap_hfc_header(&[]), None);
    }

    /// Array with wrong tag (not tag 24) returns None.
    #[test]
    fn unwrap_hfc_header_wrong_tag_returns_none() {
        use minicbor::Encoder;
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(1).unwrap(); // era_tag
        enc.tag(minicbor::data::Tag::new(6)).unwrap(); // wrong tag
        enc.bytes(b"foo").unwrap();
        assert_eq!(unwrap_hfc_header(&buf), None);
    }

    /// Build the shared eager-validation fixture: a REAL Praos header
    /// (Babbage shape == Conway shape) re-wrapped with the WIRE Conway index,
    /// plus the header's own decoded slot / pool id / VRF key hash.
    #[cfg(test)]
    pub(super) fn eager_fixture_header() -> (Vec<u8>, u64, dugite_primitives::hash::Hash28, Hash32)
    {
        let wrapped_block = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-serialization/tests/fixtures/babbage_indef_tx_bodies_block33760.cbor"
        ))
        .expect("fixture");
        let mut dec = minicbor::Decoder::new(&wrapped_block);
        dec.array().expect("outer");
        let _ = dec.u64().expect("era");
        dec.array().expect("block");
        let start = dec.position();
        dec.skip().expect("skip header");
        let header_bytes = &wrapped_block[start..dec.position()];
        let mut buf = Vec::with_capacity(header_bytes.len() + 8);
        {
            let mut enc = minicbor::Encoder::new(&mut buf);
            enc.array(2).unwrap();
            enc.u64(6).unwrap(); // WIRE Conway index
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(header_bytes).unwrap();
        }
        let hdr = dugite_serialization::decode_wire_wrapped_block_header(&buf).expect("decode");
        let pool_id = dugite_primitives::hash::blake2b_224(&hdr.issuer_vkey);
        let vrf_keyhash = dugite_primitives::hash::blake2b_256(&hdr.vrf_vkey);
        (buf, hdr.slot.0, pool_id, vrf_keyhash)
    }

    /// Root cause of the 2026-07-16 "node cannot progress" report: eager header
    /// validation applied the view's `set` snapshot to a header belonging to the
    /// NEXT epoch.
    ///
    /// Per `references/era-rules/shelley-core.md` §NEWEPOCH:
    /// `pd' = ssStakeMarkPoolDistr (esSnapshots es)` — the distribution active in
    /// epoch E+1 is the PRE-rotation `mark`, which only becomes `set` once the
    /// boundary is crossed. A pool that first gained stake in the mark snapshot is
    /// therefore absent from `set` while the ledger is still in epoch E, so every
    /// header it issued in E+1 was rejected as `UnregisteredPool` — and because an
    /// eager failure tears down the connection, EVERY honest peer serving that
    /// (valid) block was disconnected in turn. Permanent wedge.
    ///
    /// Reproduced live on preview 2026-07-25: ledger at epoch 1357 rejected the
    /// valid block at slot 117334934 (epoch 1358) from pool 0b553dde…, which is
    /// present in mark(1357) with 1.009T stake but absent from set(1356).
    #[test]
    fn eager_validate_uses_mark_snapshot_for_next_epoch_header() {
        use dugite_ledger::state::{PoolRegistration, StakeSnapshot};
        use dugite_primitives::time::EpochNo;
        use dugite_primitives::value::Lovelace;
        use std::collections::HashMap;
        use std::sync::Arc;

        let (buf, slot, pool_id, vrf_keyhash) = eager_fixture_header();

        let mut state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        // Pure-Shelley epoch arithmetic so header_epoch == slot / epoch_length.
        state.shelley_transition_epoch = 0;
        state.epoch_length = 1000;
        let header_epoch = slot / 1000;
        assert!(header_epoch >= 2, "fixture slot must be past epoch 2");
        // Ledger sits one epoch BEHIND the header — the exact catch-up window
        // in which ChainSync headers run ahead of block apply.
        state.epoch = EpochNo(header_epoch - 1);

        let reg = PoolRegistration {
            pool_id,
            vrf_keyhash,
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: Vec::new(),
            owners: Vec::new(),
            relays: Vec::new(),
            metadata_url: None,
            metadata_hash: None,
        };
        // mark = snapshot taken at the start of the view's epoch; it is the
        // distribution that governs epoch `header_epoch`. Contains our pool.
        let mut mark_stake = HashMap::new();
        mark_stake.insert(pool_id, Lovelace(1_000_000_000_000));
        let mut mark_params = HashMap::new();
        mark_params.insert(pool_id, reg);
        state.epochs.snapshots.mark = Some(StakeSnapshot {
            epoch: EpochNo(header_epoch - 1),
            pool_stake: mark_stake,
            pool_params: Arc::new(mark_params),
            ..StakeSnapshot::empty(EpochNo(header_epoch - 1))
        });
        // set = the PREVIOUS epoch's distribution. Populated (so the
        // incomplete-view guard does not fire) but WITHOUT our pool — exactly
        // the newly-active-pool case that wedged preview.
        let mut set_stake = HashMap::new();
        set_stake.insert(
            dugite_primitives::hash::Hash28::from_bytes([0xAB; 28]),
            Lovelace(500_000_000_000),
        );
        state.epochs.snapshots.set = Some(StakeSnapshot {
            epoch: EpochNo(header_epoch - 2),
            pool_stake: set_stake,
            ..StakeSnapshot::empty(EpochNo(header_epoch - 2))
        });

        let view = crate::node::ledger_view::LedgerView::from_state(&state);
        let mut consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        consensus.set_strict_verification(true);
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut counters = HashMap::new();

        let result = eager_validate_header(&peer, &buf, slot, &consensus, &view, &mut counters);

        assert!(
            !matches!(
                result,
                Err(dugite_consensus::ConsensusError::UnregisteredPool { .. })
            ),
            "next-epoch header must be resolved against the mark snapshot, not set \
             — got {result:?} (this is the preview wedge)"
        );
        assert!(
            !matches!(
                result,
                Err(dugite_consensus::ConsensusError::VrfKeyMismatch)
            ),
            "pool VRF key must come from the snapshot governing the header's epoch \
             — got {result:?}"
        );
    }

    /// A pool present in the snapshot's `pool_stake` but MISSING from its
    /// `pool_params` must SKIP eager validation, never reject.
    ///
    /// The old code substituted `Hash32::ZERO` for the missing registration,
    /// which can never equal `blake2b_256(header.vrf_vkey)` — so the header was
    /// rejected with `VrfKeyMismatch` and every peer serving it was dropped.
    /// That is the exact error in the 2026-07-16 report (slot 117417642, pool
    /// 175b7c01…, whose on-chain VRF key hashes correctly to its one and only
    /// registration). A fabricated hash must never drive a rejection.
    #[test]
    fn eager_validate_skips_when_snapshot_lacks_pool_params() {
        use dugite_ledger::state::StakeSnapshot;
        use dugite_primitives::time::EpochNo;
        use dugite_primitives::value::Lovelace;
        use std::collections::HashMap;

        let (buf, slot, pool_id, _vrf) = eager_fixture_header();

        let mut state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        state.shelley_transition_epoch = 0;
        state.epoch_length = 1000;
        let header_epoch = slot / 1000;
        state.epoch = EpochNo(header_epoch);

        // Pool HAS stake but NO registration entry in the same snapshot.
        let mut stake = HashMap::new();
        stake.insert(pool_id, Lovelace(1_000_000_000_000));
        state.epochs.snapshots.set = Some(StakeSnapshot {
            epoch: EpochNo(header_epoch - 1),
            pool_stake: stake,
            ..StakeSnapshot::empty(EpochNo(header_epoch - 1))
        });

        let view = crate::node::ledger_view::LedgerView::from_state(&state);
        let mut consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        consensus.set_strict_verification(true);
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut counters = HashMap::new();

        let result = eager_validate_header(&peer, &buf, slot, &consensus, &view, &mut counters);

        assert!(
            matches!(result, Ok(false)),
            "missing pool_params must SKIP (defer to body apply), never reject \
             on a fabricated ZERO VRF hash — got {result:?}"
        );
    }

    /// Eager validation with an INCOMPLETE view (no/empty set snapshot —
    /// genesis epochs before the first mark/set/go rotation) must SKIP
    /// (Ok(false)), never reject: rejecting partitioned the devnet relay
    /// from its BP ("block from unregistered pool" at slot 4, 2026-06-12)
    /// the moment the wire-era-gate fix made eager validation actually run
    /// for Conway headers.
    #[test]
    fn eager_validate_skips_on_missing_set_snapshot() {
        use std::collections::HashMap;
        // Real Babbage header from the block-33760 fixture; the Praos header
        // shape is identical across Babbage/Conway, so wrapping it with the
        // WIRE Conway index (6) exercises the Conway eager path with a
        // structurally valid header.
        let wrapped_block = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-serialization/tests/fixtures/babbage_indef_tx_bodies_block33760.cbor"
        ))
        .expect("fixture");
        let mut dec = minicbor::Decoder::new(&wrapped_block);
        dec.array().expect("outer");
        let _ = dec.u64().expect("era");
        dec.array().expect("block");
        let start = dec.position();
        dec.skip().expect("skip header");
        let header_bytes = &wrapped_block[start..dec.position()];
        let mut buf = Vec::with_capacity(header_bytes.len() + 8);
        {
            let mut enc = minicbor::Encoder::new(&mut buf);
            enc.array(2).unwrap();
            enc.u64(6).unwrap(); // WIRE Conway index
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(header_bytes).unwrap();
        }

        let consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        // Fresh ledger state → LedgerView with NO set snapshot.
        let state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let view = crate::node::ledger_view::LedgerView::from_state(&state);
        assert!(
            view.snapshots
                .set
                .as_ref()
                .is_none_or(|s| s.pool_stake.is_empty()),
            "test precondition: view must have no populated set snapshot"
        );
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut counters = HashMap::new();
        let result = eager_validate_header(&peer, &buf, 0, &consensus, &view, &mut counters);
        assert!(
            matches!(result, Ok(false)),
            "incomplete view must SKIP eager validation, got {result:?}"
        );
    }

    #[cfg(test)]
    const EAGER_OTHER_STAKE: u64 = 1_000_000;

    /// A view one epoch BEHIND the fixture header's epoch, whose `mark` and `set`
    /// give the header's issuer `mark_stake` and `set_stake` next to another pool
    /// holding [`EAGER_OTHER_STAKE`]. Returns the wrapped header, its slot, the
    /// view, and whether the header's REAL leader VRF value is elected at the
    /// given stake (computed with the validator's own routine).
    #[cfg(test)]
    fn eager_boundary_view(
        mark_stake: u64,
        set_stake: u64,
    ) -> (
        Vec<u8>,
        u64,
        crate::node::ledger_view::LedgerView,
        impl Fn(u64) -> bool,
    ) {
        use dugite_ledger::state::{PoolRegistration, StakeSnapshot};
        use dugite_primitives::time::EpochNo;
        use dugite_primitives::value::Lovelace;
        use std::collections::HashMap;
        use std::sync::Arc;

        let (buf, slot, pool_id, vrf_keyhash) = eager_fixture_header();
        let header = dugite_serialization::decode_wire_wrapped_block_header(&buf).expect("decode");
        assert!(!header.is_tpraos(), "the fixture is a Praos header");

        let mut state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        state.shelley_transition_epoch = 0;
        state.epoch_length = 1000;
        let header_epoch = slot / 1000;
        // The view is the previous epoch's tip: the header is the first of N+1.
        state.epoch = EpochNo(header_epoch - 1);

        let other = dugite_primitives::hash::Hash28::from_bytes([0xAB; 28]);
        let reg = |id| PoolRegistration {
            pool_id: id,
            vrf_keyhash: if id == pool_id {
                vrf_keyhash
            } else {
                Hash32::from_bytes([0xCD; 32])
            },
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: Vec::new(),
            owners: Vec::new(),
            relays: Vec::new(),
            metadata_url: None,
            metadata_hash: None,
        };
        let snapshot = |epoch: u64, stake: u64| {
            let mut pool_stake = HashMap::new();
            pool_stake.insert(pool_id, Lovelace(stake));
            pool_stake.insert(other, Lovelace(EAGER_OTHER_STAKE));
            let params: HashMap<_, _> = [(pool_id, reg(pool_id)), (other, reg(other))].into();
            StakeSnapshot {
                epoch: EpochNo(epoch),
                pool_stake,
                pool_params: Arc::new(params),
                ..StakeSnapshot::empty(EpochNo(epoch))
            }
        };
        // mark = the distribution that governs epoch `header_epoch`; set = the
        // view's own epoch.
        state.epochs.snapshots.mark = Some(snapshot(header_epoch - 1, mark_stake));
        state.epochs.snapshots.set = Some(snapshot(header_epoch - 2, set_stake));

        let view = crate::node::ledger_view::LedgerView::from_state(&state);
        let (f_num, f_den) =
            dugite_consensus::praos::OuroborosPraos::new(11).active_slot_coeff_rational;
        let output = header.vrf_result.output.clone();
        let elected_at = move |stake: u64| {
            dugite_crypto::vrf::check_leader_value_full_rational(
                &dugite_consensus::slot_leader::vrf_leader_value(&output),
                stake,
                stake + EAGER_OTHER_STAKE,
                f_num,
                f_den,
            )
        };
        (buf, slot, view, elected_at)
    }

    /// The eager ChainSync path judges the first header of epoch N+1 from the
    /// previous epoch's tip against `mark` (Haskell TICKF), and the leader-value
    /// check is fatal there: a header elected under `mark` but not `set` passes.
    /// An eager failure disconnects the peer, so this is the false-reject guard.
    #[test]
    fn eager_validate_accepts_a_first_of_epoch_header_elected_under_mark_but_not_set() {
        use std::collections::HashMap;
        let (buf, slot, view, elected_at) = eager_boundary_view(1_000_000_000_000, 1);
        assert!(
            elected_at(1_000_000_000_000),
            "precondition: elected under mark"
        );
        assert!(!elected_at(1), "precondition: not elected under set");
        let mut consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        consensus.set_strict_verification(true);
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut counters = HashMap::new();
        let result = eager_validate_header(&peer, &buf, slot, &consensus, &view, &mut counters);
        assert!(
            matches!(result, Ok(true)),
            "elected under `mark`, the header must pass eager validation: {result:?}"
        );
    }

    /// The opposite: elected under `set` but not under `mark`, the header is
    /// refused (and the peer would be disconnected), as Haskell refuses it.
    #[test]
    fn eager_validate_refuses_a_first_of_epoch_header_over_the_mark_threshold() {
        use std::collections::HashMap;
        let (buf, slot, view, elected_at) = eager_boundary_view(1, 1_000_000_000_000);
        assert!(
            elected_at(1_000_000_000_000),
            "precondition: elected under set"
        );
        assert!(!elected_at(1), "precondition: not elected under mark");
        let mut consensus = dugite_consensus::praos::OuroborosPraos::new(11);
        consensus.set_strict_verification(true);
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut counters = HashMap::new();
        let result = eager_validate_header(&peer, &buf, slot, &consensus, &view, &mut counters);
        assert!(
            matches!(&result, Err(dugite_consensus::ConsensusError::InvalidBlock(m))
                if m.contains("leader eligibility")),
            "over the `mark` threshold: {result:?}"
        );
    }

    // ── extract_header_fetch_info ────────────────────────────────────────────

    /// REAL mainnet Babbage header (lifted from the block-33760 fixture),
    /// wrapped in the N2N HFC envelope `[6, tag24(bytes(header))]` exactly as
    /// ChainSync delivers it: the declared block body size MUST be extracted.
    /// Guards the #747 exact byte-accounting path — if this returns None the
    /// range builder silently degrades to the average-based estimate that
    /// overran the mux ingress live.
    #[test]
    fn extract_body_size_from_real_babbage_wrapped_header() {
        let wrapped_block = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-serialization/tests/fixtures/babbage_indef_tx_bodies_block33760.cbor"
        ))
        .expect("fixture");
        // Fixture layout: [era_tag(6), block([header, ...])]
        let mut dec = minicbor::Decoder::new(&wrapped_block);
        dec.array().expect("outer");
        assert_eq!(dec.u64().expect("era"), 6, "fixture must be Babbage");
        dec.array().expect("block");
        let start = dec.position();
        dec.skip().expect("skip header");
        let header_bytes = &wrapped_block[start..dec.position()];

        // Re-wrap as the N2N ChainSync WIRE envelope: [5, tag24(bytes(h))].
        // The wire HFC index for Babbage is 5 (0-based, Byron combined) —
        // NOT the storage tag 6 the fixture file carries. Using the storage
        // tag here previously masked the wire/storage mis-dispatch that made
        // extraction fail for every live mainnet header.
        let mut buf = Vec::with_capacity(header_bytes.len() + 8);
        {
            let mut enc = minicbor::Encoder::new(&mut buf);
            enc.array(2).unwrap();
            enc.u64(5).unwrap();
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(header_bytes).unwrap();
        }

        let (size, prev) = extract_header_fetch_info(&buf);
        // Ground truth from manual CBOR analysis of the fixture: header_body
        // index 6 (block_body_size) = 7,531 = EXACTLY the fixture's actual
        // body bytes (8,386 total block − 855 header). An extraction that
        // returns any other value silently breaks the #747 byte accounting.
        assert_eq!(
            size,
            Some(7_531),
            "declared body size must match the fixture's actual body bytes"
        );
        assert!(
            prev.is_some(),
            "must extract prev_hash for chain-adjacency run splitting"
        );
    }

    // ── extract_hash_from_header ──────────────────────────────────────────────

    /// Hash is deterministic: same input always produces the same 32 bytes.
    #[test]
    fn extract_hash_from_header_deterministic() {
        let header = b"test_header_bytes";
        let h1 = extract_hash_from_header(header);
        let h2 = extract_hash_from_header(header);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 32);
    }

    /// Different inputs produce different hashes.
    #[test]
    fn extract_hash_from_header_distinct_inputs_distinct_outputs() {
        let h1 = extract_hash_from_header(b"input_a");
        let h2 = extract_hash_from_header(b"input_b");
        assert_ne!(h1, h2);
    }

    /// HFC-wrapped header: hash is computed from INNER bytes, not the wrapper.
    #[test]
    fn extract_hash_from_header_uses_inner_bytes_not_wrapper() {
        use minicbor::Encoder;
        let inner_bytes = b"real_inner_header_data";

        // Build HFC wrapper
        let mut wrapped = Vec::new();
        let mut enc = Encoder::new(&mut wrapped);
        enc.array(2).unwrap();
        enc.u64(3).unwrap(); // era_tag
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(inner_bytes).unwrap();

        // Hash of the wrapped form (as if unwrapping failed)
        let hash_of_wrapper = extract_hash_from_header(&wrapped);
        // Hash of the raw inner bytes (what the function should compute)
        let hash_of_inner = dugite_primitives::hash::blake2b_256(inner_bytes.as_ref());
        let mut expected = [0u8; 32];
        expected.copy_from_slice(hash_of_inner.as_ref());

        // The function should use inner bytes.
        assert_eq!(
            hash_of_wrapper, expected,
            "extract_hash_from_header must hash the INNER (unwrapped) bytes"
        );
    }

    // ── to_codec_point / from_codec_point ─────────────────────────────────────

    /// Origin round-trips through both conversion functions.
    #[test]
    fn point_roundtrip_origin() {
        let p = Point::Origin;
        assert_eq!(from_codec_point(&to_codec_point(&p)), p);
    }

    /// Specific point round-trips preserving slot and hash.
    #[test]
    fn point_roundtrip_specific_preserves_slot_and_hash() {
        let hash = Hash32::from_bytes([0xDE; 32]);
        let p = Point::Specific(SlotNo(99999), hash);
        let rt = from_codec_point(&to_codec_point(&p));
        assert_eq!(rt, p);
    }

    /// Slot=0 with non-zero hash round-trips correctly.
    #[test]
    fn point_roundtrip_slot_zero() {
        let hash = Hash32::from_bytes([0x01; 32]);
        let p = Point::Specific(SlotNo(0), hash);
        assert_eq!(from_codec_point(&to_codec_point(&p)), p);
    }

    /// to_codec_point(Origin) → CodecPoint::Origin.
    #[test]
    fn to_codec_point_origin() {
        assert!(matches!(to_codec_point(&Point::Origin), CodecPoint::Origin));
    }

    /// to_codec_point(Specific) → CodecPoint::Specific with correct (slot, hash).
    #[test]
    fn to_codec_point_specific_fields() {
        let hash = Hash32::from_bytes([0xAB; 32]);
        let p = Point::Specific(SlotNo(42), hash);
        match to_codec_point(&p) {
            CodecPoint::Specific(slot, arr) => {
                assert_eq!(slot, 42);
                assert_eq!(arr, [0xABu8; 32]);
            }
            other => panic!("expected Specific, got {other:?}"),
        }
    }

    // ── prune_already_known_pending_headers ───────────────────────────────────

    /// Empty pending list stays empty after pruning.
    #[test]
    fn prune_empty_headers_noop() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();
        let mut headers: Vec<PendingHeader> = vec![];
        prune_already_known_pending_headers(&mut headers, &chain_db);
        assert!(headers.is_empty());
    }

    /// Headers whose hashes are not in the ChainDB are all retained.
    #[test]
    fn prune_unknown_headers_all_retained() {
        let dir = tempfile::tempdir().unwrap();
        let chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();
        let headers = vec![
            PendingHeader {
                slot: 10,
                hash: [0x01; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 20,
                hash: [0x02; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
        ];
        let mut headers = headers;
        prune_already_known_pending_headers(&mut headers, &chain_db);
        assert_eq!(headers.len(), 2);
    }

    /// Headers whose hashes are in the ChainDB are dropped.
    #[test]
    fn prune_known_headers_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();

        let h1 = Hash32::from_bytes([0xAA; 32]);
        let h2 = Hash32::from_bytes([0xBB; 32]);
        chain_db
            .add_block(
                h1,
                SlotNo(100),
                BlockNo(1),
                Hash32::ZERO,
                b"block1".to_vec(),
            )
            .unwrap();

        let mut pending = vec![
            PendingHeader {
                slot: 100,
                hash: [0xAAu8; 32], // in ChainDB
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 200,
                hash: {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(h2.as_ref());
                    arr
                }, // NOT in ChainDB
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
        ];

        prune_already_known_pending_headers(&mut pending, &chain_db);
        assert_eq!(pending.len(), 1, "only unknown header should remain");
        assert_eq!(pending[0].hash, {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(h2.as_ref());
            arr
        });
    }

    /// All headers known → list becomes empty.
    #[test]
    fn prune_all_known_headers_empty_result() {
        let dir = tempfile::tempdir().unwrap();
        let mut chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();

        let h1 = Hash32::from_bytes([0xCC; 32]);
        let h2 = Hash32::from_bytes([0xDD; 32]);
        chain_db
            .add_block(h1, SlotNo(1), BlockNo(1), Hash32::ZERO, b"a".to_vec())
            .unwrap();
        chain_db
            .add_block(h2, SlotNo(2), BlockNo(2), h1, b"b".to_vec())
            .unwrap();

        let mut arr1 = [0u8; 32];
        arr1.copy_from_slice(h1.as_ref());
        let mut arr2 = [0u8; 32];
        arr2.copy_from_slice(h2.as_ref());

        let mut pending = vec![
            PendingHeader {
                slot: 1,
                hash: arr1,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 2,
                hash: arr2,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
        ];
        prune_already_known_pending_headers(&mut pending, &chain_db);
        assert!(pending.is_empty(), "all known headers must be removed");
    }

    // ── #767 residual: inline retain-by-hash prune (production path) ───────────
    //
    // The MsgRollForward + refill_ticker arms no longer call
    // `prune_already_known_pending_headers` directly; they inline a
    // "snapshot hashes → compute already-stored set under `chain_db.read()`
    // alone → `retain(|h| !known.contains(&h.hash))`" idiom so the chain_db
    // read never happens under `candidate_chains.write()` (the lock convoy that
    // wedged #767).  These tests pin that inline idiom to the canonical
    // (now test-only) helper so a future refactor cannot silently diverge them.

    /// Replicates the exact inline production idiom: build the already-stored
    /// `known` set from `chain_db.has_block`, then `retain` by hash.
    fn retain_by_hash_inline(pending: &mut Vec<PendingHeader>, chain_db: &dugite_storage::ChainDB) {
        let hashes: Vec<[u8; 32]> = pending.iter().map(|h| h.hash).collect();
        let known: std::collections::HashSet<[u8; 32]> = hashes
            .into_iter()
            .filter(|h| chain_db.has_block(&Hash32::from_bytes(*h)))
            .collect();
        if !known.is_empty() {
            pending.retain(|h| !known.contains(&h.hash));
        }
    }

    /// The inline retain-by-hash idiom must be byte-for-byte equivalent to the
    /// canonical `prune_already_known_pending_headers`, including the
    /// 2026-04-26 fork regression rule: a competing-fork header at a slot
    /// at/below the applied tip whose block is NOT in the ChainDB must be KEPT.
    #[test]
    fn retain_by_hash_equivalent_to_prune_known_pending_headers() {
        let dir = tempfile::tempdir().unwrap();
        let mut chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();

        // Canonical chain: slots 1..=3 stored in the ChainDB.
        let c1 = Hash32::from_bytes([0x11; 32]);
        let c2 = Hash32::from_bytes([0x22; 32]);
        let c3 = Hash32::from_bytes([0x33; 32]);
        chain_db
            .add_block(c1, SlotNo(1), BlockNo(1), Hash32::ZERO, b"c1".to_vec())
            .unwrap();
        chain_db
            .add_block(c2, SlotNo(2), BlockNo(2), c1, b"c2".to_vec())
            .unwrap();
        chain_db
            .add_block(c3, SlotNo(3), BlockNo(3), c2, b"c3".to_vec())
            .unwrap();

        let to_arr = |h: Hash32| {
            let mut a = [0u8; 32];
            a.copy_from_slice(h.as_ref());
            a
        };

        // 5 pending headers:
        //  - c2, c3: hashes IN the ChainDB              → must be DROPPED
        //  - fork@slot2: slot at/below tip, NOT stored  → must be KEPT (regression)
        //  - u4, u5: unknown hashes not stored          → must be KEPT
        let fork = [0xF0u8; 32]; // competing-fork header at slot 2, not in ChainDB
        let u4 = [0x44u8; 32];
        let u5 = [0x55u8; 32];
        let make = |slot: u64, hash: [u8; 32]| PendingHeader {
            slot,
            hash,
            header_cbor: vec![],
            body_size: None,
            prev_hash: None,
        };
        let build = || {
            vec![
                make(2, to_arr(c2)),
                make(2, fork),
                make(3, to_arr(c3)),
                make(4, u4),
                make(5, u5),
            ]
        };

        let mut via_helper = build();
        prune_already_known_pending_headers(&mut via_helper, &chain_db);

        let mut via_inline = build();
        retain_by_hash_inline(&mut via_inline, &chain_db);

        // PendingHeader has no PartialEq; compare the ordered hash sequence,
        // which is what both prune paths preserve.
        let helper_hashes: Vec<[u8; 32]> = via_helper.iter().map(|h| h.hash).collect();
        let inline_hashes: Vec<[u8; 32]> = via_inline.iter().map(|h| h.hash).collect();
        assert_eq!(
            helper_hashes, inline_hashes,
            "inline retain-by-hash must equal the canonical prune helper"
        );
        // And assert the expected concrete result: fork + u4 + u5 survive.
        let surviving: std::collections::HashSet<[u8; 32]> =
            via_inline.iter().map(|h| h.hash).collect();
        assert_eq!(via_inline.len(), 3, "c2 and c3 must be pruned, 3 kept");
        assert!(
            surviving.contains(&fork),
            "competing-fork header must be kept"
        );
        assert!(surviving.contains(&u4));
        assert!(surviving.contains(&u5));
        assert!(!surviving.contains(&to_arr(c2)));
        assert!(!surviving.contains(&to_arr(c3)));
    }

    /// `pending_count` after the off-lock prune must reflect the post-prune
    /// length (`entry.pending_headers.len()`), not the stale pre-prune count —
    /// otherwise `should_refill_pipeline` would hold `throttled` past RESUME.
    #[test]
    fn pending_count_post_prune_accurate() {
        let dir = tempfile::tempdir().unwrap();
        let mut chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();

        // PENDING_PRUNE_INTERVAL known headers + 1 unknown.
        let n = PENDING_PRUNE_INTERVAL as usize;
        let mut pending: Vec<PendingHeader> = Vec::with_capacity(n + 1);
        let mut prev = Hash32::ZERO;
        for i in 0..n {
            let mut hb = [0u8; 32];
            hb[0] = (i & 0xFF) as u8;
            hb[1] = ((i >> 8) & 0xFF) as u8;
            hb[31] = 0xAB; // disambiguate from the unknown header below
            let h = Hash32::from_bytes(hb);
            chain_db
                .add_block(
                    h,
                    SlotNo(i as u64 + 1),
                    BlockNo(i as u64 + 1),
                    prev,
                    vec![i as u8],
                )
                .unwrap();
            prev = h;
            pending.push(PendingHeader {
                slot: i as u64 + 1,
                hash: hb,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            });
        }
        // One unknown header (not in ChainDB).
        pending.push(PendingHeader {
            slot: n as u64 + 1,
            hash: [0xEE; 32],
            header_cbor: vec![],
            body_size: None,
            prev_hash: None,
        });

        retain_by_hash_inline(&mut pending, &chain_db);
        let pending_count = pending.len();
        assert_eq!(pending_count, 1, "only the unknown header should remain");
        assert_eq!(pending[0].hash, [0xEE; 32]);
    }

    /// Race-safety: a header pushed concurrently (between the hash snapshot and
    /// the retain) must NOT be dropped.  retain-by-hash removes only snapshot
    /// hashes that are now stored, so a newly-pushed header is always kept.
    #[test]
    fn ticker_arm_prune_race_safe_newly_pushed_header_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut chain_db = dugite_storage::ChainDB::open(dir.path()).unwrap();

        let h1 = [0x01u8; 32]; // will become stored (known)
        let h2 = [0x02u8; 32]; // unknown, in the snapshot
        let h3 = [0x03u8; 32]; // pushed AFTER the snapshot (the race)

        // Snapshot taken when pending = [h1, h2].
        let snapshot_hashes: Vec<[u8; 32]> = vec![h1, h2];

        // Concurrently: h1 gets stored, and h3 is pushed.
        chain_db
            .add_block(
                Hash32::from_bytes(h1),
                SlotNo(1),
                BlockNo(1),
                Hash32::ZERO,
                b"x".to_vec(),
            )
            .unwrap();
        let mut pending = vec![
            PendingHeader {
                slot: 1,
                hash: h1,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 2,
                hash: h2,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 3,
                hash: h3,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
        ];

        // `known` is computed only from the SNAPSHOT hashes (production idiom).
        let known: std::collections::HashSet<[u8; 32]> = snapshot_hashes
            .into_iter()
            .filter(|h| chain_db.has_block(&Hash32::from_bytes(*h)))
            .collect();
        pending.retain(|h| !known.contains(&h.hash));

        let surviving: std::collections::HashSet<[u8; 32]> =
            pending.iter().map(|h| h.hash).collect();
        assert!(
            !surviving.contains(&h1),
            "stored snapshot header h1 must be dropped"
        );
        assert!(
            surviving.contains(&h2),
            "unknown snapshot header h2 must be kept"
        );
        assert!(
            surviving.contains(&h3),
            "concurrently-pushed header h3 must NOT be dropped"
        );
    }

    // ── select_headers_to_fetch ───────────────────────────────────────────────

    /// Empty pending list produces empty output.
    #[test]
    fn select_headers_empty_pending_empty_result() {
        use std::collections::HashSet;
        let pending: Vec<PendingHeader> = vec![];
        let out = select_headers_to_fetch(&pending, |_| false, &HashSet::new());
        assert!(out.is_empty());
    }

    /// All headers unknown in ChainDB and not in-flight → all selected.
    #[test]
    fn select_headers_all_unknown_all_selected() {
        use std::collections::HashSet;
        let pending = vec![
            PendingHeader {
                slot: 1,
                hash: [0x01; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 2,
                hash: [0x02; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
        ];
        let out = select_headers_to_fetch(&pending, |_| false, &HashSet::new());
        assert_eq!(out.len(), 2);
    }

    /// Header known in ChainDB is filtered out; unknown header is kept.
    #[test]
    fn select_headers_known_in_chain_db_filtered() {
        use std::collections::HashSet;
        let known: [[u8; 32]; 1] = [[0x01; 32]];
        let pending = vec![
            PendingHeader {
                slot: 1,
                hash: [0x01; 32], // known
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 2,
                hash: [0x02; 32], // unknown
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
        ];
        let out = select_headers_to_fetch(&pending, |h| known.contains(h), &HashSet::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].hash, [0x02; 32]);
    }

    /// Header in fetched_hashes (in-flight) is skipped even if not in ChainDB.
    #[test]
    fn select_headers_in_flight_skipped() {
        use std::collections::HashSet;
        let fetched: HashSet<[u8; 32]> = [[0xAA; 32]].into_iter().collect();
        let pending = vec![
            PendingHeader {
                slot: 10,
                hash: [0xAA; 32], // in-flight
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
            PendingHeader {
                slot: 11,
                hash: [0xBB; 32], // available
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
            },
        ];
        let out = select_headers_to_fetch(&pending, |_| false, &fetched);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].hash, [0xBB; 32]);
    }

    /// Fork blocks whose slot is below the applied tip must still be selected
    /// (regression: old slot-based filter dropped them, stalling the fork switch).
    #[test]
    fn select_headers_fork_blocks_below_applied_slot_selected() {
        use std::collections::HashSet;
        // Applied tip is at slot 200.  Fork block is at slot 150 with a new hash.
        let pending = vec![PendingHeader {
            slot: 150, // below applied tip
            hash: [0xFE; 32],
            header_cbor: vec![],
            body_size: None,
            prev_hash: None,
        }];
        let out = select_headers_to_fetch(&pending, |_| false, &HashSet::new());
        assert_eq!(
            out.len(),
            1,
            "fork block below applied slot must still be fetched"
        );
    }

    // ── extract_slot_from_wrapped_header ─────────────────────────────────────

    /// Raw (unwrapped) Shelley header: slot extracted correctly.
    #[test]
    fn extract_slot_raw_shelley_header_ok() {
        use minicbor::Encoder;
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap(); // [header_body, signature]
        enc.array(3).unwrap(); // header_body: [block_number, slot, prev_hash]
        enc.u64(42).unwrap(); // block_number
        enc.u64(77777).unwrap(); // slot
        enc.bytes(&[0u8; 32]).unwrap(); // prev_hash

        // signature
        enc.bytes(&[0u8; 64]).unwrap();

        assert_eq!(extract_slot_from_wrapped_header(&buf, 0), Some(77777));
    }

    /// HFC-wrapped Shelley header: slot extracted from inner bytes.
    #[test]
    fn extract_slot_hfc_wrapped_shelley_header_ok() {
        use minicbor::Encoder;

        // Build inner bytes first
        let mut inner = Vec::new();
        let mut enc = Encoder::new(&mut inner);
        enc.array(2).unwrap(); // [header_body, signature]
        enc.array(3).unwrap(); // header_body
        enc.u64(1).unwrap(); // block_number
        enc.u64(54321).unwrap(); // slot
        enc.bytes(&[0u8; 32]).unwrap(); // prev_hash
        enc.bytes(&[0u8; 64]).unwrap(); // signature

        // Wrap as [era_tag, tag24(inner)]
        let mut outer = Vec::new();
        let mut enc2 = Encoder::new(&mut outer);
        enc2.array(2).unwrap();
        enc2.u64(1).unwrap(); // era_tag = Shelley
        enc2.tag(minicbor::data::Tag::new(24)).unwrap();
        enc2.bytes(&inner).unwrap();

        assert_eq!(extract_slot_from_wrapped_header(&outer, 0), Some(54321));
    }

    /// Empty input returns None (no panic).
    #[test]
    fn extract_slot_empty_returns_none() {
        assert_eq!(extract_slot_from_wrapped_header(&[], 0), None);
    }

    /// Random garbage returns None (no panic).
    #[test]
    fn extract_slot_garbage_returns_none() {
        assert_eq!(
            extract_slot_from_wrapped_header(&[0xDE, 0xAD, 0xBE, 0xEF], 0),
            None
        );
    }

    // ── Byron HFC-wrapped header support (issue #613) ────────────────────────
    //
    // Real on-wire bytes captured from cardano-node preprod relay
    // (3.139.241.28:3001) on 2026-05-23.  This is the Byron-genesis EBB at
    // slot 0 — len=87 — that the post-#539 strict check rejected.
    const PREPROD_GENESIS_EBB_HFC_WIRE_HEX: &str = "82008282001853d818584c\
        85015820d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee\
        19375820afc0da64183bf2664f3d4eec7238d524ba607faeeab24fc100eb861dba69\
        971b8200810081a0";

    fn hex_decode(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        let mut out = Vec::with_capacity(s.len() / 2);
        let bytes = s.as_bytes();
        let mut i = 0;
        while i + 1 < bytes.len() {
            let hi = (bytes[i] as char).to_digit(16).unwrap();
            let lo = (bytes[i + 1] as char).to_digit(16).unwrap();
            out.push(((hi << 4) | lo) as u8);
            i += 2;
        }
        out
    }

    /// Regression for issue #613: the preprod Byron-genesis EBB header
    /// arrives wrapped as `[0, [[0, size], tag24(bstr(ebb_header))]]`.  The
    /// extractor MUST decode it (was returning None → all 8 peers
    /// disconnected within 30 s of preprod from-genesis sync).
    #[test]
    fn extract_slot_byron_ebb_genesis_real_wire_ok() {
        let wire = hex_decode(PREPROD_GENESIS_EBB_HFC_WIRE_HEX);
        assert_eq!(wire.len(), 87, "captured len differs from observed");
        // Preprod genesis EBB is at epoch 0 → slot 0 regardless of formula.
        assert_eq!(extract_slot_from_wrapped_header(&wire, 0), Some(0));
        // Custom byron_epoch_length (preprod / preview) still gives slot 0.
        assert_eq!(extract_slot_from_wrapped_header(&wire, 21_600), Some(0));
    }

    /// Hash MUST match the Byron EBB hash formula
    /// `blake2b_256([0x82, 0x00, ebb_header])`, not `blake2b_256(wire)`.
    /// Without this, BlockFetch cannot match the header against the block we
    /// download.
    ///
    /// Cross-checked against a live preprod from-genesis sync after this fix
    /// landed: block 0 is logged as
    /// `9ad7ff320c9cf74e0f5ee78d22a85ce42bb0a487d0506bf60cfb5a91ea4497d2`,
    /// the well-known preprod Byron genesis EBB hash.
    #[test]
    fn extract_hash_byron_ebb_real_wire_matches_byron_formula() {
        use dugite_primitives::hash::blake2b_256;
        let wire = hex_decode(PREPROD_GENESIS_EBB_HFC_WIRE_HEX);

        const PREPROD_BYRON_GENESIS_EBB_HASH: &str =
            "9ad7ff320c9cf74e0f5ee78d22a85ce42bb0a487d0506bf60cfb5a91ea4497d2";

        let got = extract_hash_from_header(&wire);
        let got_hex: String = got.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got_hex, PREPROD_BYRON_GENESIS_EBB_HASH);

        // Sanity: this is NOT the hash of the wrapper bytes (regression
        // guard — easy mistake to make).
        let wrapper_hash = blake2b_256(&wire);
        let wrapper_arr: [u8; 32] = wrapper_hash.as_ref().try_into().unwrap();
        assert_ne!(got, wrapper_arr);
    }

    /// Synthetic Byron main-block header: slot = epoch*epoch_len + rel_slot.
    #[test]
    fn extract_slot_byron_main_header_synthetic() {
        use minicbor::Encoder;

        // Build a Byron main-block header:
        //   array(5) [magic, prev_hash, body_proof, consensus_data, extra_data]
        //   consensus_data = [[epoch, rel_slot], issuer_skip, [diff], block_sig_skip]
        let mut hdr = Vec::new();
        {
            let mut e = Encoder::new(&mut hdr);
            e.array(5).unwrap();
            e.u64(764824073).unwrap(); // protocol_magic (mainnet)
            e.bytes(&[0u8; 32]).unwrap(); // prev_hash
            e.bytes(&[0u8; 32]).unwrap(); // body_proof
            e.array(4).unwrap(); // consensus_data
            e.array(2).unwrap();
            e.u64(7).unwrap(); // epoch
            e.u64(123).unwrap(); // rel_slot
            e.bytes(&[0u8; 64]).unwrap(); // issuer
            e.array(1).unwrap();
            e.u64(0).unwrap(); // difficulty
            e.bytes(&[0u8; 64]).unwrap(); // block_sig
            e.map(0).unwrap(); // extra_data
        }

        // Wrap as Byron N2N: [0, [[1, size], tag24(bytes(hdr))]]
        let mut wire = Vec::new();
        {
            let mut e = Encoder::new(&mut wire);
            e.array(2).unwrap();
            e.u64(0).unwrap(); // era_id Byron
            e.array(2).unwrap();
            e.array(2).unwrap();
            e.u64(1).unwrap(); // isEbb = 1 (main)
            e.u64(hdr.len() as u64).unwrap(); // size hint
            e.tag(minicbor::data::Tag::new(24)).unwrap();
            e.bytes(&hdr).unwrap();
        }

        // Mainnet formula: 7 * 21600 + 123 = 151323
        assert_eq!(
            extract_slot_from_wrapped_header(&wire, 0),
            Some(7 * 21_600 + 123)
        );
        // Custom formula: 7 * 200 + 123 = 1523
        assert_eq!(
            extract_slot_from_wrapped_header(&wire, 200),
            Some(7 * 200 + 123)
        );
    }

    /// Reject a malformed `isEbb` discriminator (> 1).
    #[test]
    fn extract_slot_byron_invalid_isebb_returns_none() {
        use minicbor::Encoder;
        let mut wire = Vec::new();
        let mut e = Encoder::new(&mut wire);
        e.array(2).unwrap();
        e.u64(0).unwrap(); // era_id Byron
        e.array(2).unwrap();
        e.array(2).unwrap();
        e.u64(2).unwrap(); // isEbb = 2 (invalid)
        e.u64(10).unwrap();
        e.tag(minicbor::data::Tag::new(24)).unwrap();
        e.bytes(&[0xff; 4]).unwrap();
        assert_eq!(extract_slot_from_wrapped_header(&wire, 0), None);
    }

    /// `unwrap_hfc_header` must NOT match a Byron-wrapped header (its first
    /// element is an array, not a uint era tag).  Without this guard the
    /// Shelley+ decode path would mis-fire on Byron wires.
    #[test]
    fn unwrap_hfc_header_rejects_byron_wrap() {
        let wire = hex_decode(PREPROD_GENESIS_EBB_HFC_WIRE_HEX);
        assert!(unwrap_hfc_header(&wire).is_none());
    }
}

// ─── Bug B regression test ────────────────────────────────────────────────────
//
// Reproduces the root cause of the fork-switch stall described in:
//   docs/superpowers/specs/2026-05-16-bug-b-fork-switch-stall-fix.md
//
// Root cause: the live-tip apply path called `apply_block` (no delta) instead
// of `apply_block_with_delta`, leaving `LedgerSeq` with 0 deltas after N
// applied blocks.  When the first fork fired, `rollback_via_seq` returned
// `None` (no matching point in an empty seq), the snapshot slow-path also
// failed (no snapshot on a fresh node), and the rollback was aborted.
// The subsequent fork replay then cleared VolatileDB, causing permanent
// `StoreButDontChange` for every relay block from that point on.
//
// These tests verify the LedgerSeq invariant that Fix A + B enforce:
// every applied block MUST contribute a delta so that rollback_via_seq
// can always find the intersection point within k blocks.

// ─── Fix 1: publish_ledger_view at replay→live handover (#742) ───────────────

#[cfg(test)]
mod fix1_replay_publish_tests {
    use super::*;
    use crate::gsm::{GenesisSyncState, GsmSnapshot};
    use crate::node::ledger_view::LedgerView;
    use dugite_ledger::LedgerState;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::SlotNo;
    use std::time::Duration;

    fn make_view_swap_at(tip_slot: u64, sw: u64) -> Arc<arc_swap::ArcSwap<LedgerView>> {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.tip.point = if tip_slot == 0 {
            dugite_primitives::block::Point::Origin
        } else {
            dugite_primitives::block::Point::Specific(
                SlotNo(tip_slot),
                dugite_primitives::hash::Hash32::ZERO,
            )
        };
        state.stability_window_3kf = sw;
        Arc::new(arc_swap::ArcSwap::from_pointee(LedgerView::from_state(
            &state,
        )))
    }

    /// Regression test for #742: before the fix, after a from-genesis replay the
    /// tip watch was still at 0, causing `forecast_park_or_disconnect` to park
    /// FOREVER in genesis-bulk-sync mode for any header slot > stability_window.
    ///
    /// This test seeds the watch at 0 (simulating post-replay stale state),
    /// parks a header at slot 73_000_000 (typical first CSJ dynamo slot), then
    /// simulates what `publish_ledger_view` does: advance the watch to 73_000_000
    /// (now within horizon) and update the ArcSwap view. The function must wake
    /// and return Ok when the watch advances. On a paused clock the only timers
    /// are the writer's 80 ms and the park's 5 s re-check, so the park returns at
    /// exactly 80 ms if, and only if, the tip advance woke it.
    #[tokio::test(start_paused = true)]
    async fn genesis_bulk_sync_park_wakes_when_tip_watch_advances() {
        // tip=0 (stale post-replay state), sw=129600 (3k/f mainnet)
        // max_for = 0 + 1 + 129600 = 129601 — slot 73M is outside.
        let view = make_view_swap_at(0, 129_600);
        // tip_rx starts at 0, simulating stale view that replay left behind.
        let (tx, mut rx) = watch::channel(0u64);
        let cancel = CancellationToken::new();
        let peer: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        // GSM snapshot saying we're in Genesis Syncing (bulk sync, not CaughtUp).
        let (gsm_tx, gsm_rx) = watch::channel(GsmSnapshot {
            state: GenesisSyncState::Syncing,
            loe_slot: None,
        });
        let _ = gsm_tx; // keep alive

        let view_for_writer = Arc::clone(&view);
        // After 80ms: simulate what publish_ledger_view does — advance the watch
        // to a slot that brings the header into range.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            // Publish a fresh view with tip=73_000_000 so max_for > 73_000_000.
            let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
            state.tip.point = dugite_primitives::block::Point::Specific(
                SlotNo(73_000_000),
                dugite_primitives::hash::Hash32::ZERO,
            );
            state.stability_window_3kf = 129_600;
            view_for_writer.store(Arc::new(LedgerView::from_state(&state)));
            let _ = tx.send(73_000_000u64);
        });

        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            forecast_park_or_disconnect(
                &peer,
                73_000_000,
                &view,
                &mut rx,
                &cancel,
                Some(&gsm_rx),
                73_000_000,
            ),
        )
        .await
        .expect("the park ended within the hang guard (10 s of paused time)");

        assert!(
            result.is_ok(),
            "genesis bulk sync: park must wake on tip advance, got {:?}",
            result
        );
        assert_eq!(
            tokio::time::Instant::now() - start,
            Duration::from_millis(80),
            "the park returned when the tip watch advanced"
        );
    }

    /// Verify the tip watch channel semantics that Fix 1 relies on:
    /// a watch::Sender::send advances the borrow value immediately.
    #[test]
    fn tip_watch_send_advances_borrow_immediately() {
        let (tx, rx) = watch::channel(0u64);
        assert_eq!(*rx.borrow(), 0);
        tx.send(42).unwrap();
        assert_eq!(*rx.borrow(), 42);
        tx.send(73_000_000).unwrap();
        assert_eq!(*rx.borrow(), 73_000_000);
    }

    /// Confirm that LedgerView::from_state correctly captures the tip slot,
    /// so that the published view accurately reflects the post-replay ledger.
    #[test]
    fn ledger_view_captures_tip_slot_from_state() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.tip.point = dugite_primitives::block::Point::Specific(
            SlotNo(999_999),
            dugite_primitives::hash::Hash32::ZERO,
        );
        state.randomness_stabilisation_window = 100;
        let view = LedgerView::from_state(&state);
        assert_eq!(
            view.last_applied_slot,
            Some(SlotNo(999_999)),
            "view must reflect the post-replay ledger tip"
        );
    }
}

#[cfg(test)]
mod bug_b_ledger_seq_regression {
    use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
    use dugite_primitives::block::Point;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, SlotNo};

    /// Build a minimal LedgerDelta for use in tests.
    fn make_delta(slot: u64, hash_byte: u8) -> LedgerDelta {
        LedgerDelta::new(
            SlotNo(slot),
            Hash32::from_bytes([hash_byte; 32]),
            BlockNo(slot),
        )
    }

    /// Build a `Point::Specific` for the given slot / hash byte.
    fn make_point(slot: u64, hash_byte: u8) -> Point {
        Point::Specific(SlotNo(slot), Hash32::from_bytes([hash_byte; 32]))
    }

    /// PRE-FIX SCENARIO: verify that an empty LedgerSeq returns None from
    /// `find_rollback_n`.
    ///
    /// This is the exact condition that triggered Bug B: after 11 live-applied
    /// blocks with no delta pushes, the seq was empty, `find_rollback_n`
    /// returned `None`, and the snapshot fallback also failed — causing
    /// `handle_ledger_rollback` to abort and `clear_volatile()` to fire.
    #[test]
    fn empty_ledger_seq_rollback_returns_none() {
        // Build an anchor at origin (slot 0).
        let anchor_state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let seq = LedgerSeq::with_defaults(anchor_state, 2160);

        // Simulated fork intersection at slot 46 (relay chain block 4).
        let target = make_point(46, 0xAA);

        // Without any delta pushes, find_rollback_n must return None.
        // This is the pre-fix failure mode that caused the cascade.
        assert_eq!(
            seq.find_rollback_n(&target),
            None,
            "empty seq must return None — this is the bug condition Fix A prevents"
        );
    }

    /// POST-FIX SCENARIO: after pushing deltas for each applied block,
    /// `find_rollback_n` returns `Some(n)` for the intersection point —
    /// rollback succeeds and no cascade follows.
    #[test]
    fn populated_ledger_seq_rollback_succeeds() {
        let anchor_state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let mut seq = LedgerSeq::with_defaults(anchor_state, 2160);

        // Simulate 5 relay blocks (slots 17..46) each pushing a delta.
        // This is what Fix A ensures happens for every live-applied block.
        let relay_slots: &[(u64, u8)] = &[
            (17, 0x01),
            (24, 0x02),
            (31, 0x03),
            (38, 0x04),
            (46, 0xAA), // intersection slot — the rollback target
        ];
        for &(slot, hash_byte) in relay_slots {
            seq.push(make_delta(slot, hash_byte));
        }

        // 6 self-forged blocks on top (slots 50..79).
        for (i, slot) in (50u64..80).step_by(6).enumerate() {
            seq.push(make_delta(slot, 0xF0 + i as u8));
        }

        // The intersection point (relay slot 46) is now in the volatile window.
        let target = make_point(46, 0xAA);
        let n = seq.find_rollback_n(&target);
        assert!(
            n.is_some(),
            "populated seq must find the intersection — Fix A makes this true"
        );
        // We pushed 5 relay + some self-forged blocks; intersection is at index 4
        // so n = (total_deltas - 4 - 1) = deltas after intersection.
        assert!(
            n.unwrap() > 0,
            "rollback should unwind at least the self-forged blocks"
        );
    }

    /// POST-FIX SCENARIO: after a fork switch + replay, deltas for the fork
    /// blocks are also in the seq (Fix B), so the NEXT fork can also roll back.
    #[test]
    fn fork_replay_deltas_enable_subsequent_rollback() {
        let anchor_state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let mut seq = LedgerSeq::with_defaults(anchor_state, 2160);

        // Phase 1: push 3 common-prefix blocks.
        seq.push(make_delta(10, 0x10));
        seq.push(make_delta(20, 0x20));
        seq.push(make_delta(30, 0x30)); // intersection for first fork

        // Phase 2: rollback to slot 30 (simulating first fork).
        let fork1_target = make_point(30, 0x30);
        let n1 = seq
            .find_rollback_n(&fork1_target)
            .expect("must find slot 30");
        seq.rollback(n1);
        assert_eq!(seq.len(), 3, "after rollback to slot 30, 3 deltas remain");

        // Phase 3: replay fork1 blocks — Fix B ensures these are pushed.
        seq.push(make_delta(35, 0x31));
        seq.push(make_delta(40, 0x32));
        seq.push(make_delta(45, 0x33)); // fork1 tip

        // Phase 4: a second fork fires with intersection at slot 35.
        // Without Fix B, seq would only have 3 deltas (pre-fork) and slot 35
        // would NOT be in it.  With Fix B, slot 35 IS present.
        let fork2_target = make_point(35, 0x31);
        let n2 = seq.find_rollback_n(&fork2_target);
        assert!(
            n2.is_some(),
            "Fix B: fork replay deltas must be in seq so second fork can roll back"
        );
        assert_eq!(
            n2.unwrap(),
            2,
            "two deltas (slots 40 and 45) should be rolled back"
        );
    }
}

/// The ChainSync client's block-number continuity check, on REAL chain headers: the
/// whole preprod Byron era (genesis EBB, 45 main blocks) and a real Babbage header.
///
/// Fixture provenance: `tests/fixtures/preprod_byron_era/README.md`.
#[cfg(test)]
mod header_continuity_tests {
    use super::*;

    const BYRON_EPOCH_LENGTH: u64 = 21_600;

    pub(crate) fn preprod_byron_era() -> Vec<Vec<u8>> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/preprod_byron_era/preprod_byron_era.hex");
        std::fs::read_to_string(&p)
            .unwrap_or_else(|e| panic!("{}: {e}", p.display()))
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| hex::decode(l.trim()).expect("hex"))
            .collect()
    }

    /// The header of a stored Byron block as our own server sends it.
    fn wrap_byron_header(block: &[u8]) -> Vec<u8> {
        dugite_network::protocol::chainsync::server::extract_header_for_chainsync(block)
            .expect("we serve it")
    }

    /// The form dugite up to 2.8.0 served is refused, and named in the error.
    #[test]
    fn a_byron_header_without_its_kind_and_size_is_refused() {
        for block in preprod_byron_era() {
            let wire = wrap_byron_header(&block);
            let (_, header) = unwrap_byron_n2n_header(&wire).unwrap();
            assert!(!is_old_byron_form(&wire));
            let mut old = Vec::new();
            let mut enc = minicbor::Encoder::new(&mut old);
            enc.array(2).unwrap().u64(0).unwrap();
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(header).unwrap();
            assert_eq!(
                extract_slot_block_no_from_wrapped_header(&old, BYRON_EPOCH_LENGTH),
                None,
                "the client ends the session"
            );
            assert!(is_old_byron_form(&old));
            old[1] = 1; // a Shelley header has this form
            assert!(!is_old_byron_form(&old));
        }
    }

    fn facts_of(wrapped: &[u8]) -> HeaderFacts {
        let hash = extract_hash_from_header(wrapped);
        let (_, block_no) =
            extract_slot_block_no_from_wrapped_header(wrapped, BYRON_EPOCH_LENGTH).expect("slot");
        header_facts(wrapped, hash, block_no).expect("facts")
    }

    fn real_facts() -> Vec<HeaderFacts> {
        preprod_byron_era()
            .iter()
            .map(|b| facts_of(&wrap_byron_header(b)))
            .collect()
    }

    /// The facts read from the wire header equal what the full block decoder says,
    /// and the whole real era passes the check in chain order.
    #[test]
    fn the_whole_preprod_byron_era_passes_the_client_check() {
        let raw = preprod_byron_era();
        assert_eq!(raw.len(), 46);
        let mut chain = PeerHeaderChain::new();
        for (i, cbor) in raw.iter().enumerate() {
            let block = dugite_serialization::decode_block_with_byron_epoch_length(
                cbor,
                BYRON_EPOCH_LENGTH,
            )
            .expect("decodes");
            let f = facts_of(&wrap_byron_header(cbor));
            assert_eq!(f.hash, *block.hash().as_bytes(), "block {i}: hash");
            assert_eq!(
                f.prev_hash,
                *block.prev_hash().as_bytes(),
                "block {i}: prev"
            );
            assert_eq!(f.block_no, block.block_number().0, "block {i}: number");
            assert_eq!(f.byron_ebb, block.is_byron_ebb(), "block {i}: EBB flag");
            assert_eq!(f.block_no, i as u64, "preprod: EBB 0, main blocks 1..=45");
            chain
                .roll_forward(&f)
                .unwrap_or_else(|e| panic!("honest header {i} refused: {e}"));
        }
    }

    /// BlockFetch puts headers in one range only if each is the parent of the
    /// next: the peer sends every block in between too, and a block that is
    /// already stored has no pending header. Byron headers name their parent.
    #[test]
    fn a_stored_byron_block_ends_the_fetch_range() {
        use crate::node::connection_lifecycle::select_fetch_runs;
        let pending: Vec<PendingHeader> = preprod_byron_era()
            .iter()
            .map(|b| {
                let header_cbor = wrap_byron_header(b);
                let (body_size, prev_hash) = extract_header_fetch_info(&header_cbor);
                PendingHeader {
                    slot: 0,
                    hash: extract_hash_from_header(&header_cbor),
                    header_cbor,
                    body_size,
                    prev_hash,
                }
            })
            .collect();
        let lengths = |pending: &[PendingHeader]| -> Vec<usize> {
            select_fetch_runs(pending, |_| false, &std::collections::HashSet::new())
                .iter()
                .map(Vec::len)
                .collect()
        };
        assert_eq!(lengths(&pending), [46], "boundary block and main blocks");
        let mut sparse = pending;
        sparse.remove(20);
        assert_eq!(lengths(&sparse), [20, 25]);
    }

    fn unexpected(r: Result<(), dugite_consensus::ConsensusError>) -> (u64, u64) {
        match r {
            Err(dugite_consensus::ConsensusError::UnexpectedBlockNo { expected, actual }) => {
                (expected, actual)
            }
            other => panic!("expected UnexpectedBlockNo, got {other:?}"),
        }
    }

    /// Real headers with their numbers changed: the genesis EBB's successor
    /// (main block 1) repeating, skipping, and inflating; each refused, and the
    /// honest header is accepted afterwards.
    #[test]
    fn a_real_header_with_the_wrong_number_is_refused() {
        let facts = real_facts();
        for wrong in [0u64, 2, 9, u64::MAX] {
            let mut chain = PeerHeaderChain::new();
            chain.roll_forward(&facts[0]).expect("genesis EBB");
            let mut bad = facts[1];
            bad.block_no = wrong;
            assert_eq!(unexpected(chain.roll_forward(&bad)), (1, wrong));
            chain.roll_forward(&facts[1]).expect("honest block 1");
            chain.roll_forward(&facts[2]).expect("honest block 2");
        }
    }

    /// A header whose predecessor this client never saw (the first after the
    /// intersection) is not judged here.
    #[test]
    fn a_header_with_an_unseen_predecessor_is_not_judged() {
        let facts = real_facts();
        let mut chain = PeerHeaderChain::new();
        let mut far = facts[5];
        far.block_no = 1_000_000;
        chain.roll_forward(&far).expect("predecessor unseen");
    }

    /// After a rollback the peer's next header names an earlier header: it is
    /// judged against THAT one, so a fork of the same height is fine.
    #[test]
    fn a_fork_header_is_judged_against_its_own_predecessor() {
        let facts = real_facts();
        let mut chain = PeerHeaderChain::new();
        for f in &facts[..5] {
            chain.roll_forward(f).unwrap();
        }
        let mut sibling = facts[4];
        sibling.hash = [0xEE; 32]; // same parent (block 3), same number: a fork
        chain.roll_forward(&sibling).expect("sibling of block 4");
        let mut child = facts[5];
        child.prev_hash = sibling.hash;
        chain.roll_forward(&child).expect("child of the sibling");
        child.block_no += 1;
        child.hash = [0xEF; 32];
        assert_eq!(unexpected(chain.roll_forward(&child)), (5, 6));
    }

    /// `(IsEBB, IsEBB) -> succ b`, `(IsNotEBB, IsEBB) -> b`, and an EBB after a
    /// non-Byron header is an era change (`succ`).
    #[test]
    fn ebb_rules_in_the_client_check() {
        let h = |n: u8, prev: u8, no: u64, byron: bool, ebb: bool| HeaderFacts {
            hash: [n; 32],
            prev_hash: [prev; 32],
            block_no: no,
            byron,
            byron_ebb: ebb,
        };
        let mut chain = PeerHeaderChain::new();
        chain.roll_forward(&h(1, 0, 10, true, false)).unwrap();
        chain
            .roll_forward(&h(2, 1, 10, true, true))
            .expect("EBB repeats");
        assert_eq!(
            unexpected(chain.roll_forward(&h(3, 2, 10, true, true))),
            (11, 10)
        );
        chain
            .roll_forward(&h(3, 2, 11, true, true))
            .expect("EBB after EBB: succ");
        chain
            .roll_forward(&h(4, 3, 12, true, false))
            .expect("main after EBB");

        let mut chain = PeerHeaderChain::new();
        chain.roll_forward(&h(1, 0, 10, false, false)).unwrap();
        assert_eq!(
            unexpected(chain.roll_forward(&h(2, 1, 10, true, true))),
            (11, 10)
        );
    }

    /// A real Shelley+ header: the cheap prev-hash / number readers agree with
    /// the full decoder.
    #[test]
    fn a_real_babbage_header_facts_match_the_decoder() {
        let (buf, _, _, _) = additional_sync_tests::eager_fixture_header();
        let hdr = dugite_serialization::decode_wire_wrapped_block_header(&buf).expect("decode");
        let hash = extract_hash_from_header(&buf);
        let f = header_facts(&buf, hash, hdr.block_number.0).expect("facts");
        assert_eq!(f.prev_hash, *hdr.prev_hash.as_bytes());
        assert_eq!(f.hash, *hdr.header_hash.as_bytes());
        assert!(!f.byron && !f.byron_ebb);
    }

    // ── Mainnet epoch 0 / epoch 1 boundary: the first mid-chain EBB ─────────────

    fn mainnet_boundary() -> Vec<Vec<u8>> {
        let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/mainnet_byron_epoch_boundary");
        [
            "1_last_main_block_of_epoch0.cbor",
            "2_epoch1_ebb.cbor",
            "3_first_main_block_of_epoch1.cbor",
        ]
        .iter()
        .map(|n| std::fs::read(d.join(n)).unwrap_or_else(|e| panic!("{n}: {e}")))
        .collect()
    }

    fn mainnet_facts() -> Vec<HeaderFacts> {
        mainnet_boundary()
            .iter()
            .map(|b| facts_of(&wrap_byron_header(b)))
            .collect()
    }

    /// The real boundary: block 21586, the epoch-1 EBB (21586, shared), block 21587.
    #[test]
    fn the_mainnet_epoch_boundary_passes_the_client_check() {
        let raw = mainnet_boundary();
        let facts = mainnet_facts();
        let blocks: Vec<_> = raw
            .iter()
            .map(|b| {
                dugite_serialization::decode_block_with_byron_epoch_length(b, BYRON_EPOCH_LENGTH)
                    .expect("decodes")
            })
            .collect();
        assert_eq!(
            blocks
                .iter()
                .map(|b| b.block_number().0)
                .collect::<Vec<_>>(),
            [21_586, 21_586, 21_587]
        );
        assert_eq!(
            blocks.iter().map(|b| b.slot().0).collect::<Vec<_>>(),
            [21_599, 21_600, 21_600]
        );
        assert_eq!(
            blocks.iter().map(|b| b.is_byron_ebb()).collect::<Vec<_>>(),
            [false, true, false]
        );
        // The three are one chain, and the wire facts agree with the decoder.
        assert_eq!(blocks[1].prev_hash(), blocks[0].hash());
        assert_eq!(blocks[2].prev_hash(), blocks[1].hash());
        for (f, b) in facts.iter().zip(&blocks) {
            assert_eq!(f.hash, *b.hash().as_bytes());
            assert_eq!(f.prev_hash, *b.prev_hash().as_bytes());
            assert_eq!(f.block_no, b.block_number().0);
            assert_eq!(f.byron_ebb, b.is_byron_ebb());
        }
        let mut chain = PeerHeaderChain::new();
        for f in &facts {
            chain.roll_forward(f).expect("an honest mainnet header");
        }
    }

    /// Wrong numbers around the mid-chain EBB: the EBB must repeat 21586; the main
    /// block after it must be 21587, not a repeat of the EBB's number.
    #[test]
    fn wrong_numbers_around_the_mainnet_ebb_are_refused() {
        let facts = mainnet_facts();
        for wrong in [21_585u64, 21_587, 21_590] {
            let mut chain = PeerHeaderChain::new();
            chain.roll_forward(&facts[0]).unwrap();
            let mut ebb = facts[1];
            ebb.block_no = wrong;
            assert_eq!(unexpected(chain.roll_forward(&ebb)), (21_586, wrong));
        }
        for wrong in [21_586u64, 21_588] {
            let mut chain = PeerHeaderChain::new();
            chain.roll_forward(&facts[0]).unwrap();
            chain.roll_forward(&facts[1]).unwrap();
            let mut main = facts[2];
            main.block_no = wrong;
            assert_eq!(unexpected(chain.roll_forward(&main)), (21_587, wrong));
        }
    }

    // ── The intersection gap: our own block seeds the peer's chain ──────────────

    /// Seeded at an intersection (our own block 3), an inflated or repeated FIRST
    /// header is refused; unseeded it would be unjudged (the gap this closes).
    #[test]
    fn an_inflated_first_header_after_the_intersection_is_refused() {
        let facts = real_facts();
        let at = &facts[3];
        let mut first = facts[4];
        first.block_no = 40;

        let mut unseeded = PeerHeaderChain::new();
        unseeded
            .roll_forward(&first)
            .expect("without the seed the first header is unjudged");

        for wrong in [3u64, 5, 40] {
            let mut chain = PeerHeaderChain::new();
            chain.seed(at.hash, at.block_no, at.byron, at.byron_ebb);
            let mut bad = facts[4];
            bad.block_no = wrong;
            assert_eq!(unexpected(chain.roll_forward(&bad)), (4, wrong));
            chain
                .roll_forward(&facts[4])
                .expect("the honest first header");
        }
    }

    /// The seeded EBB flag matters: an EBB header after our own EBB is `succ`.
    #[test]
    fn the_seed_carries_the_ebb_flag() {
        let facts = mainnet_facts();
        let mut chain = PeerHeaderChain::new();
        let ebb = &facts[1];
        chain.seed(ebb.hash, ebb.block_no, true, true);
        let mut second_ebb = facts[1];
        second_ebb.hash = [0xAA; 32];
        second_ebb.prev_hash = ebb.hash;
        second_ebb.block_no = 21_586; // a repeat: wrong after an EBB
        assert_eq!(
            unexpected(chain.roll_forward(&second_ebb)),
            (21_587, 21_586)
        );
        second_ebb.block_no = 21_587;
        chain
            .roll_forward(&second_ebb)
            .expect("EBB after EBB: succ");
    }

    /// An intersection or rollback at `Origin`: the first header must be 0.
    #[test]
    fn a_chain_anchored_at_origin_starts_at_zero() {
        let facts = real_facts();
        let mut chain = PeerHeaderChain::new();
        chain.seed_origin();
        let mut bad = facts[0];
        bad.block_no = 1;
        assert_eq!(unexpected(chain.roll_forward(&bad)), (0, 1));
        let mut chain = PeerHeaderChain::new();
        chain.seed_origin();
        chain.roll_forward(&facts[0]).expect("block 0");
        chain.roll_forward(&facts[1]).expect("block 1");
    }
}
