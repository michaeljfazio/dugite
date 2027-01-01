//! The leadership check of one slot: does the pool lead it, and on what is its block to be made?
//!
//! Haskell's forging thread (`forkBlockForging`, ouroboros-consensus 5.5.0.0
//! `NodeKernel/Forge.hs`) checks the slot against the selected chain and its ledger without
//! stopping whoever changes them. So does the check here: it reads the copy of the ledger at the
//! tip of the visible chain ([`super::visible_chain::TipLedgers`]).

use std::sync::Arc;

use dugite_consensus::OuroborosPraos;
use dugite_ledger::ledger_seq::LedgerSeq;
use dugite_ledger::state::header_state::HeaderClock;
use dugite_ledger::state::ledger_view::{LedgerView, ParentState};
use dugite_ledger::LedgerState;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::chain_db::SharedChainDb;
use tokio::sync::{watch, RwLock};
use tracing::{debug, error, info, warn};

use super::forge_clock::CheckTimes;
use super::forge_watch::{CannotLead, KesNotice, KesWatch, LeadChange, LeadWatch};
use super::forging_control::ForgingSession;
use super::visible_chain::{TipLedger, TipLedgers};
use super::{is_new_leadership_slot, next_forged_block_number, should_skip_forge_for_catch_up};
use crate::metrics::{KesPeriods, NodeMetrics};

/// What the leadership check of ANY slot in the forecast range reads of the ledger, for one
/// pool: a small value. Each answer comes from the ledger's own function for it, asked when
/// the facts are taken.
#[derive(Debug, Clone)]
pub(crate) struct ForgeFacts {
    pub(crate) tip: Point,
    pub(crate) block_number: BlockNo,
    pub(crate) era: Era,
    pub(crate) epoch: u64,
    /// The pool is in the ledger's pool registry. Read for the log only: the election asks
    /// the stake distribution, where a pool that has retired can still have stake.
    pub(crate) pool_registered: bool,
    clock: HeaderClock,
    /// The hard forks the ledger knows of, with the epochs that begin with them.
    forks: Vec<(Era, u64)>,
    in_epoch: LeadershipFacts,
    /// After the boundary into the next epoch.
    next_epoch: LeadershipFacts,
}

/// What the leader election of a slot is computed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeadershipFacts {
    pub(crate) epoch_nonce: Hash32,
    pub(crate) pool_stake: u64,
    pub(crate) total_active_stake: u128,
}

impl ForgeFacts {
    pub(crate) fn of(ls: &LedgerState, pool_id: &Hash28) -> Self {
        // The epoch nonce and the pool distribution are the same for all slots of an epoch.
        let leadership_in = |epoch| {
            let slot = ls.first_slot_of_epoch(epoch);
            let (pool_stake, total_active_stake) = ls.pool_distribution_for_slot(slot, pool_id);
            LeadershipFacts {
                epoch_nonce: ls.epoch_nonce_for_slot(slot),
                pool_stake,
                total_active_stake,
            }
        };
        ForgeFacts {
            tip: ls.tip.point.clone(),
            block_number: ls.current_block_number(),
            era: ls.era,
            epoch: ls.epoch.0,
            pool_registered: ls.certs.pool_params.contains_key(pool_id),
            clock: HeaderClock::of(ls),
            forks: ls.known_forks(),
            in_epoch: leadership_in(ls.epoch.0),
            next_epoch: leadership_in(ls.epoch.0.saturating_add(1)),
        }
    }

    pub(crate) fn epoch_of_slot(&self, slot: u64) -> u64 {
        self.clock.epoch_of_slot(SlotNo(slot)).0
    }

    /// [`LedgerState::era_at_slot_after_tick`].
    pub(crate) fn era_at_slot(&self, slot: u64) -> Era {
        let epoch = self.epoch_of_slot(slot);
        if epoch <= self.epoch {
            return self.era;
        }
        let due = self.forks.iter().take_while(|(_, at)| *at <= epoch).last();
        due.map_or(self.era, |(era, _)| *era)
    }

    /// [`LedgerState::epoch_nonce_for_slot`] and [`LedgerState::pool_distribution_for_slot`]
    /// (Haskell's `protocolLedgerView` of the forecast ledger). In the next epoch they are what
    /// its boundary will adopt: the nonce of `TICKN`, and `mark`, which becomes `set`. Further
    /// ahead the ledger can forecast neither and answers as for its own epoch.
    pub(crate) fn leadership_at(&self, slot: u64) -> &LeadershipFacts {
        if self.epoch_of_slot(slot) == self.epoch.saturating_add(1) {
            &self.next_epoch
        } else {
            &self.in_epoch
        }
    }
}

/// The genesis constants the check reads.
#[derive(Debug, Clone, Copy)]
pub(super) struct ForgeParams {
    security_param: u64,
    active_slot_coeff_rational: (u64, u64),
    pub(super) slots_per_kes_period: u64,
    pub(super) max_kes_evolutions: u64,
}

/// What the check reads of the node. All of it is shared: it borrows nothing of the `Node`.
pub(crate) struct ForgeContext {
    pub(super) ledgers: watch::Receiver<TipLedgers>,
    ledger_seq: Arc<RwLock<LedgerSeq>>,
    chain_db: Arc<SharedChainDb>,
    pub(super) metrics: Arc<NodeMetrics>,
    pub(super) params: ForgeParams,
}

/// The ledger that a block is made on.
pub(super) enum BuiltOn {
    /// A tip of the visible chain, the one now or the one before it.
    Tip(Arc<TipLedger>),
    /// The state before that tip, which no copy was made of.
    Rebuilt(Arc<TipLedger>, Box<ParentState>),
}

impl BuiltOn {
    /// Everything but the UTxO.
    pub(super) fn state(&self) -> &LedgerState {
        match self {
            Self::Tip(at) => &at.state,
            Self::Rebuilt(_, parent) => parent.state(),
        }
    }

    /// `None` if the state was not rebuilt from the tip's.
    pub(super) fn view(&self) -> Option<LedgerView<'_>> {
        match self {
            Self::Tip(at) => Some(LedgerView::tip(&at.state)),
            Self::Rebuilt(tip, parent) => LedgerView::parent(&tip.state, parent),
        }
    }
}

/// The pool leads the slot: what its block is made on.
pub(crate) struct Elected {
    pub(crate) slot: SlotNo,
    pub(crate) mode: ForgeMode,
    pub(crate) block_number: BlockNo,
    pub(crate) prev_hash: Hash32,
    pub(crate) epoch_nonce: Hash32,
    /// The ledger at the block's predecessor.
    pub(super) on: BuiltOn,
    /// [`LeadershipChecks::last_slot`] before this check, to give the slot back with.
    pub(crate) previous_slot: Option<u64>,
}

/// Selects whether the forge attempt is extending the current tip or
/// producing a competing block at the same slot as an existing tip
/// (Haskell's `mkCurrentBlockContext` LT vs EQ branches).
///
/// In `ExtendTip` the block number is `tip.block_no + 1` and the
/// previous-hash is the tip's own header hash. In `SlotBattle` the
/// block number is the tip's own block number (NOT incremented) and
/// the previous-hash is the tip's parent — both values carried in
/// the variant so the rest of the forge path stays uniform.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ForgeMode {
    /// Normal case: forge on top of the current tip.
    ExtendTip,
    /// Slot-battle case: a peer's block is already at our wall-clock slot.
    /// Forge a competing block parented at the tip's parent.
    SlotBattle {
        block_number: BlockNo,
        prev_hash: Hash32,
    },
}

/// What the leadership checks of this process remember from one slot to the next.
#[derive(Default)]
pub(crate) struct LeadershipChecks {
    /// The last slot the forger ran a leadership check for.
    ///
    /// Haskell's forging loop (`NodeKernel.forkBlockForging`) is a `Watcher`
    /// on the current-slot variable (`knownSlotWatcher`, `blockUntilChanged`):
    /// it runs once per slot CHANGE, and that variable never decreases. A tick
    /// timer has neither property, so [`Self::check`] enforces it
    /// here: at most one leadership check per slot, and none for a slot at or
    /// before this one. Without it a process stall let the forger re-enter the
    /// same slot dozens of times and sign several distinct blocks for it with
    /// one key.
    pub(crate) last_slot: Option<u64>,
    /// How late the checks are. Measured, never read for a decision.
    pub(crate) times: CheckTimes,
    /// There was no copy of a ledger to check the last slot with, so it was not checked.
    pub(super) lacks_ledger: bool,
    /// Whether the forge has said that our chain is too far behind the clock for a
    /// ledger view. Cleared once our tip is back in range.
    pub(crate) no_ledger_view_reported: bool,
    /// The era for which the forge has last said that it makes no blocks: one before Babbage,
    /// or a tip's era that is more than one hard fork behind the slot's.
    no_forge_era_logged: Option<Era>,
    /// What was last said of the KES key's periods.
    kes: KesWatch,
    /// Why the pool cannot lead, as last said.
    lead: LeadWatch,
}

impl LeadershipChecks {
    /// The node has no forging key: it shows no KES periods, and nothing is said of any.
    pub(crate) fn no_forging_key(&mut self, metrics: &NodeMetrics) {
        metrics.kes.set(None);
        self.kes.forget();
    }

    #[cfg(test)]
    pub(crate) fn kes_notice(&self) -> Option<KesNotice> {
        self.kes.last()
    }

    #[cfg(test)]
    pub(crate) fn cannot_lead(&self) -> Option<CannotLead> {
        self.lead.last()
    }

    /// The KES periods of `slot` go to the metrics, and to the log when a line is due.
    ///
    /// By the wall clock alone, so also while the chain is behind it: the key runs out
    /// whether or not the node is in sync. cardano-node traces its forge state info in every
    /// slot whose check gets as far as the key (`NodeKernel/Forge.hs`, `updateForgeState`).
    fn watch_kes(&mut self, ctx: &ForgeContext, session: &ForgingSession<'_>, slot: u64) {
        let creds = session.credentials();
        let kes = KesPeriods::at(
            slot,
            ctx.params.slots_per_kes_period,
            creds.opcert_kes_period,
            ctx.params.max_kes_evolutions,
        );
        ctx.metrics.kes.set(kes);
        let Some(kes) = kes else {
            return;
        };
        let Some(notice) = self.kes.observe(&kes, tokio::time::Instant::now()) else {
            return;
        };
        let (current, start, expiry) = (kes.current, kes.start, kes.expiry);
        let pool_id = &creds.pool_id;
        match notice {
            // cardano-node: `TraceNodeCannotForge` and `TraceForgeStateUpdateError` are
            // Error and Critical (`Tracing/Consensus.hs` L1747-1748).
            KesNotice::NotYetValid => error!(
                target: "forge",
                current_kes_period = current,
                opcert_start_kes_period = start,
                %pool_id,
                "TraceNodeCannotForge: PraosCannotForgeKeyNotUsableYet — no block is forged: \
                 the operational certificate starts in KES period {start} and the current one \
                 is {current}. Forging starts by itself in that period. If the certificate was \
                 issued with a wrong --kes-period, issue it again with --kes-period {current}",
            ),
            KesNotice::Expired => error!(
                target: "forge",
                current_kes_period = current,
                opcert_start_kes_period = start,
                opcert_expiry_kes_period = expiry,
                %pool_id,
                "TraceNodeCannotForge: KES key expired — no block is forged (the key's last \
                 period was {}, the current one is {current}). Make a new KES key, issue a new \
                 operational certificate with --kes-period {current}, put both in place and \
                 send SIGHUP",
                expiry.saturating_sub(1),
            ),
            // An Alert in cardano-node (`Tracing/KESInfo.hs` L231-232). Nothing fails yet.
            KesNotice::LastPeriod => warn!(
                target: "forge",
                current_kes_period = current,
                opcert_expiry_kes_period = expiry,
                %pool_id,
                "The KES key is in its LAST period: from KES period {expiry} on no block is \
                 forged. Make a new KES key and a new operational certificate now",
            ),
            KesNotice::ExpiresSoon { remaining } => warn!(
                target: "forge",
                current_kes_period = current,
                remaining_kes_periods = remaining,
                opcert_expiry_kes_period = expiry,
                %pool_id,
                "The KES key expires in {remaining} KES periods: from KES period {expiry} on \
                 no block is forged. Make a new KES key and a new operational certificate",
            ),
        }
    }

    /// Says once why the pool can lead no slot, and again when the reason changes.
    fn watch_lead(&mut self, reason: Option<CannotLead>, pool_id: &Hash28, slot: u64, epoch: u64) {
        match self.lead.observe(reason) {
            Some(LeadChange::Cannot(reason)) => info!(
                target: "forge",
                slot,
                epoch,
                %pool_id,
                "No block will be forged: {}. The leadership checks go on, and this is said \
                 again only when the reason changes",
                reason.text(),
            ),
            Some(LeadChange::CanAgain) => info!(
                target: "forge",
                slot,
                epoch,
                %pool_id,
                "The pool has stake in this epoch's distribution: it can lead slots again",
            ),
            None => {}
        }
    }

    /// Steps 1 to 8 of [`super::forge_task::Forger::forge`] for `wall_clock_slot`. `None`: no block is
    /// to be made in it. The log and the metrics say why.
    pub(crate) async fn check(
        &mut self,
        ctx: &ForgeContext,
        session: &ForgingSession<'_>,
        wall_clock_slot: SlotNo,
    ) -> Option<Elected> {
        let creds = session.credentials();
        let current_slot = wall_clock_slot.0;
        self.watch_kes(ctx, session, current_slot);

        // ── Catch-up gate ─────────────────────────────────────────────────────
        // Skip the leadership check entirely while the wall-clock slot is
        // outside the forecast range of our OWN tip. Haskell's forge loop leaves
        // at `TraceNoLedgerView` there (step 5 below); logging
        // TraceStartLeadershipCheck + TraceNoLedgerView every second during a
        // multi-day bulk sync is noise. No peer-reported tip takes part: a
        // peer's ChainSync `Tip` is unvalidated, and Haskell's forge loop reads
        // none (see `should_skip_forge_for_catch_up`). The first such slot says
        // why no block is made, once until our tip is back in range.
        let stability_window = dugite_consensus::stability_window_slots(
            ctx.params.security_param,
            ctx.params.active_slot_coeff_rational,
        );
        // One look, at the ChainDB and the copy that belongs to its visible tip.
        let (immutable_tip, visible_tip, ledgers) = {
            let db = ctx.chain_db.read().await;
            let ledgers = ctx.ledgers.borrow().clone();
            (db.get_immutable_tip(), db.visible_tip(), ledgers)
        };
        // The credentials are being replaced: this forger is the one Haskell
        // cancels. The slot is checked with the new ones, if any.
        if session.superseded() {
            return None;
        }
        let newest = ledgers.newest.as_ref();
        let own_tip = newest.map_or(&visible_tip, |at| &at.state.tip.point);
        let own_tip_slot = own_tip.slot().map(|s| s.0);
        let behind = should_skip_forge_for_catch_up(own_tip_slot, current_slot, stability_window);
        self.lacks_ledger = newest.is_none();
        // For the log only: the origin is not a block in slot 0.
        let tip_slot = own_tip_slot.unwrap_or(0);
        if behind {
            self.times.not_due();
            if !std::mem::replace(&mut self.no_ledger_view_reported, true) {
                error!(
                    target: "forge",
                    current_slot,
                    tip_slot,
                    lag_slots = current_slot.saturating_sub(tip_slot),
                    stability_window,
                    "TraceNoLedgerView: our chain is too far behind the clock to forecast a \
                     ledger view, so no block is forged until it catches up",
                );
            }
            return None;
        };
        self.no_ledger_view_reported = false;
        let Some(tip_ledger) = newest else {
            // Forging has just begun, or we have only now come this near to the clock: the
            // copy is about to be made.
            self.times.not_due();
            debug!(target: "forge", current_slot, "No copy of the ledger yet");
            return None;
        };
        // The walk over the pools for the facts is only made in range.
        let facts = ForgeFacts::of(&tip_ledger.state, &creds.pool_id);

        // ── Once per slot ────────────────────────────────────────────────────
        // Every forge entry passes here. Haskell runs the forge once per slot
        // CHANGE of a slot variable that never goes backwards; this is that
        // rule for a caller that can arrive more than once in a slot (a tick
        // timer after a stall, two ticks inside one slot) or with an older one
        // (a wall clock stepped back). The slot is recorded before the leadership
        // check runs, so a slot that exits at one of the steps below is spent, as
        // in Haskell (`exitEarly` ends that slot's forge). The silent catch-up gate
        // ABOVE does not spend it, deliberately: no check ran, and it only spares
        // the log the `TraceStartLeadershipCheck` + `TraceNoLedgerView` pair that
        // Haskell emits for every slot of a stale tip.
        if !is_new_leadership_slot(self.last_slot, current_slot) {
            // A slot at or before the last checked one: the strict-increase rule that
            // realises Haskell's "the current slot never decreases". The rewind itself
            // is reported (and a large one made fatal) by the forge clock.
            debug!(
                target: "forge",
                current_slot,
                last_checked = ?self.last_slot,
                "Forge: slot already checked — skipping",
            );
            return None;
        }
        // Our headers are Praos headers. Shelley to Alonzo have TPraos ones, and Byron is
        // signed by its genesis delegates: such a block would be refused by everyone. Said
        // once per era, not in every slot.
        let era = facts.era_at_slot(current_slot);
        if era < Era::Babbage {
            self.times.not_due();
            if self.no_forge_era_logged.replace(era) != Some(era) {
                warn!(
                    target: "forge",
                    %era,
                    "Not forging: dugite makes blocks from the Babbage era on, and the chain is \
                     in {era}. Forging starts by itself when the chain gets there"
                );
            }
            return None;
        }
        // The ledger view of a slot past the end of the tip's era is the NEXT era's, whatever
        // the ticked era is: "we assume that we only ever have to translate to the /next/ era"
        // (ouroboros-consensus 5.5.0.0, `HardFork/Combinator/Ledger.hs` L569-577 and L605-619).
        // The leader proof is of the view's era, and `hardForkForgeBlock` needs it to be the
        // ticked ledger's (`Forging.hs` L320-326, `mustMatchNS "IsLeader"`). So cardano-node
        // makes no block when a tick crosses more than one hard fork, and refuses one made
        // (`HardForkEnvelopeErrWrongEra`). From a Byron tip that is every era dugite makes
        // blocks in.
        if era.to_era_index() > facts.era.to_era_index() + 1 {
            let tip_era = facts.era;
            self.times.not_due();
            if self.no_forge_era_logged.replace(tip_era) != Some(tip_era) {
                warn!(
                    target: "forge",
                    %tip_era,
                    %era,
                    "Not forging: the slot is more than one hard fork past the chain's tip, and \
                     there is no ledger view for that. Forging starts by itself when the chain \
                     gets to the era before the slot's"
                );
            }
            return None;
        }
        let previous_leadership_slot = self.last_slot.replace(current_slot);
        let check_time = self.times.check_begins(current_slot);
        ctx.metrics
            .record_leadership_check(check_time.delay, check_time.missed);
        if check_time.missed > 0 {
            info!(
                target: "forge",
                current_slot,
                missed = check_time.missed,
                "Slots went by without a leadership check: the node was busy",
            );
        }

        // ── Step 1: TraceStartLeadershipCheck ────────────────────────────────
        // Haskell emits this Info trace at the start of every slot tick,
        // before any early-exit checks (we only suppress it during catch-up
        // to avoid log spam — see the gate above).
        info!(
            target: "forge",
            current_slot,
            pool_id = %creds.pool_id,
            delay_ms = check_time.delay.map(|d| d.as_millis() as u64),
            "TraceStartLeadershipCheck",
        );

        // ── Step 2: TraceSlotIsImmutable ──────────────────────────────────────
        // `mkCurrentBlockContext` (ouroboros-consensus 5.5.0.0 `NodeKernel/Forge.hs` L212-261)
        // for a chain fragment without a block. Anchored at genesis it is the empty chain: the
        // first block is made on it in ANY slot, slot 0 as well. Anchored at a block, the
        // immutable tip, that block's slot has to be before the current one.
        //
        // The fragment is empty when the chain ends with the immutable tip, whether or not the
        // VolatileDB still has a copy of that block.
        let ends_immutable = facts.tip == immutable_tip.point;
        if ends_immutable && own_tip_slot.is_some_and(|slot| slot >= current_slot) {
            error!(
                target: "forge",
                current_slot,
                immutable_tip = %immutable_tip.point,
                immutable_tip_block_no = immutable_tip.block_number.0,
                "TraceSlotIsImmutable: the immutable tip is not before the current slot — \
                 skipping forge",
            );
            return None;
        }

        // ── Step 3: TraceBlockFromFuture / slot-battle classification ─────────
        // The same function for a chain fragment with a block:
        //   - tipSlot < currentSlot  → forge on top of tip (normal)
        //     bcBlockNo = tip.block_no + 1, bcPrevPoint = tip.point
        //   - tipSlot > currentSlot  → TraceBlockFromFuture (Error) + exitEarly
        //   - tipSlot == currentSlot → forge a *competing* block (slot battle):
        //     bcBlockNo = tip.block_no, bcPrevPoint = AF.headPoint c'
        //     (the head of the chain fragment EXCLUDING the tip — i.e. the
        //     parent of the current tip). The two blocks share the same
        //     slot, block_no and parent; chain selection's VRF tiebreaker
        //     (RestrictedVRFTiebreaker 5 in Conway with slotDist=0) decides
        //     the winner deterministically by the smaller raw VRF output.
        //     A Byron boundary block in the current slot gets a successor instead. That
        //     cannot come up here: from a Byron tip no slot gets past the era checks above.
        //
        // The forge mode determines `bcBlockNo` and `bcPrevHash` for the
        // rest of this function. The KES signature, VRF leader check, body
        // hash, header hash, etc. are all computed on whichever values this
        // step selects.
        // At the origin there is no block to compete with, in slot 0 either.
        let tip_against_slot =
            own_tip_slot.map_or(std::cmp::Ordering::Less, |slot| slot.cmp(&current_slot));
        let forge_mode = match tip_against_slot {
            std::cmp::Ordering::Greater => {
                error!(
                    target: "forge",
                    current_slot,
                    tip_slot,
                    "TraceBlockFromFuture: chain tip is ahead of current slot — skipping forge",
                );
                return None;
            }
            std::cmp::Ordering::Equal => {
                let (Some(tip_hash), Some(prev_hash)) = (facts.tip.hash(), tip_ledger.prev_hash)
                else {
                    error!(
                        target: "forge",
                        current_slot,
                        tip = %facts.tip,
                        "TraceNoLedgerState: the block to compete with is not stored — \
                         skipping forge",
                    );
                    return None;
                };
                // The competing block uses the SAME block_no as the existing
                // tip and points at the SAME parent (tip.prev_hash).
                //
                // Note: the `dugite_forge_slot_battles_total` counter is
                // incremented LATER, after the VRF leader check passes (see
                // post-TraceNodeIsLeader gate below). Incrementing here
                // would over-count by an order of magnitude — on a healthy
                // chain a peer's block lands at our wall-clock on most
                // slots, but we only "battle" when we are also elected
                // leader for that same slot.
                info!(
                    target: "forge",
                    current_slot,
                    tip_slot,
                    competing_with = %tip_hash.to_hex(),
                    block_no = facts.block_number.0,
                    parent_hash = %prev_hash.to_hex(),
                    "TraceSlotBattle: forging competing block — same slot, same \
                     block_no, same parent as existing tip",
                );
                ForgeMode::SlotBattle {
                    block_number: facts.block_number,
                    prev_hash,
                }
            }
            std::cmp::Ordering::Less => ForgeMode::ExtendTip,
        };
        let next_slot = wall_clock_slot;

        // ── Step 4: TraceBlockContext / TraceNoLedgerState ───────────────────
        // Haskell: `ChainDB.withReadOnlyForkerAtPoint bcPrevPoint`:
        // if prev-point is no longer on the selected chain → TraceNoLedgerState (Error) + exitEarly.
        // cardano-node builds on the tip of its current chain, which is validated to its end
        // (`mkCurrentBlockContext`, NodeKernel/Forge.hs L212-258, ouroboros-consensus 5.5.0.0).
        // Ours is the visible one, and the copy of the ledger is changed with it. Only when the
        // visible chain is cut back, to where the scripts have been run or below a refused
        // block, is there no copy for its tip. The maintenance tick sees to it that this ends
        // (`check_visible_chain`).
        //
        // While a block is being applied, however long that takes, the visible chain still ends
        // at its predecessor, and a block of ours is made there, as in cardano-node.
        if visible_tip != facts.tip {
            ctx.metrics
                .forge_slots_missed_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            error!(
                target: "forge",
                current_slot,
                %visible_tip,
                ledger_tip = %facts.tip,
                "TraceNoLedgerState: there is no ledger state for the tip of the validated chain — \
                 skipping forge",
            );
            return None;
        }
        debug!(
            target: "forge",
            current_slot,
            tip_slot,
            prev_point = %facts.tip,
            "TraceBlockContext",
        );

        debug!(
            target: "forge",
            current_slot,
            tip_slot,
            "TraceLedgerState",
        );

        // ── Step 5: TraceNoLedgerView / TraceLedgerView ───────────────────────
        // Haskell: `forecastFor` fails when currentSlot >= succWithOrigin(tip) +
        // stabilityWindow, stabilityWindow = ceil(3 * k / f) (129 600 slots,
        // 36 hours, on preview/mainnet). This is the ONLY stale-tip gate in the
        // Haskell forge loop. The silent catch-up gate above applies the same
        // predicate to the same snapshot, so this arm is kept for the trace.
        // matches Haskell TraceNoLedgerView
        if should_skip_forge_for_catch_up(own_tip_slot, current_slot, stability_window) {
            error!(
                target: "forge",
                current_slot,
                tip_slot,
                lag_slots = current_slot.saturating_sub(tip_slot),
                stability_window,
                "TraceNoLedgerView: chain tip too far behind for ledger view forecast — skipping forge",
            );
            return None;
        }
        debug!(
            target: "forge",
            current_slot,
            tip_slot,
            stability_window,
            "TraceLedgerView",
        );

        // ── Step 5b: TraceNodeCannotForge (PraosCannotForgeKeyNotUsableYet) ───
        // Haskell `praosCheckCanForge` (Protocol/Praos.hs) emits this before the
        // VRF leader check whenever the wall-clock KES period is *earlier* than
        // the operational certificate's `c0` (start period). The KES key is
        // valid but not yet usable — most commonly because a freshly issued
        // OCert was published with `c0` set to the next period to support
        // graceful key rotation.
        //
        // Forging in this state would produce a KES signature with relative
        // evolution clamped to 0, which the Haskell verifier *also* clamps
        // to 0 — but that is a wire-format coincidence; semantically the
        // certificate has not begun yet and the block must not be produced.
        // Skipping here matches `checkShouldForge` returning `CannotForge`
        // (Praos/Block/Forging.hs:200).
        let current_slot_kes_period = current_slot / ctx.params.slots_per_kes_period;
        if current_slot_kes_period < creds.opcert_kes_period {
            // The error for the operator is `watch_kes`'s, at a bounded rate.
            debug!(
                target: "forge",
                current_slot,
                wall_clock_kes_period = current_slot_kes_period,
                opcert_kes_period = creds.opcert_kes_period,
                pool_id = %creds.pool_id,
                "TraceNodeCannotForge: PraosCannotForgeKeyNotUsableYet — \
                 wall-clock KES period precedes operational certificate start period",
            );
            return None;
        }

        // ── Step 5c: TraceNodeCannotForge (KES key expired) ───────────────────
        // Upper-bound mirror of the 5b gate above (issue #1054). Haskell's
        // `HotKey.evolveKey` classifies the target period against
        // `[c0, c0 + maxKESEvolutions)`; once the wall clock moves past the
        // end of that window it POISONS the key (`forgetSignKeyKES`) and
        // every subsequent `checkShouldForge` call short-circuits
        // `KESKeyAlreadyPoisoned` — zero further blocks, permanently, without
        // even attempting VRF leader election. Checking here — before the VRF
        // leader check and before calling `forge_block` — matches that: a
        // wedged forger fails fast every slot instead of only when a VRF-won
        // slot happens to reach `forge_block`'s own bounds check.
        //
        // `ctx.params.max_kes_evolutions` is the SAME genesis-sourced
        // value threaded into `BlockProducerConfig::max_kes_evolutions` below
        // and used by `dugite_consensus::praos::validate_kes_period` on the
        // receiving side — same bound, same `>=` comparison, so a block
        // dugite forges is exactly one dugite (and Haskell) would accept.
        let kes_evolutions = current_slot_kes_period.saturating_sub(creds.opcert_kes_period);
        if kes_evolutions >= ctx.params.max_kes_evolutions {
            // Never usable again under this certificate (`poisonState`).
            creds.kes_skey.erase();
            // The error for the operator is `watch_kes`'s, at a bounded rate.
            debug!(
                target: "forge",
                current_slot,
                wall_clock_kes_period = current_slot_kes_period,
                opcert_kes_period = creds.opcert_kes_period,
                kes_evolutions,
                max_kes_evolutions = ctx.params.max_kes_evolutions,
                pool_id = %creds.pool_id,
                "TraceNodeCannotForge: KES key expired — cannot forge until the KES key is \
                 rotated and a new operational certificate is issued",
            );
            return None;
        }

        // At every leadership check, not only when a block is signed, so that the key of
        // a period that is over does not stay in memory until the next elected slot
        // (`updateForgeState`, which calls `HotKey.evolve` on every slot).
        if let Err(e) = u32::try_from(kes_evolutions)
            .map_err(anyhow::Error::from)
            .and_then(|period| Ok(creds.kes_skey.evolve(period)?))
        {
            error!(
                target: "forge",
                current_slot,
                pool_id = %creds.pool_id,
                "TraceForgeStateUpdateError: the KES key cannot move to the current period: {e}",
            );
            return None;
        }

        // ── Extract ledger values needed for the forge attempt ────────────────
        let (block_number, prev_hash) = match forge_mode {
            ForgeMode::ExtendTip => {
                let bn = next_forged_block_number(&facts.tip, facts.block_number);
                let ph = facts.tip.hash().copied().unwrap_or(Hash32::ZERO);
                (bn, ph)
            }
            ForgeMode::SlotBattle {
                block_number,
                prev_hash,
            } => (block_number, prev_hash),
        };

        // What the leader check reads: the epoch nonce and the pool distribution, both
        // forecast to the forge slot.
        //
        // Before the ledger has crossed the boundary into the slot's epoch, the nonce and the
        // distribution are the ones that the boundary will adopt (`ForgeFacts::leadership_at`).
        // The ledger's own would be the epoch before's: a wrong VRF input, and stake that is
        // two epochs old.
        let leadership = |facts: &ForgeFacts| {
            let at = *facts.leadership_at(next_slot.0);
            if at.pool_stake == 0 && at.total_active_stake == 0 {
                debug!(
                    target: "forge",
                    pool_id = %creds.pool_id,
                    forge_epoch = facts.epoch_of_slot(next_slot.0),
                    ledger_epoch = facts.epoch,
                    "Forge: skipping — no usable stake snapshot available for forge slot"
                );
            }
            at
        };
        // In a slot battle all of this belongs to the state of the PARENT, as Haskell reads it
        // from a forker at `bcPrevPoint` (NodeKernel/Forge.hs L81-115).
        let (on, leads_by) = match forge_mode {
            ForgeMode::ExtendTip => (BuiltOn::Tip(tip_ledger.clone()), leadership(&facts)),
            ForgeMode::SlotBattle { .. } => {
                let on = ctx
                    .slot_battle_parent(next_slot, &prev_hash, &ledgers)
                    .await?;
                let leads_by = leadership(&ForgeFacts::of(on.state(), &creds.pool_id));
                (on, leads_by)
            }
        };
        let LeadershipFacts {
            epoch_nonce,
            pool_stake,
            total_active_stake,
        } = leads_by;

        // cardano-node traces `TraceNodeNotLeader` in every such slot and gives no reason.
        let cannot_lead = CannotLead::of(pool_stake, total_active_stake, facts.pool_registered);
        self.watch_lead(
            cannot_lead,
            &creds.pool_id,
            next_slot.0,
            facts.epoch_of_slot(next_slot.0),
        );
        if pool_stake == 0 || total_active_stake == 0 {
            // Log periodically so the operator knows stake hasn't activated yet.
            if next_slot.0.is_multiple_of(100) {
                debug!(
                    target: "forge",
                    slot = next_slot.0,
                    pool_id = %creds.pool_id,
                    pool_stake,
                    "Forge: pool has zero relative stake in 'set' snapshot — waiting for delegation"
                );
            }
            return None;
        }

        // ── Step 6: checkShouldForge — VRF leader election ───────────────────
        // Haskell: checkIsLeader → VRF leader election.
        // Not leader → TraceNodeNotLeader (Info) + exitEarly.
        // (KES update and KES-period usability checks are also inside
        // checkShouldForge but are handled inside forge_block below.)
        ctx.metrics
            .leader_checks_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let is_leader = crate::forge::check_slot_leadership(
            creds,
            next_slot,
            &epoch_nonce,
            pool_stake,
            total_active_stake,
            ctx.params.active_slot_coeff_rational,
        );

        let relative_stake_display = if total_active_stake > 0 {
            pool_stake as f64 / total_active_stake as f64
        } else {
            0.0
        };

        if !is_leader {
            ctx.metrics
                .leader_checks_not_elected
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            info!(
                target: "forge",
                slot = next_slot.0,
                pool_id = %creds.pool_id,
                stake = format_args!("{relative_stake_display:.6}"),
                "TraceNodeNotLeader",
            );
            return None;
        }

        // ── Step 7: TraceNodeIsLeader ─────────────────────────────────────────
        info!(
            target: "forge",
            slot = next_slot.0,
            pool_id = %creds.pool_id,
            stake = format_args!("{relative_stake_display:.6}"),
            "TraceNodeIsLeader",
        );

        // Slot-battle counter: increment only when we (a) passed the VRF
        // leader check AND (b) classified the forge as a slot battle in
        // mkCurrentBlockContext. This is the operationally-meaningful
        // semantic — "slots where I was elected leader AND a peer had
        // already filled my slot." Haskell does not expose a corresponding
        // metric (operators infer slot battles from logs), but exposing it
        // here gives us direct visibility into the rare event.
        if matches!(forge_mode, ForgeMode::SlotBattle { .. }) {
            ctx.metrics
                .forge_slot_battles_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        Some(Elected {
            slot: next_slot,
            mode: forge_mode,
            block_number,
            prev_hash,
            epoch_nonce,
            on,
            previous_slot: previous_leadership_slot,
        })
    }
}

impl ForgeContext {
    pub(super) fn new(
        ledgers: watch::Receiver<TipLedgers>,
        ledger_seq: Arc<RwLock<LedgerSeq>>,
        chain_db: Arc<SharedChainDb>,
        metrics: Arc<NodeMetrics>,
        consensus: &OuroborosPraos,
    ) -> Self {
        ForgeContext {
            ledgers,
            ledger_seq,
            chain_db,
            metrics,
            params: ForgeParams {
                security_param: consensus.security_param,
                active_slot_coeff_rational: consensus.active_slot_coeff_rational,
                slots_per_kes_period: consensus.slots_per_kes_period,
                max_kes_evolutions: consensus.max_kes_evolutions,
            },
        }
    }

    /// The state before the newest tip, for a block that competes with it: Haskell's forker at
    /// `bcPrevPoint` (NodeKernel/Forge.hs L81-115). It is that of the tip before, or after a fork
    /// switch or a start the one that undoing the newest block gives. `None`, with
    /// `TraceNoLedgerState`, when the LedgerSeq cannot give the state of `prev_hash`.
    pub(super) async fn slot_battle_parent(
        &self,
        slot: SlotNo,
        prev_hash: &Hash32,
        ledgers: &TipLedgers,
    ) -> Option<BuiltOn> {
        let is_parent = |at: &&Arc<TipLedger>| at.state.tip.point.hash() == Some(prev_hash);
        if let Some(before) = ledgers.before.as_ref().filter(is_parent) {
            return Some(BuiltOn::Tip(Arc::clone(before)));
        }
        let tip = ledgers.newest.as_ref()?;
        let started = std::time::Instant::now();
        let parent = {
            let seq = self.ledger_seq.read().await;
            tokio::task::block_in_place(|| ParentState::rebuild(&seq))
        };
        let on = parent.map(|parent| BuiltOn::Rebuilt(Arc::clone(tip), Box::new(parent)));
        // The LedgerSeq goes with the live ledger, which may have moved on.
        let on = on.filter(|on| {
            let at = &on.state().tip.point;
            // The first block of a chain names no block, or the genesis hash.
            let is_parent = at.denotes_origin() || at.hash() == Some(prev_hash);
            is_parent && on.view().is_some()
        });
        if on.is_none() {
            // Expected for a while after a restart, a re-anchor or catching up.
            warn!(
                target: "forge",
                current_slot = slot.0,
                parent_hash = %prev_hash.to_hex(),
                "TraceNoLedgerState: no ledger state for the parent of the competing block — \
                 skipping this slot battle",
            );
        }
        debug!(
            target: "forge",
            slot = slot.0,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Rebuilt the ledger state of the competing block's parent",
        );
        on
    }

    /// Whether the pool will lead `slot`, by the newest tip as it is now, and the ledger there.
    /// Nothing is counted or logged, and nothing is decided by it: the slot is checked when it
    /// begins.
    pub(super) fn leads_ahead(
        &self,
        creds: &crate::forge::BlockProducerCredentials,
        slot: SlotNo,
    ) -> Option<Arc<TipLedger>> {
        let on = self.ledgers.borrow().newest.clone()?;
        let facts = ForgeFacts::of(&on.state, &creds.pool_id);
        if facts.tip.slot().is_some_and(|tip| tip >= slot)
            || facts.era_at_slot(slot.0) < Era::Babbage
        {
            return None;
        }
        let at = facts.leadership_at(slot.0);
        let leads = at.pool_stake > 0
            && crate::forge::check_slot_leadership(
                creds,
                slot,
                &at.epoch_nonce,
                at.pool_stake,
                at.total_active_stake,
                self.params.active_slot_coeff_rational,
            );
        leads.then_some(on)
    }
}
