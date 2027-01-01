//! Makes this node's blocks, in a task of its own.
//!
//! cardano-node forges on a thread of its own (`runForge`, ouroboros-consensus 12.0.1
//! `NodeKernel/Forge.hs`), which nothing holds up but the slot. The task here reads the copies of
//! the ledger at the last two tips of the visible chain ([`super::visible_chain::TipLedgers`]), so
//! it waits for no block that is being applied. A block it makes goes to the run loop by the way
//! of the blocks that peers send, behind those that came before it, and the task waits for what
//! becomes of it (`addBlockAsync`, `blockProcessed`).
//!
//! As cardano-node does in every era, unless `PreparedForging` in the configuration is false
//! (`pncPreparedForging = Just True`, cardano-node 12.0.1 `Configuration/POM.hs` L859), it looks
//! one slot ahead, and chooses the transactions of a block before its slot begins. If the tip is
//! another one by then, it chooses again, in a tenth of a second. The operational certificate, the
//! KES period and all else belong to the slot in which the block is signed.
//!
//! # Endorser blocks
//!
//! Only a block that was prepared announces or certifies one. Which one it certifies is decided
//! with its predecessor: the one that this announced. So a certificate never gets into a block on
//! another predecessor.
//!
//! # One block for one slot
//!
//! There is one task, and it alone knows the last slot that was checked. It lives as long as the
//! node: new credentials after a SIGHUP come to the same task, where cardano-node begins a new
//! thread, which checks the current slot again. No slot is checked twice, nor one before the last.
//!
//! Nothing of that is kept over a restart. cardano-node begins with the slot it finds itself in
//! (`runForge`: `getCurrentSlot`, `lookAhead 0 current`), in which the process before may have made
//! a block already. This task makes none in that slot, unless the clock was waiting for the first
//! slot of the chain.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use dugite_consensus::EraHistory;
use dugite_ledger::eras::endorser_block::EndorserBlockSource;
use dugite_ledger::state::ledger_view::{EndorsedState, LedgerView};
use dugite_ledger::validation::Phase2Basis;
use dugite_ledger::LedgerState;
use dugite_mempool::{Chosen, Mempool};
use dugite_primitives::block::{Block, LeiosCert, Point, ProtocolVersion};
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::leios::LeiosPoint;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::Transaction;
use dugite_storage::EndorserBlocks;
use tokio::sync::{mpsc, oneshot, watch, RwLock};
use tracing::{debug, error, info};

use super::connection_lifecycle::FetchedBlock;
use super::endorser_blocks::Stored;
use super::forge_check::{BuiltOn, Elected, ForgeContext, ForgeMode, LeadershipChecks};
use super::forge_clock::SlotSignal;
use super::forge_snapshot::{forge_snapshots, horizon_at, select_time, Room, SELECT_FOR};
use super::forging_control::{ForgingControl, ForgingSession};
use super::leios::own::OwnEndorserBlock;
use super::leios::LeiosNet;
use super::pool_sync::PoolSync;
use super::visible_chain::TipLedger;

/// What the run loop stores and applies, in the order in which it came.
#[derive(Debug)]
pub(crate) enum ToApply {
    /// A peer sent it.
    Fetched(FetchedBlock),
    /// We made it.
    Own(OwnBlock),
}

#[derive(Debug)]
pub(crate) struct OwnBlock {
    pub(super) block: Block,
    /// Dropped when it is known what has become of the block.
    pub(super) processed: oneshot::Sender<()>,
}

#[cfg(test)]
impl ToApply {
    pub(super) fn fetched(self) -> FetchedBlock {
        match self {
            Self::Fetched(fetched) => fetched,
            Self::Own(own) => panic!("our own block: {own:?}"),
        }
    }
}

/// The transactions chosen for a block before its slot.
struct Prepared {
    slot: SlotNo,
    /// The block that it extends (`preparedPrevPoint`).
    parent: Point,
    transactions: Vec<Transaction>,
    /// The one that the block announces.
    endorser_block: Option<OwnEndorserBlock>,
    /// The endorser block that the block certifies. It has no transactions of its own then.
    certificate: Option<(LeiosPoint, LeiosCert)>,
}

/// An endorser block that a block of ours certifies.
struct Certified {
    point: LeiosPoint,
    certificate: LeiosCert,
    /// The ledger with its transactions. `None`: the slot began before that was made.
    after: Option<Box<EndorsedState>>,
}

/// How long the transactions of a block are looked for.
#[derive(Clone, Copy)]
enum Limit<'a> {
    /// The block is prepared: until its slot begins, the epoch change included.
    SlotBegins(&'a (dyn Fn() -> bool + Sync)),
    /// For [`Forger::select_for`], which begins when the epoch change is made.
    Unprepared,
}

/// Checks slots and makes blocks. All it reads is shared or its own.
pub(crate) struct Forger {
    pub(super) control: Arc<ForgingControl>,
    pub(super) leadership: LeadershipChecks,
    pub(super) context: ForgeContext,
    pub(super) mempool: Arc<Mempool>,
    pub(super) pool_sync: Arc<PoolSync>,
    pub(super) era_history: Arc<RwLock<EraHistory>>,
    /// A halted ledger may be on a tip that the chain has left.
    pub(super) halt: watch::Receiver<Option<String>>,
    /// The highest version this software supports, NOT the on-chain ledger version, as
    /// cardano-node's `cardanoProtocolVersion`.
    pub(super) protocol_version: ProtocolVersion,
    /// `PreparedForging` of the configuration.
    pub(super) prepares: bool,
    /// Without it no endorser block is made.
    pub(super) leios: Option<Arc<LeiosNet>>,
    prepared: Option<Prepared>,
    /// For the transactions of a block that was not prepared.
    pub(super) select_for: Duration,
    /// An epoch change takes this much longer.
    #[cfg(test)]
    pub(super) tick_takes: Duration,
    /// Runs before an endorser block is applied to a copy of the ledger.
    #[cfg(test)]
    pub(super) before_applying: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(super) panics: Arc<super::linked_task::PanicForTest>,
}

impl Forger {
    pub(super) fn new(
        control: Arc<ForgingControl>,
        context: ForgeContext,
        mempool: Arc<Mempool>,
        pool_sync: Arc<PoolSync>,
        era_history: Arc<RwLock<EraHistory>>,
        halt: watch::Receiver<Option<String>>,
        protocol_version: ProtocolVersion,
    ) -> Self {
        Self {
            control,
            leadership: LeadershipChecks::default(),
            context,
            mempool,
            pool_sync,
            era_history,
            halt,
            protocol_version,
            prepares: true,
            leios: None,
            prepared: None,
            select_for: SELECT_FOR,
            #[cfg(test)]
            tick_takes: Duration::ZERO,
            #[cfg(test)]
            before_applying: None,
            #[cfg(test)]
            panics: Arc::default(),
        }
    }

    /// Forging is disabled, or this is a relay.
    pub(super) fn does_not_forge(&mut self) {
        self.prepared = None;
        self.leadership.times.not_due();
        self.leadership.no_forging_key(&self.context.metrics);
    }

    fn count_failure(&self) {
        let failures = &self.context.metrics.forge_failures;
        failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The first `mempool` transactions that apply on `on` at `slot` and fit a block, as
    /// `implGetSnapshotFor` hands them to the forger, until `limit`. The verdict runs at `slot`,
    /// so a tx whose TTL has expired there is left out, and so is every tx spending its outputs.
    /// Those after them are for an endorser block, if it is chosen ahead: the block of a slot that
    /// has begun announces none (`Measure.zero` in `forge`).
    ///
    /// `certified`: the ledger of `on` with the endorser block that the block certifies. All
    /// transactions are for the endorser block that it announces then.
    async fn choose(
        &self,
        on: &BuiltOn,
        slot: SlotNo,
        is_tip: bool,
        limit: Limit<'_>,
        certified: Option<&EndorsedState>,
    ) -> Option<Chosen> {
        let mut base = match certified {
            Some(after) => LedgerView::endorsed(on.state(), after)?,
            None => on.view()?,
        };
        let ledger = base.state();
        // That of the state built on, as it is before the change to the epoch of `slot`
        // (`horizon_at`).
        let mut slot_config = ledger.slot_config;
        slot_config.safe_zone_horizon_slot = {
            let eras = self.era_history.read().await;
            horizon_at(&eras, ledger, slot.0)
        };
        let (basis, leaving): (Option<Phase2Basis>, HashSet<TransactionHash>) =
            self.pool_sync.for_a_block();
        // The scripts of the pool were run on the state after the competing block.
        let basis = basis.filter(|_| is_tip);
        let ticked;
        if ledger.epoch_of_slot(slot.0) > ledger.epoch.0 && !self.mempool.is_empty() {
            let Some(state) = self.in_later_epoch(on, slot, limit).await else {
                info!(
                    target: "forge",
                    slot = slot.0,
                    pooled = self.mempool.len(),
                    "The first block of an epoch has no transactions: there is no ledger state \
                     of the new epoch in time",
                );
                return Some(Chosen::default());
            };
            ticked = state;
            base = LedgerView::tip(&ticked);
        }
        let select_time = select_time(self.select_for);
        let is_over: &dyn Fn() -> bool = match limit {
            Limit::SlotBegins(begins) => begins,
            Limit::Unprepared => &select_time,
        };
        let room = match limit {
            _ if certified.is_some() => Room::EndorserBlock,
            Limit::SlotBegins(_) if self.leios.is_some() => Room::Both,
            _ => Room::Block,
        };
        Some(tokio::task::block_in_place(|| {
            forge_snapshots(
                &self.mempool,
                &base,
                &slot_config,
                slot,
                basis.as_ref(),
                // No limit on the count: the greatest prefix that the measure of a
                // block allows (`getTransactionsToForge`, ouroboros-consensus 5.5.0.0
                // `NodeKernel/Forge.hs`).
                usize::MAX,
                &leaving,
                room,
                is_over,
            )
        }))
    }

    /// The ledger of `on` after the change to the epoch of `slot`. `None` if the change is a hard
    /// fork too: no transaction in the mempool is of the new era.
    ///
    /// cardano-node waits however long this takes. If the slot begins meanwhile, a block that is
    /// being prepared has no time left for transactions then (`prepareBlock`): `None` too, so the
    /// same empty block is made without the delay. One that is not prepared looks for its
    /// transactions after the change (`forge`), and is as late as that makes it.
    async fn in_later_epoch(
        &self,
        on: &BuiltOn,
        slot: SlotNo,
        limit: Limit<'_>,
    ) -> Option<LedgerState> {
        let BuiltOn::Tip(at) = on else {
            return None;
        };
        let at = Arc::clone(at);
        #[cfg(test)]
        let tick_takes = self.tick_takes;
        let tick = move || {
            #[cfg(test)]
            std::thread::sleep(tick_takes);
            at.state.ticked_to_later_epoch(slot)
        };
        let ticked = match limit {
            Limit::SlotBegins(begins) => until(begins, tick).await??,
            Limit::Unprepared => until(&|| false, tick).await??,
        };
        ticked
            .inspect_err(|e| {
                error!(target: "forge", slot = slot.0, "The epoch change failed on a copy: {e}")
            })
            .ok()
    }

    /// What a block at `slot` on `tip` certifies, until `is_over` (`prepareBlock`): the endorser
    /// block that `tip` announces, if a header may certify it at `slot`, if we have made its
    /// certificate of the votes, if we have all of it, and if it applies to our ledger.
    ///
    /// The certificate does not wait for the ledger: if the slot begins first, the block has the
    /// certificate and nothing else (`TraceEndorserBlockCutShort`). The applying ends on its own
    /// then. cardano-node reads the endorser block before it looks at the time; here a slow disk
    /// is no reason to be late either.
    async fn certify(
        &self,
        tip: &Arc<TipLedger>,
        slot: SlotNo,
        is_over: &(dyn Fn() -> bool + Sync),
    ) -> Option<Certified> {
        let net = self.leios.as_ref()?;
        let (point, certificate) = net.to_certify(&tip.state, slot)?;
        let no_endorser_block = || {
            info!(
                target: "forge",
                slot = slot.0,
                endorser_block = %point,
                "TraceNoEndorserBlock: we do not have all of the endorser block that we could \
                 certify",
            );
        };
        // The store can be writing for a while, and if it does not answer in time, nobody knows
        // whether we could use a block with this certificate ourselves.
        let store = Arc::clone(&net.store);
        if until(is_over, move || store.is_complete(point)).await != Some(true) {
            no_endorser_block();
            return None;
        }
        let (stored, at) = (Stored(Arc::clone(&net.store)), Arc::clone(tip));
        #[cfg(test)]
        let before_applying = self.before_applying.clone();
        let apply = move || {
            #[cfg(test)]
            before_applying.inspect(|run| run());
            let Some(endorser_block) = stored.endorser_block(point)? else {
                return Ok(None);
            };
            EndorsedState::of(&at.state, &endorser_block).map(|after| Some(Box::new(after)))
        };
        let after = match until(is_over, apply).await {
            Some(Ok(Some(after))) => Some(after),
            Some(Ok(None)) => {
                no_endorser_block();
                return None;
            }
            Some(Err(why)) => {
                let why: String = why;
                error!(
                    target: "forge",
                    slot = slot.0,
                    endorser_block = %point,
                    "TraceEndorserBlockNotApplicable: not certified: {why}",
                );
                return None;
            }
            None => {
                info!(
                    target: "forge",
                    slot = slot.0,
                    endorser_block = %point,
                    "TraceEndorserBlockCutShort: the slot began before the ledger had the \
                     endorser block that we certify, so our block announces none",
                );
                None
            }
        };
        Some(Certified {
            point,
            certificate,
            after,
        })
    }

    /// If the pool leads `slot`, which has not begun, choose the transactions of the block on
    /// the tip as it is now, until `is_over` (`prepareBlock`): none if the slot has begun after
    /// all. Without `PreparedForging` the node looks no slot ahead.
    pub(super) async fn prepare(
        &mut self,
        session: &ForgingSession<'_>,
        slot: SlotNo,
        is_over: &(dyn Fn() -> bool + Sync),
    ) {
        self.prepared = None;
        if !self.prepares || self.halt.borrow().is_some() {
            return;
        }
        let Some(tip) = self.context.leads_ahead(session.credentials(), slot) else {
            return;
        };
        let parent = tip.state.tip.point.clone();
        let started = std::time::Instant::now();
        let certified = self.certify(&tip, slot, is_over).await;
        let certified_ms = started.elapsed().as_millis() as u64;
        let on = BuiltOn::Tip(tip);
        let limit = Limit::SlotBegins(is_over);
        let chosen = match &certified {
            Some(Certified { after: None, .. }) => Some(Chosen::default()),
            Some(Certified { after, .. }) => {
                self.choose(&on, slot, true, limit, after.as_deref()).await
            }
            None => self.choose(&on, slot, true, limit, None).await,
        };
        let certificate = certified.map(|c| (c.point, c.certificate));
        self.prepared = chosen.map(|chosen| {
            let Chosen {
                block: transactions,
                endorser_block,
            } = chosen;
            // Of 12 MB of transactions: not in the slot itself.
            let endorser_block =
                tokio::task::block_in_place(|| OwnEndorserBlock::of(&endorser_block));
            debug!(
                target: "forge",
                slot = slot.0,
                %parent,
                txs = transactions.len(),
                for_endorser_block = endorser_block.as_ref().map_or(0, |made| made.transactions()),
                certifies = certificate.as_ref().map(|(point, _)| point.to_string()),
                certified_ms,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Prepared the block of a slot that is about to begin",
            );
            Prepared {
                slot,
                parent,
                transactions,
                endorser_block,
                certificate,
            }
        });
    }

    /// Check whether the pool leads `wall_clock_slot`, and if so make the block. It is signed
    /// then, and has to go to the chain while `session` lasts.
    ///
    /// The sequence is that of Haskell's `NodeKernel/Forge.hs`:
    /// 1. TraceStartLeadershipCheck
    /// 2. TraceSlotIsImmutable (the chain ends with the immutable tip, which is not before
    ///    current_slot; a chain without a block is not one of these, in slot 0 either)
    /// 3. TraceBlockFromFuture (tip_slot > current_slot, strict)
    ///    3b. TraceSlotBattle (tip_slot == current_slot — peer forged at our slot first)
    /// 4. TraceBlockContext / TraceNoLedgerState (ledger state for prev-point)
    /// 5. TraceLedgerState
    /// 6. TraceNoLedgerView / TraceLedgerView (stability-window gate)
    /// 7. TraceNodeCannotForge (PraosCannotForgeKeyNotUsableYet:
    ///    wall-clock KES period < opcert start period)
    /// 8. VRF leader election: TraceNodeNotLeader / TraceNodeIsLeader.
    ///    Post-IsLeader: increment `dugite_forge_slot_battles_total` if
    ///    forge_mode is SlotBattle (Haskell has no equivalent metric —
    ///    operators infer slot battles from logs).
    /// 9. TraceForgeTickedLedgerState / TraceForgingMempoolSnapshot
    /// 10. TraceForgedBlock. The run loop does the rest: TraceAdoptedBlock /
    ///     TraceDidntAdoptBlock / TraceForgedInvalidBlock
    ///
    /// It stays with the tip it began with. If a block is adopted meanwhile, ours competes with
    /// it, as in cardano-node.
    pub(super) async fn forge(
        &mut self,
        session: &ForgingSession<'_>,
        wall_clock_slot: SlotNo,
    ) -> Option<Block> {
        #[cfg(test)]
        self.panics.in_forger();
        let prepared = self.prepared.take();
        // A halted ledger is on a tip the chain has left: forging on it
        // would extend a dead fork.
        if self.halt.borrow().is_some() {
            self.leadership.times.not_due();
            return None;
        }
        let Elected {
            slot,
            mode,
            block_number,
            prev_hash,
            epoch_nonce,
            on,
            previous_slot,
        } = self
            .leadership
            .check(&self.context, session, wall_clock_slot)
            .await?;

        // ── Step 8: applyChainTick + mempool snapshot ─────────────────────────
        // Haskell: applyChainTick → TraceForgeTickedLedgerState (Debug).
        //          getSnapshotFor → TraceForgingMempoolSnapshot (Debug).
        debug!(
            target: "forge",
            slot = slot.0,
            "TraceForgeTickedLedgerState",
        );

        // Both the era the block is stamped with and the capacity it is filled
        // to are those of the ledger TICKED to the forging slot (#1240): the
        // era a due hard fork enacts at this slot's epoch boundary, and the
        // limits that boundary adopts. Haskell ticks first (`applyChainTick`
        // in `getTickedLedgerState`) and forges in the ticked era; the
        // untouched `ledger.era` is the PREVIOUS era on the first block after a
        // due fork, and the node's own `check_block_era` rejects that tag.
        let ledger = on.state();
        let (max_block_body_size, _, _) = ledger.block_capacity_after_tick(slot.0);
        let era = ledger.era_at_slot_after_tick(slot.0);
        let protocol_version = self.protocol_version;
        let oldest_header_major = ledger.oldest_header_major_after_tick(slot.0);
        // Every node would refuse the block, this one too: mainnet's Conway blocks may name
        // one version above the chain's and no more.
        if let Some(newest) = ledger.newest_header_major_after_tick(slot.0) {
            if protocol_version.major > newest {
                self.count_failure();
                error!(
                    target: "forge",
                    slot = slot.0,
                    node_version = protocol_version.major,
                    highest_allowed = newest,
                    "Not forging: the protocol version this node names in its blocks is more \
                     than one above the chain's, and mainnet refuses such a block",
                );
                return None;
            }
        }
        // `forge` takes the prepared block if its slot and its predecessor are these.
        let fits = |p: &Prepared| p.slot == slot && p.parent == ledger.tip.point;
        let (prepared, is_prepared) = match prepared.filter(fits) {
            Some(prepared) => (prepared, true),
            None => {
                let is_tip = matches!(mode, ForgeMode::ExtendTip);
                let chosen = self
                    .choose(&on, slot, is_tip, Limit::Unprepared, None)
                    .await?;
                let prepared = Prepared {
                    slot,
                    parent: ledger.tip.point.clone(),
                    transactions: chosen.block,
                    endorser_block: None,
                    certificate: None,
                };
                (prepared, false)
            }
        };
        let Prepared {
            transactions,
            endorser_block,
            certificate,
            ..
        } = prepared;
        debug!(
            target: "forge",
            slot = slot.0,
            mempool_size = transactions.len(),
            is_prepared,
            "TraceForgingMempoolSnapshot",
        );
        let params = self.context.params;
        let config = crate::forge::BlockProducerConfig {
            protocol_version,
            oldest_header_major,
            max_block_body_size,
            era,
            slots_per_kes_period: params.slots_per_kes_period,
            // Genesis-sourced policy bound (issue #1054) — must match the
            // exact value `dugite_consensus::praos::validate_kes_period` uses
            // on the receiving side, so forge-side rejects at the same
            // boundary a peer (dugite or Haskell) would.
            max_kes_evolutions: params.max_kes_evolutions,
        };

        // The last point before a signature exists. Nothing was signed for this
        // slot, so it is not spent: replacement credentials may still check it.
        if session.superseded() {
            info!(
                target: "forge",
                slot = slot.0,
                "Forging credentials are being replaced — dropping this forge before signing",
            );
            self.leadership.last_slot = previous_slot;
            return None;
        }

        // ── Step 9: Block.forgeBlock — TraceForgedBlock ───────────────────────
        let (certifies, certificate) = certificate.unzip();
        match crate::forge::forge_announcing_block(
            session.credentials(),
            &config,
            slot,
            block_number,
            prev_hash,
            &epoch_nonce,
            transactions,
            certificate,
            endorser_block.as_ref().map(OwnEndorserBlock::announcement),
        ) {
            Ok((block, bytes)) => {
                // Peers hear of it before the block is stored.
                if let (Some(net), Some(made)) = (&self.leios, endorser_block) {
                    info!(
                        target: "forge",
                        slot = slot.0,
                        block_hash = %block.header.header_hash.to_hex(),
                        endorser_block = %made.announcement().hash.to_hex(),
                        txs = made.transactions(),
                        txs_size = made.transactions_size(),
                        "TraceForgedEndorserBlock",
                    );
                    net.announce_own(&bytes, made).await;
                }
                // Haskell: TraceForgedBlock (Info) — block has been constructed and signed.
                info!(
                    target: "forge",
                    slot = slot.0,
                    block_no = block_number.0,
                    block_hash = %block.header.header_hash.to_hex(),
                    txs = block.transactions.len(),
                    certifies = certifies.map(|point| point.to_string()),
                    is_prepared,
                    "TraceForgedBlock",
                );
                Some(block)
            }
            Err(e) => {
                self.count_failure();
                // Haskell: TraceForgeStateUpdateError (Critical) for KES key errors,
                // or general forge failure.
                error!(
                    target: "forge",
                    slot = slot.0,
                    "TraceForgeStateUpdateError: block forging failed: {e}",
                );
                None
            }
        }
    }
}

/// What `work` gives, unless `is_over` comes first: then it ends on its own.
pub(super) async fn until<T: Send + 'static>(
    is_over: &(dyn Fn() -> bool + Sync),
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let mut work = tokio::task::spawn_blocking(work);
    loop {
        match tokio::time::timeout(Duration::from_millis(2), &mut work).await {
            Ok(Ok(done)) => return Some(done),
            Ok(Err(e)) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            // The runtime ends.
            Ok(Err(_)) => return None,
            Err(_) if is_over() => return None,
            Err(_) => {}
        }
    }
}

/// The task. It ends when the node stops.
pub(super) struct ForgeTask {
    pub(super) forger: Box<Forger>,
    pub(super) clock: watch::Receiver<SlotSignal>,
    pub(super) blocks: mpsc::Sender<ToApply>,
    pub(super) shutdown: watch::Receiver<bool>,
}

impl ForgeTask {
    pub(super) async fn run(mut self) {
        let mut replaced = self.forger.control.subscribe();
        let mut ledgers = self.forger.context.ledgers.clone();
        let mut has_begun = false;
        // The slot after the last one that was checked, which was looked at ahead.
        let mut ahead: Option<SlotNo> = None;
        loop {
            let slot_began = tokio::select! {
                biased;
                _ = self.shutdown.changed() => return,
                // The run loop stops the node when the clock is gone.
                changed = self.clock.changed() => match changed {
                    Ok(()) => true,
                    Err(_) => return,
                },
                Ok(()) = replaced.changed() => false,
                Ok(()) = ledgers.changed(), if self.forger.leadership.lacks_ledger => false,
            };
            let (slot, began) = match &*self.clock.borrow_and_update() {
                SlotSignal::Slot(slot, began) => (*slot, *began),
                SlotSignal::Fatal(_) => return,
                // Without a system start there are no slots.
                SlotSignal::None | SlotSignal::Tick(_) => continue,
            };
            if !std::mem::replace(&mut has_begun, true) && began.is_none() {
                info!(
                    target: "forge",
                    slot = slot.0,
                    "No block is made in the slot in which the node has started: it may have \
                     made one before",
                );
                self.forger.leadership.last_slot = Some(slot.0);
            }
            // While our last block was being processed, this slot and more can have begun. If we
            // lead it we make its block all the same, late, and without transactions if none were
            // chosen before it began. The slots between it and the current one are lost
            // (`lookAhead (slot + 1) current` in `runForge`).
            let passed = ahead.take().filter(|ahead| slot_began && *ahead < slot);
            if let Some(passed) = passed {
                if self.check(passed, false).await.is_none() {
                    return;
                }
            }
            if slot_began {
                self.forger.leadership.times.slot_began(slot, began);
            }
            match self.check(slot, self.forger.prepares).await {
                Some(next) => ahead = next,
                None => return,
            }
        }
    }

    /// Check `slot`, make its block, and then look at the next slot if `looks_ahead`. That one is
    /// returned. `None` when the node stops.
    async fn check(&mut self, slot: SlotNo, looks_ahead: bool) -> Option<Option<SlotNo>> {
        let control = Arc::clone(&self.forger.control);
        // Held until our block is processed, so a SIGHUP that disables forging
        // is not acknowledged while a check or a block is in progress.
        let Some(session) = control.begin().await else {
            self.forger.does_not_forge();
            return Some(None);
        };
        if let Some(block) = self.forger.forge(&session, slot).await {
            self.add(block).await?;
        }
        if !looks_ahead {
            return Some(None);
        }
        let (clock, shutdown) = (&self.clock, &self.shutdown);
        let is_over =
            || clock.has_changed().unwrap_or(true) || session.superseded() || *shutdown.borrow();
        let next = SlotNo(slot.0.saturating_add(1));
        self.forger.prepare(&session, next, &is_over).await;
        Some(Some(next))
    }

    /// Give our block to the run loop, and wait until it is processed. `None` when the node
    /// stops.
    async fn add(&mut self, block: Block) -> Option<()> {
        let (processed, done) = oneshot::channel();
        let own = ToApply::Own(OwnBlock { block, processed });
        tokio::select! {
            biased;
            _ = self.shutdown.changed() => return None,
            sent = self.blocks.send(own) => sent.ok()?,
        }
        tokio::select! {
            biased;
            // Its sender is dropped.
            _ = done => Some(()),
            _ = self.shutdown.changed() => None,
        }
    }
}
