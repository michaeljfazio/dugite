//! The forger's view of the mempool: the pool revalidated against the ledger ticked to the
//! forging slot.
//!
//! Haskell's forging loop asks the mempool for `getSnapshotFor` the ticked ledger state, and
//! `implGetSnapshotFor` (ouroboros-consensus 5.5.0.0, `Mempool/Query.hs:29-50`) answers
//! with `computeSnapshot` (`Mempool/Impl/Common.hs:532-557`): every pooled tx is
//! `reapplyTxs`-ed, in order, against the TICKED state and only those that still apply are in
//! the snapshot. The pool itself is not changed.
//!
//! dugite used to take the FIFO prefix of the pool as the post-block sweep left it, so the
//! first block forged after an epoch boundary could carry verdicts from before it: a tx the
//! boundary's new parameters refuse, or whose Phase-2 result changed with the protocol version
//! or cost models. The forger would apply its own block, find it invalid and miss the slot
//! (`TraceForgedInvalidBlock`); it never announced it.

use dugite_ledger::state::block_sequence::Base;
use dugite_ledger::state::ledger_view::LedgerView;
use dugite_ledger::state::LedgerState;
use dugite_ledger::utxo::UtxoLookup;
use dugite_ledger::validation::{ValidationContext, ValidationError};
use dugite_mempool::capacity::{block_capacity, TxMeasure};
use dugite_mempool::{
    Chosen, EndorserBlockMeasure, KeptSoFarView, MempoolRemoveReason, PoolPass, UtxoDelta,
};
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{Transaction, TransactionInput};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::leios::own::Endorsed;

/// The verdict on one pooled transaction at `slot` under `params`: the MEMPOOL rule's own
/// refusals, then the ledger's mempool reapplication (every state-dependent predicate; Phase-2
/// only when `rerun_phase2`). The one function behind the post-block sweep, the post-rollback
/// revalidation's sibling and the forge-time snapshot, so the three cannot drift (#996).
pub(crate) fn pooled_tx_verdict(
    tx: &Transaction,
    utxo_view: &impl UtxoLookup,
    params: &dugite_primitives::protocol_params::ProtocolParameters,
    slot: u64,
    slot_config: &dugite_ledger::plutus::SlotConfig,
    ctx: &ValidationContext,
    rerun_phase2: bool,
) -> Result<(), PooledTxRefusal> {
    use dugite_tx_admission::MempoolRefusal;
    match dugite_tx_admission::mempool_only_refusal(
        tx,
        ctx,
        params.protocol_version_major,
        utxo_view,
    ) {
        Some(MempoolRefusal::AllInputsSpent) => return Err(PooledTxRefusal::AllInputsSpent),
        Some(MempoolRefusal::UnelectedCommitteeVoters(text)) => {
            return Err(PooledTxRefusal::UnelectedCommitteeVoters(text))
        }
        None => {}
    }
    // The ledger refuses a tx with a missing input, whatever else holds for it: over the
    // spending, collateral and reference inputs together, whatever its `isValid`, and not as a
    // static check, so a reapply runs it too (`validateBadInputsUTxO`, cardano-ledger
    // 8af7a3a915 `Babbage/Rules/Utxo.hs`). The rules below check the same against the same
    // UTxO. It is asked first because most txs that leave the pool fail on it, and the other
    // rules cost far more. It asks only whether the outputs exist; the rules below read every
    // one of them, so no tx stays whose outputs were not decoded.
    let missing: std::collections::BTreeSet<_> = tx
        .all_inputs()
        .filter(|input| !utxo_view.contains(input))
        .collect();
    if !missing.is_empty() {
        return Err(PooledTxRefusal::Invalid(vec![
            ValidationError::BadInputsUTxO(missing.into_iter().cloned().collect()),
        ]));
    }
    let tx_size = tx.raw_cbor.as_ref().map(|b| b.len() as u64).unwrap_or(0);
    dugite_ledger::validation::reapply_tx_for_mempool_with_phase2(
        tx,
        &UtxoViewRef(utxo_view),
        params,
        slot,
        tx_size,
        Some(slot_config),
        ctx.clone(),
        rerun_phase2,
    )
    .map_err(PooledTxRefusal::Invalid)
}

/// The ledger's UTxO plus the pool's LIVE virtual UTxO, read at the moment of each lookup.
///
/// A revalidation pass removes a tx and its outputs leave the virtual UTxO with it, so the txs
/// judged after it no longer see them: once A is removed, a later tx that SPENDS, READS
/// (reference input) or posts as COLLATERAL one of A's outputs fails too. This reproduces only
/// that REMOVAL direction of `reapplyTxs`' state threading (`Mempool/Impl/Common.hs`
/// L493-495); it does not thread the rest of the ledger state (a kept tx's balance changes,
/// deposits, reward accounts) from tx to tx. A snapshot taken before the pass would still
/// list A's outputs, and the spending edge alone (what the pool's removal cascades along)
/// misses the other two. FIFO order puts a parent before its children (a re-admitted tx takes
/// a fresh place at the end, so it follows the parents it now reads), so a parent's verdict
/// is always in before they are judged.
///
/// That is the pool as ONE tx meets it: admission reads through it ([`AfterPoolView`]; a lookup
/// costs one map read, where a snapshot copies every pending output for each submitted tx),
/// and so does the re-decode after a hard fork. A pass over the whole pool reads through
/// [`KeptSoFarView`], which also hides the outputs of the txs that come later and those that
/// a kept tx spent.
pub(super) struct LivePoolView<'a> {
    pub(super) on_chain: &'a dugite_ledger::utxo::UtxoSet,
    pub(super) pool: &'a dugite_mempool::Mempool,
}

impl UtxoLookup for LivePoolView<'_> {
    fn lookup(
        &self,
        input: &TransactionInput,
    ) -> Option<dugite_primitives::transaction::TransactionOutput> {
        UtxoLookup::lookup(self.on_chain, input).or_else(|| self.pool.lookup_virtual_utxo(input))
    }

    /// Asks for the key only. An output in the store that does not decode is there too, as it
    /// is for `lookup`, which stops the node on it: it is never taken for a missing one.
    fn contains(&self, input: &TransactionInput) -> bool {
        UtxoLookup::contains(self.on_chain, input) || self.pool.contains_virtual_utxo(input)
    }
}

/// The UTxO with every pooled tx applied, on which a NEW tx is judged: [`LivePoolView`] without
/// the outputs that pooled txs have spent. Haskell applies a new tx to the mempool's own ledger
/// state (`validateNewTransaction`, ouroboros-consensus 5.5.0.0 `Mempool/Impl/Common.hs`) and
/// never asks whether the pool holds it already, so a tx submitted twice finds its inputs spent.
///
/// Not for a tx that is in the pool: its own inputs count as spent here.
pub(super) struct AfterPoolView<'a>(pub(super) LivePoolView<'a>);

impl UtxoLookup for AfterPoolView<'_> {
    fn lookup(
        &self,
        input: &TransactionInput,
    ) -> Option<dugite_primitives::transaction::TransactionOutput> {
        if self.0.pool.is_spent_by_a_pooled_tx(input) {
            return None;
        }
        self.0.lookup(input)
    }

    fn contains(&self, input: &TransactionInput) -> bool {
        !self.0.pool.is_spent_by_a_pooled_tx(input) && self.0.contains(input)
    }
}

/// A pass over the whole pool: each pooled tx judged in the pool's order, against a ledger with
/// the txs kept before it applied (`revalidateTxsFor`, ouroboros-consensus 12.0.1
/// `Mempool/Impl/Common.hs`: every tx goes to `reapplyTxs`, or after a hard fork through
/// `applyTx` of the new era). The pool is not changed before [`Self::commit`], so a pass over a
/// ledger that is no longer ours can be dropped.
///
/// The ledger decides alone. Do not refuse a tx here for what a block contained or for a validity
/// bound: it would be a second model of the ledger's rules, and could refuse a tx that the ledger
/// keeps. A tx that a block included finds its inputs spent.
pub(super) struct JudgedPool<'a> {
    pass: PoolPass<'a>,
    pool: &'a dugite_mempool::Mempool,
    ledger: &'a LedgerState,
    /// In the pool's order.
    refused: Vec<(TransactionHash, PooledTxRefusal)>,
    /// The kept txs that were decoded again for a new era.
    read_again: Vec<Arc<Transaction>>,
}

/// What a pass judges by, besides the ledger.
pub(super) struct JudgeBy {
    /// [`mempool_slot`].
    pub(super) slot: u64,
    /// With the horizon, [`horizon_at`] the slot.
    pub(super) slot_config: dugite_ledger::plutus::SlotConfig,
    /// The era that the pooled txs are to be of. The era history's: it can be ahead of a ledger
    /// that was rolled back over a hard fork, and no tx is read back into an old era.
    pub(super) era: dugite_primitives::era::Era,
    /// Run the scripts and check the signatures again.
    pub(super) rerun_phase2: bool,
    /// These go, valid or not.
    pub(super) evict: HashSet<TransactionHash>,
}

/// The txs whose scripts and signatures were checked again under `basis`, by a pass that came to
/// nothing. They depend on nothing else that a block or a rollback changes, so the next pass does
/// not check them again.
#[derive(Default)]
pub(super) struct CheckedAgain {
    basis: Option<dugite_ledger::validation::Phase2Basis>,
    pub(super) txs: HashMap<TransactionHash, Arc<Transaction>>,
}

impl CheckedAgain {
    /// Keep what is of `basis`.
    pub(super) fn under(&mut self, basis: dugite_ledger::validation::Phase2Basis) {
        if basis.invalidates(self.basis.as_ref()) {
            self.txs.clear();
            self.basis = Some(basis);
        }
    }

    /// The same object: another with this hash can have other witnesses.
    fn has(&self, tx: &Arc<Transaction>) -> bool {
        self.txs.get(&tx.hash).is_some_and(|t| Arc::ptr_eq(t, tx))
    }
}

impl<'a> JudgedPool<'a> {
    /// A pass that has judged nothing yet.
    pub(super) fn new(
        pool: &'a dugite_mempool::Mempool,
        ledger: &'a LedgerState,
        slot: u64,
    ) -> Self {
        JudgedPool {
            pass: PoolPass::new(pool, pool_base(ledger, slot)),
            pool,
            ledger,
            refused: Vec::new(),
            read_again: Vec::new(),
        }
    }

    /// Whether [`Self::commit`] is still right for the pool.
    pub(super) fn is_of_this_pool(&self) -> bool {
        self.pass.is_of_this_pool()
    }

    #[cfg(test)]
    pub(super) fn refused(&self) -> Vec<TransactionHash> {
        self.refused.iter().map(|(hash, _)| *hash).collect()
    }

    /// Judge the pooled txs that this has not judged yet, and say how many. `None` if `stop` said
    /// so between two txs: then this is of no use any more.
    ///
    /// Off the runtime's workers.
    pub(super) fn judge_added(
        &mut self,
        by: &JudgeBy,
        checked: &mut CheckedAgain,
        stop: impl Fn() -> bool,
    ) -> Option<usize> {
        let added = self.pass.added();
        for tx in &added {
            if stop() {
                return None;
            }
            let outcome = if by.evict.contains(&tx.hash) {
                Err(PooledTxRefusal::Leaving)
            } else if tx.era == by.era {
                let rerun = by.rerun_phase2 && !checked.has(tx);
                let judged = reapplied(tx, &mut self.pass, self.ledger, by, rerun);
                if rerun && judged.is_ok() {
                    checked.txs.insert(tx.hash, tx.clone());
                }
                judged
            } else {
                read_in_new_era(tx, &mut self.pass, self.ledger, by)
                    .map(|tx| self.read_again.push(tx))
            };
            if let Err(refusal) = outcome {
                self.refused.push((tx.hash, refusal));
            }
        }
        Some(added.len())
    }
}

impl JudgedPool<'_> {
    /// Change the pool accordingly, inside a sync window ([`dugite_mempool::Mempool::begin_sync`]).
    /// `mined`: the txs of blocks applied since the last sync, which leave as such. `ledger`: the
    /// one that this was judged on, for the submitters ([`PoolPass::finish`]). Returns how many
    /// left, besides those.
    pub(super) fn commit(
        self,
        mined: &HashSet<TransactionHash>,
        ledger: Option<Arc<LedgerState>>,
    ) -> usize {
        let read_again = self.read_again.len();
        for tx in self.read_again {
            self.pool.replace_tx_object(tx);
        }
        let reason = |hash: &TransactionHash| match mined.contains(hash) {
            true => MempoolRemoveReason::Mined,
            false => MempoolRemoveReason::Evicted,
        };
        let refused = self.refused.iter();
        let left = self
            .pool
            .remove_judged(refused.map(|(hash, _)| (*hash, reason(hash))));
        self.pass.finish(left, ledger);
        if read_again > 0 {
            tracing::info!(
                read_again,
                "Mempool: read the pooled transactions again in the new ledger era"
            );
        }
        let invalid = self
            .refused
            .iter()
            .filter(|(hash, _)| !mined.contains(hash));
        let texts: Vec<_> = invalid
            .map(|(hash, why)| format!("{hash}: {why}"))
            .collect();
        if !texts.is_empty() {
            // As cardano-node does (`TraceMempoolRemoveTxs`, one trace for each sync, `Info`):
            // to lose a tx to a block or to time is normal.
            tracing::info!(
                removed = texts.len(),
                remaining = self.pool.len(),
                txs = %texts.join(", "),
                "Mempool: removed the transactions that are no longer valid"
            );
        }
        texts.len()
    }
}

/// A pass and its commit, for tests that have a ledger at hand. Returns every hash that
/// left.
#[cfg(test)]
pub(super) fn sync_pool(
    pool: &dugite_mempool::Mempool,
    ledger: &LedgerState,
    era: dugite_primitives::era::Era,
    slot: u64,
    slot_config: &dugite_ledger::plutus::SlotConfig,
    rerun_phase2: bool,
) -> Vec<TransactionHash> {
    let by = JudgeBy {
        slot,
        slot_config: *slot_config,
        era,
        rerun_phase2,
        evict: HashSet::new(),
    };
    let (params, _, endorser_block) = mempool_params(ledger, era);
    pool.follow_ledger(slot, &params, era, endorser_block);
    let mut judged = JudgedPool::new(pool, ledger, slot);
    judged
        .judge_added(&by, &mut CheckedAgain::default(), || false)
        .expect("not stopped");
    let left = judged.refused.iter().map(|(hash, _)| *hash).collect();
    judged.commit(&HashSet::new(), None);
    left
}

/// What the state of the pool is threaded over: the tip's ledger, with the parameters and the era
/// that pooled txs are judged by.
///
/// Haskell's is ticked to `slot` (`tickLedgerState`, `applyChainTick`, ouroboros-consensus 5.5.0.0
/// `Mempool/Impl/Common.hs` L338-357). That differs only while the tip is in the last slot of an
/// epoch: then the epoch change is in the state there, and not here, because it takes seconds on
/// mainnet and a copy of the ledger. A tx that only the change makes valid or invalid is judged so
/// at the sync after the next block. The forger judges the txs of the first block of an epoch on
/// the changed state ([`forge_snapshot`]), so none of them reaches a block meanwhile.
///
/// The era is that of the ledger, not the era history's: the history can be ahead of a ledger that
/// was rolled back over a hard fork, and the parameters are the ledger's.
pub(super) fn pool_base(ledger: &LedgerState, slot: u64) -> Base<'_> {
    Base {
        ledger,
        params: &ledger.epochs.protocol_params,
        slot,
        era: ledger.era,
    }
}

/// `reapplyTxs` for one pooled tx: judge it in what the txs kept before it leave, and add it.
fn reapplied(
    tx: &Arc<Transaction>,
    pass: &mut PoolPass<'_>,
    ls: &LedgerState,
    by: &JudgeBy,
    rerun: bool,
) -> Result<(), PooledTxRefusal> {
    let params = &ls.epochs.protocol_params;
    pass.reapply(tx, |view, ctx| {
        pooled_tx_verdict(tx, view, params, by.slot, &by.slot_config, ctx, rerun)
    })
}

/// After a hard fork: read a pooled tx again in the new era ([`super::serve::read_in_era`]),
/// judge it by the full validation, scripts included (consensus sends it through `applyTx`,
/// `HardFork/Combinator/Mempool.hs` `foldApplyTxs`), in what the txs before it leave, and add it.
///
/// That is done with `DoNotIntervene`, whoever sent the tx: its scripts give it its `is_valid`.
/// Every `GenTxId` is announced under the era of the pool, so one that the new era's decoder
/// refuses goes.
fn read_in_new_era(
    tx: &Transaction,
    pass: &mut PoolPass<'_>,
    ls: &LedgerState,
    by: &JudgeBy,
) -> Result<Arc<Transaction>, PooledTxRefusal> {
    let mut tx = super::serve::read_in_era(tx, by.era).ok_or(PooledTxRefusal::NotOfThisEra)?;
    let only_a_script_failed = |refusal: &PooledTxRefusal| match refusal {
        PooledTxRefusal::Invalid(errors) => dugite_ledger::validation::only_a_script_failed(errors),
        _ => false,
    };
    dugite_ledger::validation::judge_by_its_scripts(&mut tx, only_a_script_failed, |tx| {
        pass.judge(tx, |view, ctx| {
            dugite_ledger::validation::validate_transaction_with_context(
                tx,
                view,
                &ls.epochs.protocol_params,
                by.slot,
                tx.raw_cbor.as_ref().map_or(0, |b| b.len() as u64),
                Some(&by.slot_config),
                ctx.clone().of_a_pooled_tx(),
            )
            .map_err(PooledTxRefusal::Invalid)
        })
    })?;
    if !tx.is_valid {
        tx = dugite_serialization::with_validity(tx, false);
    }
    let tx = Arc::new(tx);
    pass.apply(&tx)?;
    Ok(tx)
}

/// The slot the mempool judges txs at, for a ledger whose tip is `tip`: the one after the tip's.
///
/// Not the tip's own slot, and not the wall clock's. `tickLedgerState` (ouroboros-consensus
/// 5.5.0.0 `Mempool/Impl/Common.hs` L338-357): "Optimistically assume that the transactions will
/// be included in a block in the next available slot", `Origin -> minimumPossibleSlotNo`,
/// `NotOrigin s -> succ s`. A block at slot 0 therefore gives 1, and the origin 0.
///
/// Every judgement of a submitted or pooled tx uses it: admission, the sweep after a block, the
/// re-decode after a hard fork and the pass after a rollback. If one of them used another slot,
/// a tx would be admitted and swept at once, or refused and yet kept. The safe-zone horizon is
/// NOT anchored here but at the tip: [`horizon_at`].
pub(crate) fn mempool_slot(tip: &dugite_primitives::block::Point) -> SlotNo {
    match tip.slot() {
        Some(slot) if !tip.denotes_origin() => SlotNo(slot.0.saturating_add(1)),
        _ => SlotNo(0),
    }
}

/// The protocol parameters and the era that the mempool's capacity and a tx's measure are
/// computed from: those of `ledger` ticked to [`mempool_slot`]. `era` is the era history's.
///
/// The state that a sync stores is ticked first (`tickLedgerState`), and its capacity is
/// `computeMempoolCapacity` of that ticked state (ouroboros-consensus 5.5.0.0
/// `Mempool/Impl/Common.hs` L338-357, L512). So with the tip in the last slot of an epoch, the
/// capacity already follows the parameters that the boundary adopts. The era moves only if the
/// tick itself crosses a hard fork.
///
/// The third is the capacity of a Leios endorser block, which the mempool has room for beside
/// that of a block. It is zero where the ledger has none.
pub(crate) fn mempool_params(
    ledger: &LedgerState,
    era: dugite_primitives::era::Era,
) -> (
    dugite_primitives::protocol_params::ProtocolParameters,
    dugite_primitives::era::Era,
    dugite_mempool::TxMeasure,
) {
    let slot = mempool_slot(&ledger.tip.point).0;
    let due = ledger.era_at_slot_after_tick(slot);
    let endorser_block = ledger.endorser_block_capacity_at(slot);
    let endorser_block = endorser_block.map(measure_of_endorser_block);
    (
        ledger.protocol_params_after_tick(slot),
        if due > ledger.era { due } else { era },
        endorser_block.unwrap_or_default(),
    )
}

/// How far ahead the time of a slot is known to a block at `slot`, or to a transaction judged
/// there, on top of `ledger`: a script transaction with a validity bound at or past it is refused
/// (`TimeTranslationPastHorizon`).
///
/// It is counted from the tip and not from `slot`, which only says what hard forks there are.
pub(crate) fn horizon_at(
    history: &dugite_consensus::EraHistory,
    ledger: &LedgerState,
    slot: u64,
) -> Option<u64> {
    let (started, next) = ledger.forks_around(slot);
    history.forecast_horizon(ledger.tip.point.slot(), started, next)
}

#[derive(Debug)]
pub(crate) enum PooledTxRefusal {
    AllInputsSpent,
    /// With the text that names them.
    UnelectedCommitteeVoters(String),
    Invalid(Vec<ValidationError>),
    /// The era rules did not apply it after the txs before it.
    NotApplied(dugite_ledger::state::LedgerError),
    /// The decoder of the ledger's era does not read it.
    NotOfThisEra,
    /// It is to leave the pool whether or not it is valid.
    Leaving,
}

impl From<dugite_ledger::state::LedgerError> for PooledTxRefusal {
    fn from(error: dugite_ledger::state::LedgerError) -> Self {
        Self::NotApplied(error)
    }
}

impl std::fmt::Display for PooledTxRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AllInputsSpent => f.write_str(dugite_tx_admission::ALL_INPUTS_SPENT_TEXT),
            Self::UnelectedCommitteeVoters(text) => f.write_str(text),
            Self::Invalid(errors) => {
                let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
                f.write_str(&errors.join("; "))
            }
            Self::NotApplied(error) => error.fmt(f),
            Self::NotOfThisEra => f.write_str("it is not a transaction of the ledger's era"),
            Self::Leaving => f.write_str("it was in a block of ours that was refused"),
        }
    }
}

/// `&(impl UtxoLookup + ?Sized)` as a `&dyn UtxoLookup`.
struct UtxoViewRef<'a, V: UtxoLookup>(&'a V);
impl<V: UtxoLookup> UtxoLookup for UtxoViewRef<'_, V> {
    fn lookup(
        &self,
        input: &dugite_primitives::transaction::TransactionInput,
    ) -> Option<dugite_primitives::transaction::TransactionOutput> {
        self.0.lookup(input)
    }

    fn contains(&self, input: &dugite_primitives::transaction::TransactionInput) -> bool {
        self.0.contains(input)
    }
}

/// The transactions the forger may put in a block at `forge_slot`: the FIFO prefix of the pool
/// that fits [`block_capacity`] of the ledger ticked to `forge_slot` and has at most `max_count`
/// txs, restricted to those that still apply against that ledger (`implGetSnapshotFor`). The pool is NOT modified: a tx dropped here stays for
/// the next sweep to judge, as in Haskell.
///
/// The ticked parameters are [`LedgerState::protocol_params_after_tick`] (a queued update that is
/// only `PotentialPParamsUpdate`, `Just` or not, yields the CURRENT ones, as TICKF does);
/// Phase-2 is re-run when their basis differs from `recorded_basis` (`None` counts as
/// different: fail closed). A tx that fails, and every tx that spends its outputs, is left out
/// ([`UtxoDelta`]). Every candidate is judged against the accounts, deposits, DReps, pools,
/// committee and proposals the txs selected before it leave
/// ([`dugite_ledger::state::block_sequence::BlockSequence`]).
///
/// `base` is the ledger of the block built on: the live one, or in a slot battle the one before
/// the competing block. There the pool's Phase-2 results are not used, and every candidate's
/// scripts run again: they were obtained on the state after the competing block.
///
/// For the first block of an epoch `base` has to be ticked already
/// ([`LedgerState::ticked_to_later_epoch`]): the epoch change pays rewards, retires pools, enacts
/// and expires proposals, and the txs are judged on what it leaves (`computeSnapshot`,
/// ouroboros-consensus 5.5.0.0 `Mempool/Impl/Common.hs`). On a `base` of an earlier epoch nothing
/// is selected: a tx that the change invalidates would make our own ledger refuse the block.
///
/// Limit: pooled txs are not read again in the new era of a hard fork, so the first block of an
/// era has none. The sync after it reads them again.
///
/// The pool may be behind the ledger: it is synced by a task of its own ([`super::pool_sync`]).
/// Nothing here relies on its being in step. Every tx taken is judged on `base`, and what a tx
/// before it made is read from that tx. The scripts run again as `recorded_basis` says.
///
/// Txs in `leaving` are not taken.
///
/// It ends when `is_over` says so, which is asked before each tx. What it has by then goes into
/// the block.
///
#[allow(clippy::too_many_arguments)]
pub(super) fn forge_snapshots(
    mempool: &dugite_mempool::Mempool,
    base: &LedgerView<'_>,
    slot_config: &dugite_ledger::plutus::SlotConfig,
    forge_slot: SlotNo,
    recorded_basis: Option<&dugite_ledger::validation::Phase2Basis>,
    max_count: usize,
    leaving: &HashSet<TransactionHash>,
    room: Room,
    is_over: &dyn Fn() -> bool,
) -> Chosen<Endorsed> {
    let ls = base.state();
    if mempool.is_empty() || ls.epoch_of_slot(forge_slot.0) > ls.epoch.0 {
        return Chosen::default();
    }
    snapshot_at(
        mempool,
        base,
        slot_config,
        forge_slot,
        recorded_basis,
        max_count,
        leaving,
        room,
        is_over,
    )
}

/// What [`forge_snapshots`] takes transactions for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Room {
    /// For a block that announces no endorser block.
    Block,
    /// Those after the ones of the block are for the endorser block that it announces, as many of
    /// them as fit that, if the ledger allows one at the slot.
    Both,
    /// The block certifies an endorser block and has none of its own. All are for the endorser
    /// block that it announces.
    EndorserBlock,
}

/// The block of [`forge_snapshots`] when it announces no endorser block.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn forge_snapshot(
    mempool: &dugite_mempool::Mempool,
    base: &LedgerView<'_>,
    slot_config: &dugite_ledger::plutus::SlotConfig,
    forge_slot: SlotNo,
    recorded_basis: Option<&dugite_ledger::validation::Phase2Basis>,
    max_count: usize,
    leaving: &HashSet<TransactionHash>,
    is_over: &dyn Fn() -> bool,
) -> Vec<Transaction> {
    forge_snapshots(
        mempool,
        base,
        slot_config,
        forge_slot,
        recorded_basis,
        max_count,
        leaving,
        Room::Block,
        is_over,
    )
    .block
}

/// How long the forger looks for transactions in the slot itself (`unpreparedTimeLimit`,
/// ouroboros-consensus 12.0.1 `NodeKernel/Forge.hs`). An unoptimized build may take longer in the
/// tests that count what a block takes.
pub(super) const SELECT_FOR: Duration = match cfg!(all(test, debug_assertions)) {
    true => Duration::from_secs(30),
    false => Duration::from_millis(100),
};

/// Whether `time` has passed from now on.
pub(super) fn select_time(time: Duration) -> impl Fn() -> bool {
    let until = Instant::now() + time;
    move || Instant::now() >= until
}

/// [`forge_snapshot`] without the rule for the first block of an epoch.
#[allow(clippy::too_many_arguments)]
fn snapshot_at(
    mempool: &dugite_mempool::Mempool,
    base: &LedgerView<'_>,
    slot_config: &dugite_ledger::plutus::SlotConfig,
    forge_slot: SlotNo,
    recorded_basis: Option<&dugite_ledger::validation::Phase2Basis>,
    max_count: usize,
    leaving: &HashSet<TransactionHash>,
    room: Room,
    is_over: &dyn Fn() -> bool,
) -> Chosen<Endorsed> {
    let ls = base.state();
    let ticked = ls.protocol_params_after_tick(forge_slot.0);
    let mut sequence =
        dugite_ledger::state::block_sequence::BlockSequence::new(ls, &ticked, forge_slot.0);
    let era = ls.era_at_slot_after_tick(forge_slot.0);
    forge_snapshot_by(
        mempool,
        base,
        forge_slot,
        recorded_basis,
        max_count,
        room,
        is_over,
        |tx, view, params, rerun| {
            if leaving.contains(&tx.hash) {
                return Err(PooledTxRefusal::Leaving);
            }
            if tx.era != era {
                // Known difference: cardano-node reads it in the new era here too
                // (`rematchValidatedTxs`, `HardFork/Combinator/Mempool.hs`). The sync does that
                // ([`read_in_new_era`]), so between the first block of a new era and the end of
                // the sync with it a block of ours lacks the txs from before.
                return Err(PooledTxRefusal::NotOfThisEra);
            }
            let ctx = sequence.context(tx);
            pooled_tx_verdict(tx, view, params, forge_slot.0, slot_config, &ctx, rerun)?;
            drop(ctx);
            sequence
                .accept(tx, view)
                .map_err(PooledTxRefusal::NotApplied)?;
            // `txNonDistinctRefScriptsSize` over the state the tx applies to: every input of an
            // accepted tx resolves in `view`, and an outpoint names one output for ever, so this
            // is what the block rule counts. `0` before Conway.
            Ok(dugite_mempool::capacity::ref_scripts_bytes(tx, view, era))
        },
    )
}

/// The parameters of the ledger ticked to `forge_slot` and whether the Phase-2 results of
/// the pooled txs are stale under them: the ticked basis differs from the recorded one, or
/// none is recorded (fail closed).
fn ticked_params_and_rerun(
    ls: &LedgerState,
    forge_slot: SlotNo,
    recorded_basis: Option<&dugite_ledger::validation::Phase2Basis>,
) -> (dugite_primitives::protocol_params::ProtocolParameters, bool) {
    let ticked = ls.protocol_params_after_tick(forge_slot.0);
    let rerun = dugite_ledger::validation::Phase2Basis::of(&ticked).invalidates(recorded_basis);
    (ticked, rerun)
}

/// [`forge_snapshot`] with the per-tx verdict injected (`tx`, the TICKED parameters, whether
/// to re-run Phase-2; the bytes of reference scripts the tx is charged). The limits of the block
/// are those of the ticked era and parameters in every dimension (`getTransactionsToForge` takes
/// what fits `blockCapacityTxMeasure` of the ticked state, ouroboros-consensus 5.5.0.0
/// `NodeKernel/Forge.hs`).
#[allow(clippy::too_many_arguments)]
fn forge_snapshot_by(
    mempool: &dugite_mempool::Mempool,
    base: &LedgerView<'_>,
    forge_slot: SlotNo,
    recorded_basis: Option<&dugite_ledger::validation::Phase2Basis>,
    max_count: usize,
    room: Room,
    is_over: &dyn Fn() -> bool,
    verdict: impl FnMut(
        &Transaction,
        &KeptSoFarView<'_, LedgerView<'_>>,
        &dugite_primitives::protocol_params::ProtocolParameters,
        bool,
    ) -> Result<u64, PooledTxRefusal>,
) -> Chosen<Endorsed> {
    let started = std::time::Instant::now();
    let ls = base.state();
    let recorded_basis = recorded_basis.filter(|_| !base.is_parent());
    let (ticked, rerun_phase2) = ticked_params_and_rerun(ls, forge_slot, recorded_basis);
    let capacity = match room {
        // `Measure.zero` in `prepareBlock`.
        Room::EndorserBlock => TxMeasure::default(),
        _ => block_capacity(&ticked, ls.era_at_slot_after_tick(forge_slot.0)),
    };
    let endorser_block = match room {
        Room::Block => None,
        _ => endorser_block_room(ls, forge_slot),
    };
    let (chosen, dropped) = select(
        mempool,
        forge_slot,
        &ticked,
        rerun_phase2,
        max_count,
        capacity,
        endorser_block,
        base,
        is_over,
        verdict,
    );
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if dropped > 0 || rerun_phase2 {
        tracing::info!(
            target: "forge",
            slot = forge_slot.0,
            selected = chosen.block.len(),
            for_endorser_block = chosen.endorser_block.len(),
            dropped,
            rerun_phase2,
            elapsed_ms,
            "TraceForgingMempoolSnapshot: pool revalidated against the ticked ledger"
        );
    } else {
        tracing::debug!(
            target: "forge",
            slot = forge_slot.0,
            selected = chosen.block.len(),
            for_endorser_block = chosen.endorser_block.len(),
            elapsed_ms,
            "TraceForgingMempoolSnapshot: pool revalidated against the ticked ledger"
        );
    }
    chosen
}

/// What an endorser block that is announced at `slot` may hold: the capacity that the mempool is
/// made for, and the bytes of its references (`ebCapacityTxMeasure`).
fn endorser_block_room(ls: &LedgerState, slot: SlotNo) -> Option<EndorserBlockMeasure> {
    let transactions = ls.endorser_block_capacity_at(slot.0)?;
    let limits = ls.endorser_block_limits_at(slot.0)?;
    Some(EndorserBlockMeasure::capacity(
        measure_of_endorser_block(transactions),
        limits.max_references_size,
    ))
}

fn measure_of_endorser_block(
    (bytes, ex_units, ref_scripts_bytes): (u64, dugite_primitives::transaction::ExUnits, u64),
) -> TxMeasure {
    TxMeasure {
        bytes,
        ex_mem: ex_units.mem,
        ex_steps: ex_units.steps,
        ref_scripts_bytes,
    }
}

/// The selection loop of [`forge_snapshots`], with the verdict injected: the FIFO prefix that
/// fits `max_count` and `capacity` and then `endorser_block` (`verdict` returns the bytes of reference scripts of each tx
/// it accepts), restricted to the txs whose inputs
/// resolve against `on_chain` plus the txs accepted before them ([`UtxoDelta`]) and that
/// `verdict` accepts. A refused tx (a TTL expiry included: the verdict at the forging slot
/// judges it) produces nothing, so every tx spending its outputs is left out too. Returns the
/// txs and the number left out.
#[allow(clippy::too_many_arguments)]
fn select(
    mempool: &dugite_mempool::Mempool,
    forge_slot: SlotNo,
    ticked: &dugite_primitives::protocol_params::ProtocolParameters,
    rerun_phase2: bool,
    max_count: usize,
    capacity: TxMeasure,
    endorser_block: Option<EndorserBlockMeasure>,
    base: &LedgerView<'_>,
    is_over: &dyn Fn() -> bool,
    mut verdict: impl FnMut(
        &Transaction,
        &KeptSoFarView<'_, LedgerView<'_>>,
        &dugite_primitives::protocol_params::ProtocolParameters,
        bool,
    ) -> Result<u64, PooledTxRefusal>,
) -> (Chosen<Endorsed>, usize) {
    // The UTxO the block being assembled has produced and consumed so far, on top of the ledger's.
    //
    // `computeSnapshot` threads the ledger state through `reapplyTxs`, so every tx is judged
    // against the outputs of the txs ACCEPTED before it. One that this snapshot left out made
    // nothing, and everything that needs its outputs is left out with it.
    let mut block = UtxoDelta::default();
    let mut dropped = 0usize;
    let accept = |tx: &Arc<Transaction>| {
        let view = block.view(base);
        let missing = tx.all_inputs().find(|input| !view.contains(input));
        let verdict = match missing {
            Some(input) => Err(PooledTxRefusal::Invalid(vec![
                ValidationError::BadInputsUTxO(vec![input.clone()]),
            ])),
            None => verdict(tx, &view, ticked, rerun_phase2),
        };
        match verdict {
            Ok(ref_scripts) => {
                // Accepted before the budget check: a tx that does not fit ends the selection
                // (a strict prefix), so nothing after it reads this record.
                block.record(tx);
                Some(ref_scripts)
            }
            Err(why) => {
                // Not a warning: until the pool is synced with a new block, it still has the
                // txs of that block and those it made invalid.
                tracing::debug!(
                    target: "forge",
                    tx = %tx.hash,
                    slot = forge_slot.0,
                    %why,
                    "TraceForgeDropInvalidAtTick: the transaction does not apply to the ledger \
                     ticked to the forging slot, and is left out of the block"
                );
                dropped += 1;
                None
            }
        }
    };
    let chosen = mempool.choose_for_block(
        max_count,
        capacity,
        endorser_block,
        is_over,
        accept,
        Endorsed::of,
    );
    (chosen, dropped)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use dugite_ledger::byron_fixture;
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::transaction::*;
    use dugite_primitives::value::{Lovelace, Value};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn output(lovelace: u64) -> TransactionOutput {
        TransactionOutput {
            address: byron_fixture::address(),
            value: Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    /// A Conway tx spending `input` (worth `input_value`) to one output, paying `fee`; its hash
    /// is `[tag; 32]` (the pool is keyed by it) and it carries the fixture witness for it.
    fn tx(tag: u8, input: TransactionInput, input_value: u64, fee: u64) -> Transaction {
        let hash = Hash32::from_bytes([tag; 32]);
        Transaction {
            era: Era::Conway,
            hash,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![output(input_value - fee)],
                fee: Lovelace(fee),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![byron_fixture::witness(&hash)],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    fn outpoint(tag: u8, index: u32) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([tag; 32]),
            index,
        }
    }

    pub(in crate::node) fn slot_config() -> dugite_ledger::plutus::SlotConfig {
        dugite_ledger::plutus::SlotConfig {
            zero_time: 0,
            zero_slot: 0,
            slot_length: 1000,
            safe_zone_horizon_slot: None,
        }
    }

    /// A Conway ledger at epoch 4 holding two on-chain UTxOs (0xA1, 0xA2: 10 ADA each) whose
    /// next-epoch parameters raise `min_fee_b` to 500_000 (a queued Definite update).
    fn ledger() -> LedgerState {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        let mut ls = LedgerState::new(params.clone());
        ls.era = Era::Conway;
        ls.epoch = dugite_primitives::time::EpochNo(4);
        ls.epochs.protocol_params = params.clone();
        let mut next = params;
        next.min_fee_b = 500_000;
        std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
            dugite_ledger::state::FuturePParams::DefinitePParamsUpdate(Box::new(next));
        for tag in [0xA1u8, 0xA2] {
            ls.utxo
                .utxo_set
                .insert(outpoint(tag, 0), output(10_000_000));
        }
        ls
    }

    fn pool(txs: Vec<Transaction>) -> dugite_mempool::Mempool {
        let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
        for t in txs {
            pool.add_tx(t.hash, t, 200).expect("admitted");
        }
        pool
    }

    /// The rollback pass as the node runs it: inside a sync window on the pool
    /// ([`dugite_mempool::Mempool::begin_sync`]), without Phase-2 re-run.
    fn rollback_pass(
        pool: &Arc<dugite_mempool::Mempool>,
        ls: &LedgerState,
        slot: u64,
    ) -> Vec<Hash32> {
        let _window = futures::executor::block_on(pool.begin_sync());
        sync_pool(pool, ls, ls.era, slot, &slot_config(), false)
    }

    fn snapshot(pool: &dugite_mempool::Mempool, ls: &LedgerState, slot: u64) -> Vec<Hash32> {
        let basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
        snapshot_at(
            pool,
            &LedgerView::tip(ls),
            &slot_config(),
            SlotNo(slot),
            Some(&basis),
            500,
            &Default::default(),
            Room::Block,
            &|| false,
        )
        .block
        .iter()
        .map(|t| t.hash)
        .collect()
    }

    /// A tx whose fee the boundary's new parameters make too small is in the snapshot for a
    /// slot of the CURRENT epoch and NOT in the one for a slot after the boundary, and it is
    /// still in the pool either way. A tx that pays the new minimum is in both.
    #[test]
    fn a_tx_the_boundary_parameters_refuse_is_left_out_of_the_forged_snapshot() {
        let ls = ledger();
        let cheap = tx(0x01, outpoint(0xA1, 0), 10_000_000, 200_000);
        let paying = tx(0x02, outpoint(0xA2, 0), 10_000_000, 600_000);
        let (cheap_h, paying_h) = (cheap.hash, paying.hash);
        let pool = pool(vec![cheap, paying]);

        let this_epoch = ls.first_slot_of_epoch(4) + 10;
        let next_epoch = ls.first_slot_of_epoch(5) + 10;
        assert_eq!(
            snapshot(&pool, &ls, this_epoch),
            vec![cheap_h, paying_h],
            "inside the ledger's epoch the tip's parameters apply: both are valid"
        );
        assert_eq!(
            snapshot(&pool, &ls, next_epoch),
            vec![paying_h],
            "after the boundary the new minimum fee refuses the cheap tx"
        );
        assert!(
            pool.contains(&cheap_h),
            "the snapshot does not evict (Haskell's getSnapshotFor leaves the pool alone)"
        );
    }

    /// How long the rollback's revalidation pass holds the sync window (which admission waits
    /// for) over a pool filled to its byte capacity with valid txs on a real ledger, through the
    /// real pass. This is longer than Haskell's hold: in ouroboros-consensus 5.5.0.0
    /// `implSyncWithLedger` revalidates the pool OFF the state lock (`revalidateTxsFor` on a
    /// `readTMVar` snapshot, `Update.hs` L549-590) and under it reapplies only the residual
    /// (at most `syncDeltaCap` = 256 txs, L519-520, L651-683), so a submitter waits O(256)
    /// reapplies there. dugite holds the state for the whole pass, O(pool): the interleavings a
    /// submitter can see are the same (none inside the commit), the hold time is not.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_rollback_pass_over_a_full_pool_is_timed() {
        let mut ls = ledger();
        let pool = Arc::new(dugite_mempool::Mempool::new(
            dugite_mempool::MempoolConfig::default(),
        ));
        let mut n = 0u32;
        loop {
            let mut id = [0xE0u8; 32];
            id[..4].copy_from_slice(&n.to_be_bytes());
            let input = TransactionInput {
                transaction_id: Hash32::from_bytes(id),
                index: 0,
            };
            ls.utxo.utxo_set.insert(input.clone(), output(10_000_000));
            let mut t = tx(0, input, 10_000_000, 400_000);
            let mut h = [0xF0u8; 32];
            h[..4].copy_from_slice(&n.to_be_bytes());
            t.hash = Hash32::from_bytes(h);
            t.witness_set.vkey_witnesses = vec![byron_fixture::witness(&t.hash)];
            if pool.add_tx(t.hash, t, 300).is_err() {
                break;
            }
            n += 1;
        }
        assert!(n > 100, "the pool filled to its byte capacity: {n} txs");
        let slot = ls.first_slot_of_epoch(4) + 10;
        for rerun_phase2 in [false, true] {
            let began = std::time::Instant::now();
            let _window = pool.begin_sync().await;
            let removed = sync_pool(&pool, &ls, ls.era, slot, &slot_config(), rerun_phase2);
            eprintln!(
                "MEASURED rollback pass over a full pool: {n} txs, rerun_phase2={rerun_phase2}, \
                 {} evicted, window held {:?}",
                removed.len(),
                began.elapsed()
            );
            assert!(
                removed.is_empty(),
                "every tx is valid on this ledger, so none leaves"
            );
        }
    }

    /// The rollback revalidation on a real ledger and pool: a tx whose input the ledger holds
    /// stays, a tx whose input the rolled-back ledger no longer holds leaves, and a child
    /// spending the output of the kept tx stays (it resolves against the pool's outputs).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_rollback_revalidation_keeps_valid_and_chained_txs_and_drops_a_vanished_input() {
        let ls = ledger();
        let valid = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
        let vanished = tx(0x02, outpoint(0xA9, 0), 10_000_000, 400_000);
        let child = tx(0x03, outpoint(0x01, 0), 9_600_000, 400_000);
        let (valid_h, vanished_h, child_h) = (valid.hash, vanished.hash, child.hash);
        let pool = Arc::new(pool(vec![valid, vanished, child]));

        let slot = ls.first_slot_of_epoch(4) + 10;
        let _window = pool.begin_sync().await;
        let removed = sync_pool(&pool, &ls, ls.era, slot, &slot_config(), false);
        assert_eq!(removed, vec![vanished_h]);
        assert_eq!(pool.tx_hashes_ordered(), vec![valid_h, child_h]);
        assert_eq!(
            pool.capacity_measure(),
            dugite_mempool::capacity::compute_mempool_capacity(
                dugite_mempool::capacity::block_capacity(&ls.epochs.protocol_params, Era::Conway),
                None,
            ),
            "the capacity is recomputed from the rolled-back ledger"
        );
    }

    /// Put `ls`'s tip at block 10, in epoch 4, and return a later slot of that epoch to forge at.
    pub(in crate::node) fn with_tip_in_epoch_4(ls: &mut LedgerState) -> u64 {
        use dugite_primitives::block::{Point, Tip};
        ls.epoch = dugite_primitives::time::EpochNo(4);
        let first = ls.first_slot_of_epoch(4);
        ls.tip = Tip {
            point: Point::Specific(SlotNo(first + 5), Hash32::from_bytes([0xAA; 32])),
            block_number: dugite_primitives::time::BlockNo(10),
        };
        first + 10
    }

    /// A block of `transactions` at `slot` extending the tip of `ls`, in its era and protocol
    /// version. The header is not a valid Praos header: only the ledger reads this block.
    pub(in crate::node) fn block_on(
        ls: &LedgerState,
        slot: u64,
        transactions: Vec<Transaction>,
    ) -> dugite_primitives::block::Block {
        use dugite_primitives::block::*;
        Block {
            header: BlockHeader {
                header_hash: Hash32::from_bytes([0xBB; 32]),
                prev_hash: *ls.tip.point.hash().expect("a tip"),
                issuer_vkey: vec![],
                vrf_vkey: vec![],
                vrf_result: VrfOutput {
                    output: vec![],
                    proof: vec![],
                },
                nonce_vrf_output: vec![],
                nonce_vrf_proof: vec![],
                header_protocol: HeaderProtocol::Praos,
                leios: None,
                block_number: dugite_primitives::time::BlockNo(ls.tip.block_number.0 + 1),
                slot: SlotNo(slot),
                epoch_nonce: Hash32::ZERO,
                body_size: 0,
                body_hash: Hash32::ZERO,
                operational_cert: OperationalCert {
                    hot_vkey: vec![],
                    sequence_number: 0,
                    kes_period: 0,
                    sigma: vec![],
                },
                protocol_version: ProtocolVersion {
                    major: ls.epochs.protocol_params.protocol_version_major,
                    minor: 0,
                },
                kes_signature: vec![],
            },
            transactions,
            era: ls.era,
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        }
    }

    /// Forge at `slot` through the production snapshot, then apply the block to a clone of `ls`
    /// with full validation. Returns the forged tx ids and the ledger's verdict.
    pub(in crate::node) fn forge_and_apply(
        pool: &dugite_mempool::Mempool,
        ls: &LedgerState,
        slot: u64,
    ) -> (Vec<Hash32>, Result<(), dugite_ledger::state::LedgerError>) {
        let basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
        let ticked = (ls.epoch_of_slot(slot) > ls.epoch.0)
            .then(|| ls.ticked_to_later_epoch(SlotNo(slot)))
            .flatten()
            .map(|ticked| ticked.expect("the epoch change"));
        let forged = forge_snapshot(
            pool,
            &LedgerView::tip(ticked.as_ref().unwrap_or(ls)),
            &slot_config(),
            SlotNo(slot),
            Some(&basis),
            500,
            &Default::default(),
            &|| false,
        );
        let hashes = forged.iter().map(|t| t.hash).collect();
        let verdict = ls.clone().apply_block(
            &block_on(ls, slot, forged),
            dugite_ledger::state::BlockValidationMode::ValidateAll,
        );
        (hashes, verdict)
    }

    const SCRIPT_200_KIB: usize = 200 * 1024;

    /// Six txs, each with its own on-chain input, reading `script_at` as a reference input.
    fn six_readers(ls: &mut LedgerState, script_at: &TransactionInput) -> Vec<Transaction> {
        (0xC1u8..=0xC6)
            .map(|tag| {
                ls.utxo
                    .utxo_set
                    .insert(outpoint(tag, 0), output(20_000_000));
                let mut t = tx(tag - 0x40, outpoint(tag, 0), 20_000_000, 10_000_000);
                t.era = ls.era;
                t.body.reference_inputs = vec![script_at.clone()];
                t
            })
            .collect()
    }

    /// A script of nearly 200 KiB that an output may CREATE: it must be well-formed
    /// (`MalformedReferenceScripts`).
    fn well_formed_script() -> ScriptRef {
        use dugite_uplc::term::{Constant, Term};
        let script = dugite_uplc::Program {
            version: dugite_uplc::Program::version_triple(1, 0, 0),
            term: Term::Const(Constant::ByteString(vec![0x4d; 200_000].into())),
        }
        .to_cbor()
        .expect("encode script");
        assert!((200_000..=SCRIPT_200_KIB).contains(&script.len()));
        ScriptRef::PlutusV2(script)
    }

    /// The script of a SPENT output counts as one of a reference input does
    /// (`txNonDistinctRefScriptsSize` sums both).
    #[test]
    fn a_reference_script_on_a_spent_input_counts_against_the_block_limit() {
        let mut ls = ledger();
        let slot = with_tip_in_epoch_4(&mut ls);
        let txs: Vec<_> = (0xC1u8..=0xC6)
            .map(|tag| {
                ls.utxo.utxo_set.insert(
                    outpoint(tag, 0),
                    TransactionOutput {
                        script_ref: Some(ScriptRef::PlutusV2(vec![0x4d; SCRIPT_200_KIB])),
                        ..output(20_000_000)
                    },
                );
                tx(tag - 0x40, outpoint(tag, 0), 20_000_000, 10_000_000)
            })
            .collect();
        let expected: Vec<_> = txs.iter().take(5).map(|t| t.hash).collect();
        let (forged, verdict) = forge_and_apply(&pool(txs), &ls, slot);
        verdict.expect("the forged block applies");
        assert_eq!(forged, expected, "5 of the 6 spenders fit in 1 MiB");
    }

    /// A phase-2-invalid tx is charged for the scripts it references, and the txs after it see its
    /// collateral return, script included.
    #[test]
    fn a_phase2_invalid_tx_and_the_readers_of_its_collateral_return_count() {
        const FEE: u64 = 20_000_000;
        let mut ls = ledger();
        ls.epochs.protocol_params.protocol_version_major = 11;
        ls.epochs.protocol_params.max_tx_size = 1_000_000;
        ls.epochs.protocol_params.cost_models = CostModels {
            plutus_v1: Some(vec![100; 166]),
            ..Default::default()
        };
        let slot = with_tip_in_epoch_4(&mut ls);
        let on_chain = &mut ls.utxo.utxo_set;
        on_chain.insert(outpoint(0xB1, 0), key_output(10_000_000 + FEE));
        on_chain.insert(outpoint(0xB2, 0), key_output(2_000_000_000));
        on_chain.insert(
            outpoint(0xB3, 0),
            TransactionOutput {
                script_ref: Some(well_formed_script()),
                ..key_output(10_000_000)
            },
        );
        let mut invalid = plutus_mint(
            0x72,
            outpoint(0xB1, 0),
            outpoint(0xB2, 0),
            dugite_uplc::term::Term::Error,
            &ls.epochs.protocol_params,
        );
        invalid.is_valid = false;
        invalid.body.fee = Lovelace(FEE);
        invalid.body.outputs[0].value.coin = Lovelace(10_000_000);
        invalid.body.reference_inputs = vec![outpoint(0xB3, 0)];
        invalid.body.collateral_return = Some(TransactionOutput {
            script_ref: Some(well_formed_script()),
            is_legacy: false,
            ..key_output(2_000_000_000 - 2 * FEE)
        });
        let mut txs = vec![invalid];
        // The collateral return is output `|outputs|`.
        txs.extend(six_readers(&mut ls, &outpoint(0x72, 1)));
        let expected: Vec<_> = txs.iter().take(5).map(|t| t.hash).collect();
        let one_more = block_on(&ls, slot, txs[..6].to_vec());
        let (forged, verdict) = forge_and_apply(&pool(txs), &ls, slot);
        verdict.expect("the forged block applies");
        assert_eq!(
            forged, expected,
            "the invalid tx and 4 of the 6 readers fit in 1 MiB"
        );
        let refused = ls
            .clone()
            .apply_block(
                &one_more,
                dugite_ledger::state::BlockValidationMode::ValidateAll,
            )
            .expect_err("one more reader is too many for the ledger");
        assert!(
            format!("{refused:?}").contains("BodyRefScriptsSizeTooBig"),
            "{refused:?}"
        );
    }

    /// The block rule also counts a reference script created by an EARLIER tx of the block
    /// (`Conway/Rules/Ledgers.hs` L207-230 of cardano-ledger 12.0.1), so the selection must
    /// measure against the state the selected txs leave, not against the chain's UTxO alone
    /// (#1889).
    #[test]
    fn a_reference_script_created_in_the_block_counts_against_the_block_limit() {
        let mut ls = ledger();
        ls.epochs.protocol_params.protocol_version_major = 11;
        ls.epochs.protocol_params.max_tx_size = 1_000_000;
        let slot = with_tip_in_epoch_4(&mut ls);
        ls.utxo
            .utxo_set
            .insert(outpoint(0xB1, 0), output(2_000_000_000));
        let mut parent = tx(0x71, outpoint(0xB1, 0), 2_000_000_000, 20_000_000);
        parent.body.outputs[0].script_ref = Some(well_formed_script());
        let mut txs = vec![parent];
        txs.extend(six_readers(&mut ls, &outpoint(0x71, 0)));
        let expected: Vec<_> = txs.iter().take(6).map(|t| t.hash).collect();
        let (forged, verdict) = forge_and_apply(&pool(txs), &ls, slot);
        verdict.expect("the forged block applies");
        assert_eq!(
            forged, expected,
            "the parent and 5 of the 6 readers fit in 1 MiB"
        );
    }

    /// Mempool, forger and ledger have one limit: a block whose reference scripts are exactly at it
    /// is forged whole and applies; with one byte more the forger leaves the last transaction out,
    /// and the ledger refuses the block that has it.
    fn forged_up_to_the_limit_and_no_further(mut ls: LedgerState, sizes: &[usize]) {
        let slot = with_tip_in_epoch_4(&mut ls);
        let readers = six_readers(&mut ls, &outpoint(0xD0, 0));
        for (excess, fit) in [(0, sizes.len()), (1, sizes.len() - 1)] {
            let mut ls = ls.clone();
            let mut txs = readers[..sizes.len()].to_vec();
            for (n, (tx, size)) in txs.iter_mut().zip(sizes).enumerate() {
                let size = size + if n + 1 == sizes.len() { excess } else { 0 };
                let script_at = outpoint(0xD0 + n as u8, 0);
                let script_ref = Some(ScriptRef::PlutusV2(vec![0x4d; size]));
                let holder = TransactionOutput {
                    script_ref,
                    ..output(10_000_000)
                };
                ls.utxo.utxo_set.insert(script_at.clone(), holder);
                tx.body.reference_inputs = vec![script_at];
            }
            let expected: Vec<_> = txs.iter().take(fit).map(|t| t.hash).collect();
            let of_all = block_on(&ls, slot, txs.clone());
            let (forged, verdict) = forge_and_apply(&pool(txs), &ls, slot);
            verdict.expect("the forged block applies");
            assert_eq!(forged, expected, "{excess} bytes above the limit");
            let mode = dugite_ledger::state::BlockValidationMode::ValidateAll;
            let verdict = ls.clone().apply_block(&of_all, mode);
            if excess == 0 {
                verdict.expect("a block at the limit applies");
            } else {
                let refused = format!("{:?}", verdict.expect_err("a block above the limit"));
                assert!(refused.contains("BodyRefScriptsSizeTooBig"), "{refused}");
            }
        }
    }

    #[test]
    fn a_conway_block_is_forged_up_to_the_reference_script_limit() {
        const FULL: usize = SCRIPT_200_KIB;
        let sizes = [FULL, FULL, FULL, FULL, FULL, 24 * 1024];
        assert_eq!(sizes.iter().sum::<usize>(), 1024 * 1024);
        forged_up_to_the_limit_and_no_further(ledger(), &sizes);
    }

    /// In Dijkstra the limit is a parameter: with another value than Conway's constant.
    #[test]
    fn a_dijkstra_block_is_forged_up_to_the_reference_script_limit() {
        let mut ls = ledger();
        ls.era = Era::Dijkstra;
        let params = &mut ls.epochs.protocol_params;
        params.protocol_version_major = 12;
        let genesis = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
        let mut dijkstra = genesis.pparams;
        dijkstra.max_ref_script_size_per_block = 10_000;
        params.dijkstra = Some(dijkstra);
        forged_up_to_the_limit_and_no_further(ls, &[4_000, 4_000, 2_000]);
    }

    /// Babbage has reference scripts but no per-block limit on them (`TxMeasure` of the Babbage
    /// era is `AlonzoMeasure`), so none is applied to the selection.
    #[test]
    fn babbage_selection_has_no_reference_script_limit() {
        let mut ls = ledger();
        ls.era = Era::Babbage;
        ls.epochs.protocol_params.protocol_version_major = 8;
        let slot = with_tip_in_epoch_4(&mut ls);
        ls.utxo.utxo_set.insert(
            outpoint(0xB2, 0),
            TransactionOutput {
                script_ref: Some(ScriptRef::PlutusV2(vec![0x4d; SCRIPT_200_KIB])),
                ..output(10_000_000)
            },
        );
        let txs = six_readers(&mut ls, &outpoint(0xB2, 0));
        let expected: Vec<_> = txs.iter().map(|t| t.hash).collect();
        let (forged, verdict) = forge_and_apply(&pool(txs), &ls, slot);
        verdict.expect("the forged block applies");
        assert_eq!(forged, expected);
    }

    /// `tx`'s output 0 read as a reference input by a tx that spends its own on-chain input
    /// (or names it as collateral): not a dependent along a SPENDING edge.
    fn reader_of(
        tag: u8,
        own_input: TransactionInput,
        read: TransactionInput,
        as_collateral: bool,
    ) -> Transaction {
        let mut t = tx(tag, own_input, 10_000_000, 400_000);
        if as_collateral {
            t.body.collateral = vec![read];
        } else {
            t.body.reference_inputs = vec![read];
        }
        t
    }

    /// `reapplyTxs` (`Mempool/Impl/Common.hs` L493-495) reapplies each tx to the state the
    /// earlier ones left: once A fails, its outputs are not in the state C is reapplied to, so
    /// a C that
    /// READS A's output (reference input, or collateral) is removed too, though it does not
    /// spend it. The rollback pass must remove exactly that set.
    fn rollback_removes_a_reader_of_a_dropped_tx(as_collateral: bool) {
        let ls = ledger();
        // A's input is not on the rolled-back ledger: A is invalid. C is otherwise valid.
        let a = tx(0x01, outpoint(0xA9, 0), 10_000_000, 400_000);
        let c = reader_of(0x02, outpoint(0xA2, 0), outpoint(0x01, 0), as_collateral);
        let (a_h, c_h) = (a.hash, c.hash);
        let pool = Arc::new(pool(vec![a, c]));
        let slot = ls.first_slot_of_epoch(4) + 10;
        let removed = rollback_pass(&pool, &ls, slot);
        assert_eq!(removed, vec![a_h, c_h], "C read an output of the dropped A");
        assert!(pool.is_empty());

        // Control: the same reader is kept when its parent stays (A's input is on chain).
        let a = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
        let c = reader_of(0x02, outpoint(0xA2, 0), outpoint(0x01, 0), as_collateral);
        let (a_h, c_h) = (a.hash, c.hash);
        let kept = Arc::new(self::pool(vec![a, c]));
        let removed = rollback_pass(&kept, &ls, slot);
        assert!(
            removed.is_empty(),
            "a reader of a kept parent stays: {removed:?}"
        );
        assert_eq!(kept.tx_hashes_ordered(), vec![a_h, c_h]);
    }

    #[test]
    fn the_rollback_pass_removes_a_reference_input_reader_of_a_dropped_tx() {
        rollback_removes_a_reader_of_a_dropped_tx(false);
    }

    #[test]
    fn the_rollback_pass_removes_a_collateral_reader_of_a_dropped_tx() {
        rollback_removes_a_reader_of_a_dropped_tx(true);
    }

    /// The per-block sweep has the same threading: a tx whose input the block just applied
    /// consumed is dropped, and so is a tx that only reads one of its outputs.
    fn sweep_removes_a_reader_of_a_dropped_tx(as_collateral: bool) {
        // The block spent A's input.
        let ls = ledger_after(&[tx(0xE1, outpoint(0xA1, 0), 10_000_000, 400_000)]);
        let a = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
        let c = reader_of(0x02, outpoint(0xA2, 0), outpoint(0x01, 0), as_collateral);
        let (a_h, c_h) = (a.hash, c.hash);
        let pool = pool(vec![a, c]);
        let removed = sweep(&pool, &ls);
        // C depends on A through the input it reads (a reference or collateral input is a
        // dependency edge like a spent one), so it leaves WITH A as its descendant, and the
        // sweep lists both.
        assert_eq!(removed, vec![a_h, c_h], "the sweep refused A");
        assert!(
            !pool.contains(&c_h),
            "C read an output of the dropped A, so it left with A"
        );
        assert!(pool.is_empty());

        // Control: the same reader is kept when its parent stays (the block consumed nothing
        // of A's).
        let ls = ledger();
        let a = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
        let c = reader_of(0x02, outpoint(0xA2, 0), outpoint(0x01, 0), as_collateral);
        let (a_h, c_h) = (a.hash, c.hash);
        let kept = self::pool(vec![a, c]);
        let removed = sweep(&kept, &ls);
        assert!(
            removed.is_empty(),
            "a reader of a kept parent stays: {removed:?}"
        );
        assert_eq!(kept.tx_hashes_ordered(), vec![a_h, c_h]);
    }

    #[test]
    fn the_block_sweep_removes_a_reference_input_reader_of_a_dropped_tx() {
        sweep_removes_a_reader_of_a_dropped_tx(false);
    }

    #[test]
    fn the_block_sweep_removes_a_collateral_reader_of_a_dropped_tx() {
        sweep_removes_a_reader_of_a_dropped_tx(true);
    }

    /// The two passes over the pool, each on its own copy of it: what left, and what stayed.
    fn both_passes(txs: &[Transaction], ls: &LedgerState) -> [(Vec<Hash32>, Vec<Hash32>); 2] {
        let slot = ls.first_slot_of_epoch(4) + 10;
        let rolled_back = Arc::new(pool(txs.to_vec()));
        let removed_by_rollback = rollback_pass(&rolled_back, ls, slot);
        let swept = pool(txs.to_vec());
        let removed_by_sweep = sweep(&swept, ls);
        [
            (removed_by_rollback, rolled_back.tx_hashes_ordered()),
            (removed_by_sweep, swept.tx_hashes_ordered()),
        ]
    }

    /// How a pooled tx uses an output of another pooled tx.
    #[derive(Clone, Copy, Debug)]
    enum Use {
        Spend,
        Read,
        Collateral,
    }

    /// A tx that uses `of` (worth 9.6 ADA) in the given way; one that does not spend it spends
    /// the on-chain 0xA2.
    fn user_of(tag: u8, of: TransactionInput, how: Use) -> Transaction {
        match how {
            Use::Spend => tx(tag, of, 9_600_000, 400_000),
            Use::Read => reader_of(tag, outpoint(0xA2, 0), of, false),
            Use::Collateral => reader_of(tag, outpoint(0xA2, 0), of, true),
        }
    }

    /// `reapplyTxs` gives each pooled tx the state that the txs kept BEFORE it left
    /// (`revalidateTxsFor'`, ouroboros-consensus 5.5.0.0 `Mempool/Impl/Common.hs` L485-496). A
    /// child that stands before its parent finds no such output and leaves; the parent stays.
    ///
    /// How the pool gets there: P is in a block and C, which uses P's output, is pooled. A fork
    /// switch undoes the block; a peer that was on the other fork all along sends P again while
    /// the switch replays, and P is appended behind C. The sync at the end of the switch is the
    /// pass here.
    #[test]
    fn a_pass_drops_a_tx_that_stands_before_the_pooled_tx_it_depends_on() {
        let ls = ledger();
        for how in [Use::Spend, Use::Read, Use::Collateral] {
            let p = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
            let c = user_of(0x02, outpoint(0x01, 0), how);
            let (p_h, c_h) = (p.hash, c.hash);
            for (removed, left) in both_passes(&[c.clone(), p.clone()], &ls) {
                assert_eq!(removed, vec![c_h], "{how:?}: C stands before P");
                assert_eq!(left, vec![p_h], "{how:?}: P needs nothing of C");
            }
            // Control: in the order of a chain both stay.
            for (removed, left) in both_passes(&[p, c], &ls) {
                assert_eq!(removed, vec![], "{how:?}: C stands behind P");
                assert_eq!(left, vec![p_h, c_h], "{how:?}");
            }
        }
    }

    /// A tx that reads an output, or names it as collateral, stays in a pass when it stands
    /// before the pooled tx that spends the output, as in a block. The output is on chain, or
    /// that of a pooled tx.
    ///
    /// The other order, the reader behind the spender, is not a pool that an insert can build:
    /// the mempool refuses the reader (`InputConflict`, every input a tx needs is checked
    /// against what the pooled txs spend), and no pass moves a tx behind another. So the pass
    /// has nothing to drop there, and what is pinned here is the refusal. What the pass would
    /// do is in [`the_view_of_a_pass_hides_what_a_kept_tx_spent`].
    #[test]
    fn a_reader_of_an_output_stays_before_its_pooled_spender_and_cannot_get_in_behind_it() {
        use dugite_mempool::MempoolError;
        let ls = ledger();
        let refused_behind = |before: &[&Transaction], spender: &Transaction, r: &Transaction| {
            let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
            for t in before {
                pool.add_tx(t.hash, (*t).clone(), 200).expect("admitted");
            }
            pool.add_tx(spender.hash, spender.clone(), 200)
                .expect("admitted");
            match pool.add_tx(r.hash, r.clone(), 200) {
                Err(MempoolError::InputConflict { claimed_by }) => claimed_by == spender.hash,
                _ => false,
            }
        };
        for how in [Use::Read, Use::Collateral] {
            // On chain: S spends 0xA1, R reads it and spends 0xA2.
            let s = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
            let r = reader_of(
                0x02,
                outpoint(0xA2, 0),
                outpoint(0xA1, 0),
                matches!(how, Use::Collateral),
            );
            let (s_h, r_h) = (s.hash, r.hash);
            assert!(refused_behind(&[], &s, &r), "{how:?}: S spent what R reads");
            for (removed, left) in both_passes(&[r, s], &ls) {
                assert_eq!(removed, vec![], "{how:?}: R is applied before S spends");
                assert_eq!(left, vec![r_h, s_h], "{how:?}");
            }

            // Of a pooled tx: P makes the output, S spends it, R reads it.
            let p = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
            let s = tx(0x03, outpoint(0x01, 0), 9_600_000, 400_000);
            let r = user_of(0x02, outpoint(0x01, 0), how);
            let (p_h, s_h, r_h) = (p.hash, s.hash, r.hash);
            assert!(refused_behind(&[&p], &s, &r), "{how:?}: S spent P's output");
            for (removed, left) in both_passes(&[p, r, s], &ls) {
                assert_eq!(removed, vec![], "{how:?}: R is applied before S spends");
                assert_eq!(left, vec![p_h, r_h, s_h], "{how:?}");
            }
        }
    }

    /// The state that a kept tx leaves lacks what the tx spent (`revalidateTxsFor'`), so a pass
    /// refuses a tx behind it that spends, reads or names as collateral the same output, on
    /// chain or of a pooled tx. No insert puts such a tx into the pool, so this judges it on the
    /// passes' own view after the spender was kept.
    #[test]
    fn the_view_of_a_pass_hides_what_a_kept_tx_spent() {
        use dugite_ledger::validation::ValidationError;
        let ls = ledger();
        let slot = ls.first_slot_of_epoch(4) + 10;
        let ctx = ls.mempool_validation_context();
        let p = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
        let on_chain = outpoint(0xA1, 0);
        let of_p = outpoint(0x01, 0);
        let s = tx(0x03, of_p.clone(), 9_600_000, 400_000);
        for (before, spender, spent) in [(vec![], &p, on_chain), (vec![&p], &s, of_p)] {
            for how in [Use::Spend, Use::Read, Use::Collateral] {
                let mut user = user_of(0x02, spent.clone(), how);
                if matches!(how, Use::Spend) {
                    // It keeps another input, or the MEMPOOL rule's `AllInputsSpent` is first.
                    user.body.inputs.push(outpoint(0xA2, 0));
                }
                let mut kept = UtxoDelta::default();
                for t in &before {
                    kept.record(&Arc::new((*t).clone()));
                }
                let view = kept.view(&ls.utxo.utxo_set);
                assert!(view.contains(&spent), "{how:?}: control, not spent yet");
                assert!(view.lookup(&spent).is_some(), "{how:?}: control");
                kept.record(&Arc::new(spender.clone()));
                let view = kept.view(&ls.utxo.utxo_set);
                assert!(!view.contains(&spent), "{how:?}");
                assert!(view.lookup(&spent).is_none(), "{how:?}");
                let params = &ls.epochs.protocol_params;
                let verdict =
                    pooled_tx_verdict(&user, &view, params, slot, &slot_config(), &ctx, false);
                let Err(PooledTxRefusal::Invalid(errors)) = verdict else {
                    panic!("{how:?}: {verdict:?}");
                };
                assert!(
                    matches!(&errors[..], [ValidationError::BadInputsUTxO(missing)]
                        if missing.iter().eq([&spent])),
                    "{how:?}: {errors:?}"
                );
            }
        }
    }

    /// A block tx whose Phase-2 verdict is `is_valid = false`: it names `regular` as an input and
    /// `collateral` as collateral, and (with `with_return`) returns change to a collateral
    /// return output. Its single regular output is NEVER created.
    fn phase2_failed_tx(
        tag: u8,
        regular: TransactionInput,
        collateral: TransactionInput,
        with_return: bool,
    ) -> Transaction {
        let mut f = tx(tag, regular, 10_000_000, 400_000);
        f.is_valid = false;
        f.body.collateral = vec![collateral];
        if with_return {
            f.body.collateral_return = Some(output(9_000_000));
        }
        f
    }

    /// The ledger as the REAL apply leaves it after a block of `txs`. Of one that failed Phase-2
    /// the collateral is consumed, the regular inputs stay, and the collateral return (if any) is
    /// created at the index the ledger's own rule gives it (`apply_collateral_consumption`;
    /// Haskell `mkCollateralTxIn`). Nothing here places an output by hand.
    ///
    /// `ApplyOnly`: the block carries no scripts, so a full validation would refuse the failed
    /// tag as a mismatch; what is under test is the UTxO effect of the apply.
    fn ledger_after(txs: &[Transaction]) -> LedgerState {
        use dugite_primitives::block::{
            Block, BlockHeader, HeaderProtocol, OperationalCert, Point, ProtocolVersion, Tip,
            VrfOutput,
        };
        use dugite_primitives::time::BlockNo;

        let mut ls = ledger();
        let prev = Hash32::from_bytes([0xAA; 32]);
        ls.tip = Tip {
            point: Point::Specific(SlotNo(ls.first_slot_of_epoch(4) + 5), prev),
            block_number: BlockNo(10),
        };
        let block = Block {
            header: BlockHeader {
                header_hash: Hash32::from_bytes([0xBB; 32]),
                prev_hash: prev,
                issuer_vkey: vec![],
                vrf_vkey: vec![],
                vrf_result: VrfOutput {
                    output: vec![],
                    proof: vec![],
                },
                nonce_vrf_output: vec![],
                nonce_vrf_proof: vec![],
                header_protocol: HeaderProtocol::Praos,
                leios: None,
                block_number: BlockNo(11),
                slot: SlotNo(ls.first_slot_of_epoch(4) + 10),
                epoch_nonce: Hash32::ZERO,
                body_size: 0,
                body_hash: Hash32::ZERO,
                operational_cert: OperationalCert {
                    hot_vkey: vec![],
                    sequence_number: 0,
                    kes_period: 0,
                    sigma: vec![],
                },
                protocol_version: ProtocolVersion {
                    major: 10,
                    minor: 0,
                },
                kes_signature: vec![],
            },
            transactions: txs.to_vec(),
            era: Era::Conway,
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        };
        ls.apply_block(&block, dugite_ledger::state::BlockValidationMode::ApplyOnly)
            .expect("the real ledger applies the block");
        ls
    }

    /// The sweep, compared with one that asks the whole rules for every tx: the check of the
    /// inputs that [`pooled_tx_verdict`] makes first must not change what leaves the pool.
    fn sweep(pool: &dugite_mempool::Mempool, ls: &LedgerState) -> Vec<Hash32> {
        let ctx = ls.mempool_validation_context();
        let slot = ls.first_slot_of_epoch(4) + 10;
        let params = &ls.epochs.protocol_params;
        let copy = self::pool(
            pool.tx_hashes_ordered()
                .iter()
                .map(|h| pool.get_tx(h).expect("pooled"))
                .collect(),
        );
        let mut made = UtxoDelta::default();
        let by_the_rules = copy.revalidate_all(|tx| {
            let major = params.protocol_version_major;
            let view = made.view(&ls.utxo.utxo_set);
            let kept = dugite_tx_admission::mempool_only_refusal(tx, &ctx, major, &view).is_none()
                && dugite_ledger::validation::reapply_tx_for_mempool_with_phase2(
                    tx,
                    &view,
                    params,
                    slot,
                    0,
                    Some(&slot_config()),
                    ctx.clone(),
                    false,
                )
                .is_ok();
            if kept {
                made.record(&Arc::new(tx.clone()));
            }
            kept
        });
        let removed = sync_pool(pool, ls, ls.era, slot, &slot_config(), false);
        assert_eq!(removed, by_the_rules, "refused by the whole rules");
        assert_eq!(pool.tx_hashes_ordered(), copy.tx_hashes_ordered());
        removed
    }

    /// A missing input refuses a pooled tx whichever kind it is and whatever the tx's
    /// `is_valid`, and with it the tx that reads its output; present, the tx stays. `sweep`
    /// compares each case with the whole rules.
    #[test]
    fn a_missing_input_of_any_kind_refuses_a_pooled_tx() {
        for major in [8, 10] {
            let mut ls = ledger();
            ls.epochs.protocol_params.protocol_version_major = major;
            for is_valid in [true, false] {
                for kind in ["none", "spent", "collateral", "read"] {
                    let at = |k: &str, tag: u8| outpoint(if kind == k { 0xA9 } else { tag }, 0);
                    let mut a = tx(0x01, at("spent", 0xA1), 10_000_000, 400_000);
                    a.is_valid = is_valid;
                    a.body.collateral = vec![at("collateral", 0xA2)];
                    a.body.reference_inputs = vec![at("read", 0xA2)];
                    let child = tx(0x02, outpoint(0x01, 0), 9_600_000, 400_000);
                    let (a_h, child_h) = (a.hash, child.hash);
                    let pool = pool(vec![a, child]);
                    let removed = sweep(&pool, &ls);
                    let case = format!("{major}, is_valid {is_valid}, missing: {kind}");
                    if kind == "none" && is_valid {
                        assert_eq!(removed, vec![], "{case}");
                        assert_eq!(pool.tx_hashes_ordered(), vec![a_h, child_h], "{case}");
                    } else {
                        assert_eq!(removed[0], a_h, "{case}");
                        assert!(pool.is_empty(), "{case}");
                    }
                }
            }
        }
    }

    /// A revalidation runs the MEMPOOL rule in Conway (`Conway.hs:57`), so a pooled tx whose
    /// spending inputs are all gone is refused by its first check: ahead of the vote of an
    /// unelected member, and not in Babbage. With one input left the LEDGER names the other.
    #[test]
    fn the_verdict_tells_a_tx_whose_inputs_are_all_spent_from_one_with_a_spent_input() {
        let mut ls = ledger_with_committee_hot_key(false);
        let (gone, left) = (outpoint(0xA9, 0), outpoint(0xA1, 0));
        let spender = tx(0x01, gone.clone(), 10_000_000, 400_000);
        let mut half = spender.clone();
        half.body.inputs.push(left);
        let voter = committee_vote_tx(0x05, gone.clone());
        for major in [8, 10] {
            ls.epochs.protocol_params.protocol_version_major = major;
            let ctx = ls.mempool_validation_context();
            let slot = ls.first_slot_of_epoch(4) + 10;
            for (tx, all_spent) in [(&spender, true), (&voter, true), (&half, false)] {
                let verdict = pooled_tx_verdict(
                    tx,
                    &ls.utxo.utxo_set,
                    &ls.epochs.protocol_params,
                    slot,
                    &slot_config(),
                    &ctx,
                    false,
                );
                match verdict {
                    Err(PooledTxRefusal::AllInputsSpent) => {
                        assert!(major == 10 && all_spent, "PV {major}: {:?}", tx.body.inputs)
                    }
                    Err(PooledTxRefusal::Invalid(errors)) => {
                        assert!(major == 8 || !all_spent, "PV {major}: {errors:?}");
                        assert!(
                            matches!(&errors[..], [ValidationError::BadInputsUTxO(missing)]
                                if missing[..] == [gone.clone()]),
                            "PV {major}: {errors:?}"
                        );
                    }
                    other => panic!("PV {major}: {other:?}"),
                }
            }
        }
    }

    /// The views say whether an output exists as their `lookup` does, on the chain and in the
    /// pool, and copy no pooled output for it.
    #[test]
    fn the_views_ask_whether_an_output_exists_without_copying_it() {
        let ls = ledger();
        let pool = pool(vec![tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000)]);
        let view = LivePoolView {
            on_chain: &ls.utxo.utxo_set,
            pool: &pool,
        };
        for (input, exists) in [
            (outpoint(0xA2, 0), true),
            (outpoint(0x01, 0), true),
            (outpoint(0x01, 1), false),
            (outpoint(0xA9, 0), false),
        ] {
            let before = pool.virtual_outputs_copied();
            assert_eq!(view.contains(&input), exists, "{input}");
            assert_eq!(UtxoViewRef(&view).contains(&input), exists, "{input}");
            assert_eq!(pool.virtual_outputs_copied(), before, "copied: {input}");
            assert_eq!(view.lookup(&input).is_some(), exists, "{input}");
        }
    }

    /// A stored output that does not decode stops the sweep, whichever kind of input names it.
    /// The tx neither stays as valid nor leaves as one whose input is missing.
    #[test]
    fn an_input_that_does_not_decode_stops_the_sweep() {
        use dugite_ledger::utxo_store::UtxoStore;
        use std::panic::{catch_unwind, AssertUnwindSafe};
        for kind in ["none", "spent", "collateral", "read"] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = UtxoStore::open(dir.path()).unwrap();
            for tag in [0xA1, 0xA2] {
                store.insert(outpoint(tag, 0), output(10_000_000));
            }
            store.flush().unwrap();
            drop(store);
            let mut tree =
                dugite_lsm::LsmTree::open(dir.path(), dugite_lsm::LsmConfig::default()).unwrap();
            let mut key = vec![0xEE_u8; 32];
            key.extend([0; 4]);
            tree.insert(&key.into(), &vec![0xDE_u8, 0xAD].into())
                .unwrap();
            tree.flush().unwrap();
            drop(tree);
            let mut ls = ledger();
            ls.utxo
                .utxo_set
                .attach_store(UtxoStore::open(dir.path()).unwrap());

            let at = |k: &str, tag: u8| outpoint(if kind == k { 0xEE } else { tag }, 0);
            let mut a = tx(0x01, at("spent", 0xA1), 10_000_000, 400_000);
            a.body.collateral = vec![at("collateral", 0xA2)];
            a.body.reference_inputs = vec![at("read", 0xA2)];
            let pool = pool(vec![a]);
            let slot = ls.first_slot_of_epoch(4) + 10;
            let swept = catch_unwind(AssertUnwindSafe(|| {
                sync_pool(&pool, &ls, ls.era, slot, &slot_config(), false)
            }));
            if kind == "none" {
                assert_eq!(swept.expect("control: every output decodes"), vec![]);
            } else {
                let panic = swept.expect_err(kind);
                let why = panic.downcast_ref::<String>().expect("a message");
                assert!(why.contains("does not decode"), "{kind}: {why}");
            }
            assert_eq!(pool.len(), 1, "{kind}: the tx did not leave as invalid");
        }
    }

    /// Four txs leave: one lost its input to the block, two depend on it (the second only
    /// through the first), and one expired. That is no warning, and one info line that names
    /// all four with a reason each.
    #[test]
    fn a_sweep_names_every_tx_that_leaves_in_one_info_line() {
        use tracing_subscriber::layer::{Context, SubscriberExt};
        #[derive(Default)]
        struct Seen {
            warnings: usize,
            infos: Vec<std::collections::BTreeMap<&'static str, String>>,
        }
        struct Fields(std::collections::BTreeMap<&'static str, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name(), format!("{value:?}"));
            }
        }
        struct Record(Arc<std::sync::Mutex<Seen>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Record {
            fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
                let mut seen = self.0.lock().unwrap();
                match *event.metadata().level() {
                    tracing::Level::ERROR | tracing::Level::WARN => seen.warnings += 1,
                    tracing::Level::INFO => {
                        let mut fields = Fields(Default::default());
                        event.record(&mut fields);
                        // Not the line on the pool's capacity.
                        if fields.0.contains_key("removed") {
                            seen.infos.push(fields.0);
                        }
                    }
                    _ => {}
                }
            }
        }
        let ls = ledger();
        let slot = ls.first_slot_of_epoch(4) + 10;
        let lost = tx(0x01, outpoint(0xA9, 0), 10_000_000, 400_000);
        let child = tx(0x02, outpoint(0x01, 0), 9_600_000, 400_000);
        let grandchild = tx(0x05, outpoint(0x02, 0), 9_200_000, 400_000);
        let mut expired = tx(0x03, outpoint(0xA1, 0), 10_000_000, 400_000);
        expired.body.ttl = Some(SlotNo(slot));
        let stays = tx(0x04, outpoint(0xA2, 0), 10_000_000, 400_000);
        let hashes = [lost.hash, child.hash, grandchild.hash, expired.hash];
        let pool = pool(vec![lost, child, expired, grandchild, stays]);
        let seen = Arc::new(std::sync::Mutex::new(Seen::default()));
        let subscriber = tracing_subscriber::registry().with(Record(seen.clone()));
        crate::test_log::keep_callsites_live();
        let removed = tracing::subscriber::with_default(subscriber, || {
            sync_pool(&pool, &ls, ls.era, slot, &slot_config(), false)
        });
        assert_eq!(pool.len(), 1);
        let [lost_h, child_h, grandchild_h, expired_h] = hashes;
        let in_order = [lost_h, child_h, expired_h, grandchild_h];
        assert_eq!(removed, in_order, "in the pool's order");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.warnings, 0);
        assert_eq!(seen.infos.len(), 1, "{:?}", seen.infos);
        let line = &seen.infos[0];
        assert_eq!((&*line["removed"], &*line["remaining"]), ("4", "1"));
        let [lost, child, grandchild, expired] = hashes;
        let txs = &line["txs"];
        let reason_of = |hash: Hash32| {
            let (_, rest) = txs
                .split_once(&format!("{hash}: "))
                .unwrap_or_else(|| panic!("{hash} is not named in {txs}"));
            rest.to_string()
        };
        assert!(
            reason_of(lost).starts_with(dugite_tx_admission::ALL_INPUTS_SPENT_TEXT),
            "{txs}"
        );
        for dependent in [child, grandchild] {
            assert!(
                reason_of(dependent).starts_with(dugite_tx_admission::ALL_INPUTS_SPENT_TEXT),
                "judged like the others: {txs}"
            );
        }
        assert!(reason_of(expired).contains("TTL expired"), "{txs}");
    }

    /// The ledger consumes only the COLLATERAL of a tx whose Phase-2 verdict is false
    /// (`Babbage.updateUTxOState`, `Phase2Invalid`), so a pooled tx that spends such a tx's
    /// REGULAR input is still valid after the block and must stay.
    #[test]
    fn a_phase2_failed_block_tx_does_not_evict_a_pooled_spender_of_its_regular_input() {
        let f = phase2_failed_tx(0xF1, outpoint(0xA1, 0), outpoint(0xA2, 0), false);
        let ls = ledger_after(&[f]);
        let p = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
        let p_h = p.hash;
        let pool = pool(vec![p]);
        let removed = sweep(&pool, &ls);
        assert!(
            removed.is_empty() && pool.contains(&p_h),
            "P spends an input the ledger left unspent and must stay; swept {removed:?}"
        );
    }

    /// Control: the collateral IS consumed, so a pooled tx that spends it is evicted.
    #[test]
    fn a_phase2_failed_block_tx_evicts_a_pooled_spender_of_its_collateral() {
        let f = phase2_failed_tx(0xF1, outpoint(0xA1, 0), outpoint(0xA2, 0), true);
        let ls = ledger_after(&[f]);
        let q = tx(0x02, outpoint(0xA2, 0), 10_000_000, 400_000);
        let q_h = q.hash;
        let pool = pool(vec![q]);
        assert_eq!(sweep(&pool, &ls), vec![q_h]);
        assert!(pool.is_empty());
    }

    /// The block includes the pooled A and a tx B, not pooled, that spends A's output. Whoever
    /// names that output after the block is refused, though A made it while it was pooled; a
    /// tx that spends B's output stays.
    #[test]
    fn an_output_the_block_made_and_spent_is_gone_for_every_pooled_tx() {
        let a = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
        let b = tx(0x02, outpoint(0x01, 0), 9_600_000, 400_000);
        let ls = ledger_after(&[a.clone(), b]);
        for names in ["spends", "reads", "pledges"] {
            let c = match names {
                "spends" => tx(0x03, outpoint(0x01, 0), 9_600_000, 400_000),
                _ => reader_of(
                    0x03,
                    outpoint(0xA2, 0),
                    outpoint(0x01, 0),
                    names == "pledges",
                ),
            };
            let d = tx(0x04, outpoint(0x02, 0), 9_200_000, 400_000);
            let (c_h, d_h) = (c.hash, d.hash);
            let pool = pool(vec![a.clone(), c, d]);
            pool.remove_txs_with_reason(&[a.hash], dugite_mempool::MempoolRemoveReason::Mined);
            assert_eq!(sweep(&pool, &ls), vec![c_h], "C {names} the output");
            assert_eq!(pool.tx_hashes_ordered(), vec![d_h], "C {names} the output");
        }
    }

    /// The ledger decides when a tx expires. A Shelley `ttl` is the LAST slot the tx is valid in
    /// (`Shelley/Rules/Utxo.hs`, `validateTimeToLive`: `ttl >= slot`), from Allegra on the bound
    /// is the first slot it is not (`inInterval`). The sweep used to apply the later rule to
    /// both, and dropped a Shelley tx one slot early.
    #[test]
    fn a_pooled_tx_expires_at_the_slot_its_era_says() {
        for (major, last_valid) in [(2, 0), (10, 1)] {
            let mut ls = ledger();
            ls.epochs.protocol_params.protocol_version_major = major;
            let slot = ls.first_slot_of_epoch(4) + 10;
            for (ttl, stays) in [(slot + last_valid, true), (slot + last_valid - 1, false)] {
                let mut t = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
                t.body.ttl = Some(SlotNo(ttl));
                let pool = pool(vec![t]);
                sweep(&pool, &ls);
                assert_eq!(
                    pool.len() == 1,
                    stays,
                    "protocol version {major}, ttl {ttl} at slot {slot}"
                );
            }
        }
    }

    /// The interval of a sub-transaction bounds the transaction too (`Rules/SubUtxo.hs`,
    /// `validateOutsideValidityIntervalUTxO`): the sweep after a block, the pass after a rollback
    /// and the choice of a block's transactions all leave it out from the slot it ends at.
    #[test]
    fn a_pooled_tx_expires_with_its_sub_transaction() {
        let mut ls = ledger();
        ls.era = Era::Dijkstra;
        let params = &mut ls.epochs.protocol_params;
        params.protocol_version_major = 12;
        let genesis = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
        params.dijkstra = Some(genesis.pparams);
        let slot = mempool_slot(&ls.tip.point).0;
        for (ends, stays) in [(slot + 1, true), (slot, false)] {
            let mut t = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
            t.era = Era::Dijkstra;
            let mut sub = SubTransaction {
                tx_id: Hash32::from_bytes([0xE0; 32]),
                inputs: vec![outpoint(0xA2, 0)],
                outputs: vec![output(10_000_000)],
                ttl: Some(SlotNo(ends)),
                ..Default::default()
            };
            let witness = byron_fixture::witness(&sub.tx_id);
            sub.witness_set.vkey_witnesses = vec![witness];
            t.body.sub_transactions = vec![sub];
            let left = |pool: &dugite_mempool::Mempool| (pool.len() == 1, ends);

            let swept = pool(vec![t.clone()]);
            sync_pool(&swept, &ls, ls.era, slot, &slot_config(), false);
            assert_eq!(left(&swept), (stays, ends));

            let rolled_back = Arc::new(pool(vec![t.clone()]));
            rollback_pass(&rolled_back, &ls, slot);
            assert_eq!(left(&rolled_back), (stays, ends));

            let forged = pool(vec![t]);
            let of_block =
                forged.get_txs_for_block_with_ex_units_at(9, 90_000, 9, 9, Some(SlotNo(slot)));
            assert_eq!(of_block.len() == 1, stays);
            forged.evict_expired(SlotNo(slot));
            assert_eq!(left(&forged), (stays, ends));
        }
    }

    /// What the sweep costs at a full pool: when the block spent no pooled input, and when it
    /// spent every one of them. The times are printed, not judged. In release:
    /// `cargo nextest run --release -p dugite-node --run-ignored only -E
    /// 'test(sweep_cost_at_a_full_pool)' --no-capture`
    #[test]
    #[ignore = "a measurement, run by hand in release"]
    fn sweep_cost_at_a_full_pool() {
        let count = dugite_mempool::MempoolConfig::default().max_transactions as u32;
        let id = |n: u32, kind: u8| {
            let mut hash = [kind; 32];
            hash[..4].copy_from_slice(&n.to_be_bytes());
            Hash32::from_bytes(hash)
        };
        let input = |n: u32| TransactionInput {
            transaction_id: id(n, 0xC1),
            index: 0,
        };
        for spent_by_the_block in [false, true] {
            let mut ls = ledger();
            let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig {
                max_bytes: 1 << 30,
                ..Default::default()
            });
            for n in 0..count {
                if !spent_by_the_block {
                    ls.utxo.utxo_set.insert(input(n), output(10_000_000));
                }
                let mut t = tx(0, input(n), 10_000_000, 400_000);
                t.hash = id(n, 0xC2);
                t.witness_set.vkey_witnesses = vec![byron_fixture::witness(&t.hash)];
                pool.add_tx(t.hash, t, 200).expect("room");
            }
            let start = std::time::Instant::now();
            let refused = sweep(&pool, &ls).len() as u32;
            let took = start.elapsed();
            assert_eq!(refused, if spent_by_the_block { count } else { 0 });
            println!("SWEEP COST {count} pooled txs, {refused} refused: {took:?}");
        }
    }

    /// The collateral return is output number `|outputs|` of the failed tx (`mkCollateralTxIn`),
    /// and it exists after the block; a pooled tx that spends it stays. The failed tx's regular
    /// outputs are never created, so one that spends output 0 is evicted.
    #[test]
    fn a_pooled_tx_spending_the_collateral_return_of_a_phase2_failed_tx_stays() {
        let f = phase2_failed_tx(0xF1, outpoint(0xA1, 0), outpoint(0xA2, 0), true);
        let ls = ledger_after(std::slice::from_ref(&f));
        assert_eq!(f.body.outputs.len(), 1);
        // The real apply put the return at (F, |outputs|) and created no regular output.
        assert!(ls.utxo.utxo_set.contains(&outpoint(0xF1, 1)));
        assert!(!ls.utxo.utxo_set.contains(&outpoint(0xF1, 0)));
        let on_return = tx(0x03, outpoint(0xF1, 1), 9_000_000, 400_000);
        let on_regular = tx(0x04, outpoint(0xF1, 0), 9_000_000, 400_000);
        let (ret_h, reg_h) = (on_return.hash, on_regular.hash);
        let pool = pool(vec![on_return, on_regular]);
        let removed = sweep(&pool, &ls);
        assert_eq!(
            removed,
            vec![reg_h],
            "only the spender of the never-created output goes"
        );
        assert!(pool.contains(&ret_h));
    }

    /// Control: a Phase-2-valid block tx consumes its regular inputs.
    #[test]
    fn a_valid_block_tx_evicts_a_pooled_spender_of_its_input() {
        let valid = tx(0x05, outpoint(0xA1, 0), 10_000_000, 400_000);
        let p = tx(0x01, outpoint(0xA1, 0), 10_000_000, 400_000);
        let p_h = p.hash;
        let pool = pool(vec![p]);
        let removed = sweep(&pool, &ledger_after(&[valid]));
        assert_eq!(removed, vec![p_h]);
    }

    /// A chain [A rejected, B spends A, C spends B] reports all three removed, so the rollback's
    /// log says evicted = 3 and revalidated = 0 (the node logs the length of this list).
    #[test]
    fn the_rollback_pass_reports_the_cascaded_descendants_of_a_dropped_tx() {
        let ls = ledger();
        let a = tx(0x01, outpoint(0xA9, 0), 10_000_000, 400_000);
        let b = tx(0x02, outpoint(0x01, 0), 9_600_000, 400_000);
        let c = tx(0x03, outpoint(0x02, 0), 9_200_000, 400_000);
        let all = vec![a.hash, b.hash, c.hash];
        let pool = Arc::new(pool(vec![a, b, c]));
        let slot = ls.first_slot_of_epoch(4) + 10;
        let removed = rollback_pass(&pool, &ls, slot);
        assert_eq!(removed, all);
        assert!(pool.is_empty());
    }

    /// A ledger at PV 10 whose committee has one authorised hot key; `elected` makes its cold key
    /// an enacted member (not expired), otherwise it is unelected.
    fn ledger_with_committee_hot_key(elected: bool) -> LedgerState {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        let mut ls = ledger();
        let cold = Credential::VerificationKey(Hash28::from_bytes([0x66; 28])).to_typed_hash32();
        let hot = Credential::VerificationKey(Hash28::from_bytes(byron_fixture::root()))
            .to_typed_hash32();
        let gov = std::sync::Arc::make_mut(&mut ls.gov.governance);
        gov.committee_hot_keys.insert(cold, hot);
        if elected {
            gov.committee_expiration
                .insert(cold, dugite_primitives::time::EpochNo(100));
        }
        // The proposal the vote targets is LIVE, so the plain reapply has nothing to refuse
        // the vote for: only the MEMPOOL rule's refusal can remove an unelected voter.
        gov.proposals.insert(
            GovActionId {
                transaction_id: Hash32::from_bytes([0x99; 32]),
                action_index: 0,
            },
            dugite_ledger::state::ProposalState {
                procedure: ProposalProcedure {
                    deposit: Lovelace(0),
                    return_addr: vec![],
                    gov_action: GovAction::ParameterChange {
                        prev_action_id: None,
                        protocol_param_update: Box::default(),
                        policy_hash: None,
                    },
                    anchor: Anchor {
                        url: String::new(),
                        data_hash: Hash32::ZERO,
                    },
                },
                proposed_epoch: dugite_primitives::time::EpochNo(3),
                expires_epoch: dugite_primitives::time::EpochNo(100),
                yes_votes: 0,
                no_votes: 0,
                abstain_votes: 0,
                submission_index: 0,
            },
        );
        ls
    }

    /// A tx on an on-chain input that votes as the committee member whose hot key is the
    /// fixture key (so its own witness covers the vote).
    fn committee_vote_tx(tag: u8, input: TransactionInput) -> Transaction {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        let mut t = tx(tag, input, 10_000_000, 400_000);
        t.body.voting_procedures.insert(
            Voter::ConstitutionalCommittee(Credential::VerificationKey(Hash28::from_bytes(
                byron_fixture::root(),
            ))),
            BTreeMap::from([(
                GovActionId {
                    transaction_id: Hash32::from_bytes([0x99; 32]),
                    action_index: 0,
                },
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            )]),
        );
        t
    }

    /// The shared verdict raises the MEMPOOL rule's own refusal (`Conway/Rules/Mempool.hs`
    /// L122-134: below PV 11, a vote by a committee member with an authorised hot key who is not
    /// in the enacted committee) as `UnelectedCommitteeVoter`. The vote targets a LIVE proposal,
    /// so the plain reapply accepts it (an ELECTED member's vote is `Ok`) and only the MEMPOOL
    /// refusal can remove the unelected voter. The rollback pass, the block sweep and the forge
    /// snapshot all leave it out and keep a tx that does not vote.
    #[test]
    fn the_verdict_refuses_a_vote_by_an_unelected_committee_member_and_all_three_paths_apply_it() {
        let slot = ledger().first_slot_of_epoch(4) + 10;

        for elected in [false, true] {
            let ls = ledger_with_committee_hot_key(elected);
            let ctx = ls.mempool_validation_context();
            let voter = committee_vote_tx(0x05, outpoint(0xA1, 0));
            let plain = tx(0x06, outpoint(0xA2, 0), 10_000_000, 400_000);
            let (voter_h, plain_h) = (voter.hash, plain.hash);

            let verdict = pooled_tx_verdict(
                &voter,
                &ls.utxo.utxo_set,
                &ls.epochs.protocol_params,
                slot,
                &slot_config(),
                &ctx,
                false,
            );
            if elected {
                assert!(
                    verdict.is_ok(),
                    "an elected member's vote applies: {verdict:?}"
                );
            } else {
                assert!(
                    matches!(verdict, Err(PooledTxRefusal::UnelectedCommitteeVoters(_))),
                    "{verdict:?}"
                );
            }

            let expected_removed = if elected { vec![] } else { vec![voter_h] };
            let expected_pool = if elected {
                vec![voter_h, plain_h]
            } else {
                vec![plain_h]
            };

            let after_rollback = Arc::new(pool(vec![voter.clone(), plain.clone()]));
            let removed = rollback_pass(&after_rollback, &ls, slot);
            assert_eq!(
                removed, expected_removed,
                "rollback pass, elected={elected}"
            );
            assert_eq!(after_rollback.tx_hashes_ordered(), expected_pool);

            let after_block = pool(vec![voter.clone(), plain.clone()]);
            let swept = sweep(&after_block, &ls);
            assert_eq!(swept, expected_removed, "block sweep, elected={elected}");
            assert_eq!(after_block.tx_hashes_ordered(), expected_pool);

            // The forge snapshot leaves the pool untouched and selects the same set.
            let forge_pool = pool(vec![voter, plain]);
            assert_eq!(
                snapshot(&forge_pool, &ls, slot),
                expected_pool,
                "forge snapshot, elected={elected}"
            );
            assert_eq!(forge_pool.len(), 2, "the snapshot does not modify the pool");
        }
    }

    /// The pool a forger sees after a revalidation pass dropped a parent, forged and then
    /// applied by the REAL ledger (`apply_block` under `ValidateAll`, on a fresh clone of the
    /// pre-forge ledger).
    ///
    /// Pool, in FIFO order: a valid chain A -> B -> C, with D reading B's output as a reference
    /// input and E naming it as collateral BEFORE C spends it (a reader after the spender would
    /// fail the real ledger, and the forge leaves it out); and a dropped family whose parent P
    /// has an
    /// input the ledger does not hold, with Q spending P's output, R reading it as a reference
    /// input and S naming it as collateral. The pass (`by_sweep`: the post-block sweep, else
    /// the rollback pass) must remove P, Q, R and S and leave the rest; the forged body must be
    /// exactly A..E, and the real ledger must apply it.
    fn forged_block_from_a_pool_after_a_dropped_parent_applies(by_sweep: bool) {
        use dugite_primitives::block::{
            Block, BlockHeader, HeaderProtocol, OperationalCert, Point, ProtocolVersion, Tip,
            VrfOutput,
        };
        use dugite_primitives::time::BlockNo;

        let mut ls = ledger();
        for tag in [0xA3u8, 0xA4, 0xA5, 0xA6] {
            ls.utxo
                .utxo_set
                .insert(outpoint(tag, 0), output(10_000_000));
        }
        let prev = Hash32::from_bytes([0xAA; 32]);
        let tip_slot = ls.first_slot_of_epoch(4) + 5;
        ls.tip = Tip {
            point: Point::Specific(SlotNo(tip_slot), prev),
            block_number: BlockNo(10),
        };
        let slot = ls.first_slot_of_epoch(4) + 10;

        let a = tx(0x11, outpoint(0xA1, 0), 10_000_000, 400_000);
        let b = tx(0x12, outpoint(0x11, 0), 9_600_000, 400_000);
        let c = tx(0x13, outpoint(0x12, 0), 9_200_000, 400_000);
        let d = reader_of(0x14, outpoint(0xA3, 0), outpoint(0x12, 0), false);
        let e = reader_of(0x15, outpoint(0xA4, 0), outpoint(0x12, 0), true);
        // P's input is on no ledger here.
        let p = tx(0x21, outpoint(0xA9, 0), 10_000_000, 400_000);
        let q = tx(0x22, outpoint(0x21, 0), 9_600_000, 400_000);
        let r = reader_of(0x23, outpoint(0xA5, 0), outpoint(0x21, 0), false);
        let s = reader_of(0x24, outpoint(0xA6, 0), outpoint(0x21, 0), true);
        let valid: Vec<Hash32> = [&a, &b, &d, &e, &c].iter().map(|t| t.hash).collect();
        let dropped: Vec<Hash32> = [&p, &r, &s, &q].iter().map(|t| t.hash).collect();
        // Q and C come after the readers: the pool takes no reader of an output that is spent.
        let pool = Arc::new(pool(vec![a, p, b, d, r, e, s, q, c]));

        // The pass removes the dropped parent and every tx that reads or spends its outputs.
        let removed = if by_sweep {
            sweep(&pool, &ls)
        } else {
            rollback_pass(&pool, &ls, slot)
        };
        // Forge through the production snapshot path.
        let basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
        let forged = forge_snapshot(
            &pool,
            &LedgerView::tip(&ls),
            &slot_config(),
            SlotNo(slot),
            Some(&basis),
            500,
            &Default::default(),
            &|| false,
        );
        let forged_hashes: Vec<Hash32> = forged.iter().map(|t| t.hash).collect();

        // The real ledger applies it, with full validation, on a fresh clone of the pre-forge
        // ledger.
        let block = Block {
            header: BlockHeader {
                header_hash: Hash32::from_bytes([0xBB; 32]),
                prev_hash: prev,
                issuer_vkey: vec![],
                vrf_vkey: vec![],
                vrf_result: VrfOutput {
                    output: vec![],
                    proof: vec![],
                },
                nonce_vrf_output: vec![],
                nonce_vrf_proof: vec![],
                header_protocol: HeaderProtocol::Praos,
                leios: None,
                block_number: BlockNo(11),
                slot: SlotNo(slot),
                epoch_nonce: Hash32::ZERO,
                body_size: 0,
                body_hash: Hash32::ZERO,
                operational_cert: OperationalCert {
                    hot_vkey: vec![],
                    sequence_number: 0,
                    kes_period: 0,
                    sigma: vec![],
                },
                protocol_version: ProtocolVersion {
                    major: 10,
                    minor: 0,
                },
                kes_signature: vec![],
            },
            transactions: forged,
            era: Era::Conway,
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        };
        let mut fresh = ls.clone();
        fresh
            .apply_block(
                &block,
                dugite_ledger::state::BlockValidationMode::ValidateAll,
            )
            .expect("the real ledger applies the forged block");
        assert_eq!(fresh.tip.block_number, BlockNo(11));
        // The chain's last output and the readers' own outputs are on chain.
        assert!(fresh.utxo.utxo_set.contains(&outpoint(0x13, 0)));
        assert!(!fresh.utxo.utxo_set.contains(&outpoint(0x21, 0)));

        // Only then what the passes and the forge did, so a block the real ledger refuses is
        // reported as that first.
        // Both report everything that left the pool (Q, R and S went with P: Q along the
        // spending edge, R and S along the reference and collateral edges).
        assert_eq!(removed, dropped, "the pass removes P and its dependents");
        assert_eq!(pool.tx_hashes_ordered(), valid, "and keeps the valid chain");
        assert_eq!(forged_hashes, valid, "the block body is the valid chain");
        assert!(
            dropped.iter().all(|h| !forged_hashes.contains(h)),
            "no dependent of the dropped parent is forged"
        );
    }

    #[test]
    fn a_block_forged_after_the_rollback_pass_dropped_a_parent_applies_under_the_real_ledger() {
        forged_block_from_a_pool_after_a_dropped_parent_applies(false);
    }

    #[test]
    fn a_block_forged_after_the_sweep_dropped_a_parent_applies_under_the_real_ledger() {
        forged_block_from_a_pool_after_a_dropped_parent_applies(true);
    }

    /// A tx spending the output of a tx the snapshot dropped is dropped too: the pool's
    /// virtual UTxO still lists the parent's outputs, but the parent is not in the block.
    #[test]
    fn a_child_of_a_dropped_tx_is_dropped_with_it() {
        let ls = ledger();
        let parent = tx(0x01, outpoint(0xA1, 0), 10_000_000, 200_000);
        // The child pays the new minimum on its own, so only the dependency can exclude it.
        let child = tx(0x03, outpoint(0x01, 0), 9_800_000, 600_000);
        let other = tx(0x02, outpoint(0xA2, 0), 10_000_000, 600_000);
        let (parent_h, child_h, other_h) = (parent.hash, child.hash, other.hash);
        let pool = pool(vec![parent, child, other]);
        let next_epoch = ls.first_slot_of_epoch(5) + 10;

        assert_eq!(
            snapshot(&pool, &ls, ls.first_slot_of_epoch(4) + 10),
            vec![parent_h, child_h, other_h]
        );
        assert_eq!(snapshot(&pool, &ls, next_epoch), vec![other_h]);
    }

    /// The forge path takes its transactions from the ticked snapshot, not straight from the
    /// pool (a `Node` cannot be built in a unit test, so the call site is pinned at the source).
    #[test]
    fn the_forge_path_selects_through_the_ticked_snapshot() {
        let src = include_str!("forge_task.rs");
        let forge = src
            .find("\"TraceForgeTickedLedgerState\"")
            .expect("the forge step exists");
        let tail = &src[forge..];
        assert_eq!(src.matches(" forge_snapshots(\n").count(), 1, "in `choose`");
        let snapshot = tail
            .find(".choose(&on, slot, is_tip")
            .expect("the forger selects through the ticked snapshot");
        let forge_block = tail
            .find("crate::forge::forge_announcing_block(")
            .expect("and then forges");
        assert!(snapshot < forge_block);
        assert!(
            !src.contains("get_txs_for_block"),
            "no unfiltered pool selection between the tick and the forge"
        );
    }

    /// On the state before the newest block the pool's Phase-2 results are never used, whatever
    /// basis is recorded: they were obtained on the state after it.
    #[test]
    fn phase2_runs_again_on_the_state_before_the_newest_block() {
        use dugite_ledger::ledger_seq::LedgerSeq;
        use dugite_ledger::state::ledger_view::ParentState;
        let mut ls = ledger();
        let slot = ls.first_slot_of_epoch(4) + 10;
        ls.tip.point = dugite_primitives::block::Point::Specific(
            SlotNo(slot - 5),
            Hash32::from_bytes([0xAA; 32]),
        );
        let mut seq = LedgerSeq::with_defaults(ls.clone_without_utxos(), 40);
        let block = block_on(&ls, slot, vec![]);
        let delta = ls
            .apply_block_with_delta(&block, dugite_ledger::state::BlockValidationMode::ApplyOnly)
            .expect("an empty block applies");
        seq.push(delta);
        let basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
        let pool = pool(vec![tx(0x01, outpoint(0xA1, 0), 10_000_000, 600_000)]);
        let reruns = |base: &LedgerView<'_>| {
            let mut seen = Vec::new();
            forge_snapshot_by(
                &pool,
                base,
                SlotNo(slot),
                Some(&basis),
                500,
                Room::Block,
                &|| false,
                |_, _, _, rerun| {
                    seen.push(rerun);
                    Ok(0)
                },
            );
            seen
        };
        assert_eq!(reruns(&LedgerView::tip(&ls)), [false]);
        let parent = ParentState::rebuild(&seq).expect("a block to undo");
        let view = LedgerView::parent(&ls, &parent).expect("the newest block");
        assert_eq!(reruns(&view), [true]);
    }

    /// The Phase-2 re-run flag reaches the verdict, with the TICKED parameters: set when the
    /// ticked protocol version differs from the recorded basis, set when none is recorded,
    /// clear when they match. (Forcing the flag false in the selection fails this.)
    #[test]
    fn the_phase2_rerun_flag_follows_the_ticked_basis() {
        let mut ls = ledger();
        // The boundary also moves the protocol version 10 -> 11.
        let mut next = ls.epochs.protocol_params.clone();
        next.protocol_version_major = 11;
        std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
            dugite_ledger::state::FuturePParams::DefinitePParamsUpdate(Box::new(next));
        let tx = tx(0x01, outpoint(0xA1, 0), 10_000_000, 600_000);
        let hash = tx.hash;
        let pool = pool(vec![tx]);
        let tip_basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
        let seen = |slot: u64, recorded: Option<&dugite_ledger::validation::Phase2Basis>| {
            let mut calls = Vec::new();
            let txs = forge_snapshot_by(
                &pool,
                &LedgerView::tip(&ls),
                SlotNo(slot),
                recorded,
                500,
                Room::Block,
                &|| false,
                |_, _, params, rerun| {
                    calls.push((params.protocol_version_major, rerun));
                    Ok(0)
                },
            )
            .block;
            assert_eq!(txs.len(), 1);
            assert_eq!(txs[0].hash, hash);
            calls
        };
        let this_epoch = ls.first_slot_of_epoch(4) + 10;
        let next_epoch = ls.first_slot_of_epoch(5) + 10;
        assert_eq!(
            seen(next_epoch, Some(&tip_basis)),
            vec![(11, true)],
            "ticked PV differs from the recorded basis: re-run, under the ticked parameters"
        );
        assert_eq!(
            seen(this_epoch, Some(&tip_basis)),
            vec![(10, false)],
            "same basis: Phase-2 is not re-run"
        );
        assert_eq!(
            seen(this_epoch, None),
            vec![(10, true)],
            "nothing recorded: fail closed"
        );
    }

    /// A child of a parent whose TTL has expired at the forging slot is left out with it: the
    /// verdict at the forging slot judges the TTL, so the parent enters the exclusion set.
    #[test]
    fn a_child_of_a_ttl_expired_parent_is_left_out() {
        let ls = ledger();
        let slot = ls.first_slot_of_epoch(4) + 10;
        let mut parent = tx(0x01, outpoint(0xA1, 0), 10_000_000, 600_000);
        parent.body.ttl = Some(SlotNo(slot)); // ttl == forge slot: expired (half-open interval)
                                              // The ttl is part of the body: the fixture witness covers the (fixed) hash only.
        let child = tx(0x03, outpoint(0x01, 0), 9_400_000, 600_000);
        let other = tx(0x02, outpoint(0xA2, 0), 10_000_000, 600_000);
        let (child_h, other_h) = (child.hash, other.hash);
        let pool = pool(vec![parent, child, other]);
        let got = snapshot(&pool, &ls, slot);
        assert_eq!(got, vec![other_h], "neither the parent nor {child_h:?}");
    }

    /// Until the pool is synced with a block it has the transactions of that block. One of them no
    /// longer applies, but the one that spends its output does.
    #[test]
    fn a_child_of_a_tx_on_the_chain_is_not_left_out() {
        let mut ls = ledger();
        let parent = tx(0x01, outpoint(0xA1, 0), 10_000_000, 600_000);
        let child = tx(0x03, outpoint(0x01, 0), 9_400_000, 600_000);
        let child_h = child.hash;
        ls.utxo.utxo_set.remove(&outpoint(0xA1, 0)).expect("funded");
        let made = parent.body.outputs[0].clone();
        ls.utxo.utxo_set.insert(outpoint(0x01, 0), made);
        let pool = pool(vec![parent, child]);
        let got = snapshot(&pool, &ls, ls.first_slot_of_epoch(4) + 10);
        assert_eq!(got, vec![child_h]);
    }

    /// The snapshot at the forging slot of a pool holding a parent whose TTL expired at that
    /// slot, then a tx that spends an on-chain output and uses an output of the parent in the
    /// way `wire` sets up.
    fn expired_parent_and(wire: impl FnOnce(&mut Transaction)) -> Vec<Hash32> {
        let ls = ledger();
        let slot = ls.first_slot_of_epoch(4) + 10;
        let mut parent = tx(0x01, outpoint(0xA1, 0), 10_000_000, 600_000);
        parent.body.ttl = Some(SlotNo(slot));
        let mut user = tx(0x03, outpoint(0xA2, 0), 10_000_000, 600_000);
        wire(&mut user);
        let pool = pool(vec![parent, user]);
        snapshot(&pool, &ls, slot)
    }

    /// A tx that READS an output of a parent the snapshot left out (TTL expired at the forging
    /// slot) is left out too: the pool's virtual UTxO still lists the output, the block does
    /// not.
    #[test]
    fn a_tx_referencing_an_output_of_an_expired_parent_is_left_out() {
        let got = expired_parent_and(|t| t.body.reference_inputs = vec![outpoint(0x01, 0)]);
        assert_eq!(
            got,
            Vec::<Hash32>::new(),
            "neither the parent nor the reader"
        );
    }

    /// A tx that posts an output of a parent the snapshot left out as COLLATERAL is left out
    /// too.
    #[test]
    fn a_tx_posting_collateral_from_an_expired_parent_is_left_out() {
        let got = expired_parent_and(|t| t.body.collateral = vec![outpoint(0x01, 0)]);
        assert_eq!(
            got,
            Vec::<Hash32>::new(),
            "neither the parent nor the tx posting its output as collateral"
        );
    }

    /// A tx queued AHEAD of the tx whose output it spends is left out, though the pool's virtual
    /// UTxO (which the verdict reads) holds that output: in the block it would spend an output
    /// that does not exist yet. The parent, behind it, is selected.
    #[test]
    fn a_child_ahead_of_its_parent_in_the_pool_is_left_out() {
        let ls = ledger();
        let parent = tx(0x01, outpoint(0xA1, 0), 10_000_000, 600_000);
        let child = tx(0x03, outpoint(0x01, 0), 9_400_000, 600_000);
        let (parent_h, child_h) = (parent.hash, child.hash);
        // `add_tx` admits without an input check, so the child can be queued first.
        let pool = pool(vec![child, parent]);
        let got = snapshot(&pool, &ls, ls.first_slot_of_epoch(4) + 10);
        assert_eq!(got, vec![parent_h], "not {child_h:?}");
        assert!(pool.contains(&child_h), "the pool is not modified");
    }

    /// An input that neither the ledger nor an earlier accepted tx produced is left out even
    /// when the verdict passes the tx (the verdict's view of the pool may be stale: a parent
    /// that left the pool after the view was taken); the output of an accepted tx is spendable
    /// by a later one.
    #[test]
    fn the_block_utxo_is_threaded_through_the_selection() {
        let ls = ledger();
        let orphan = tx(0x03, outpoint(0x01, 0), 9_400_000, 600_000);
        let first = tx(0x04, outpoint(0xA1, 0), 10_000_000, 600_000);
        let grandchild = tx(0x06, outpoint(0x04, 0), 9_400_000, 600_000);
        let (first_h, grandchild_h) = (first.hash, grandchild.hash);
        let pool = pool(vec![orphan, first, grandchild]);
        let basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
        let got: Vec<_> = forge_snapshot_by(
            &pool,
            &LedgerView::tip(&ls),
            SlotNo(ls.first_slot_of_epoch(4) + 10),
            Some(&basis),
            500,
            Room::Block,
            &|| false,
            |_, _, _, _| Ok(0),
        )
        .block
        .iter()
        .map(|t| t.hash)
        .collect();
        assert_eq!(got, vec![first_h, grandchild_h]);
    }

    /// The signing key of the fixture witness, as a Shelley payment credential (a Plutus
    /// context cannot carry a Byron address).
    fn key_output(lovelace: u64) -> TransactionOutput {
        TransactionOutput {
            address: dugite_primitives::address::Address::Enterprise(
                dugite_primitives::address::EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Mainnet,
                    payment: dugite_primitives::credentials::Credential::VerificationKey(
                        dugite_primitives::hash::Hash28::from_bytes(byron_fixture::root()),
                    ),
                },
            ),
            value: Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        }
    }

    /// A Conway tx with hash `[tag; 32]` that spends the key-locked `fund` (10 ADA), posts the
    /// key-locked `collateral`, and mints one token under a PlutusV1 policy `\_ _ -> body`.
    fn plutus_mint(
        tag: u8,
        fund: TransactionInput,
        collateral: TransactionInput,
        body: dugite_uplc::term::Term,
        params: &ProtocolParameters,
    ) -> Transaction {
        use dugite_primitives::value::AssetName;
        use std::rc::Rc;
        const FEE: u64 = 2_000_000;
        let script = dugite_uplc::Program {
            version: dugite_uplc::Program::version_triple(1, 0, 0),
            term: dugite_uplc::term::Term::Lam(Rc::new(dugite_uplc::term::Term::Lam(Rc::new(
                body,
            )))),
        }
        .to_cbor()
        .expect("encode script");
        let policy = dugite_primitives::hash::blake2b_224_tagged(1, &script);
        let mut t = tx(tag, fund, 10_000_000, FEE);
        t.body.outputs = vec![key_output(10_000_000 - FEE)];
        t.body.outputs[0]
            .value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(AssetName(b"T".to_vec()), 1);
        t.body
            .mint
            .entry(policy)
            .or_default()
            .insert(AssetName(b"T".to_vec()), 1);
        t.body.collateral = vec![collateral];
        t.witness_set.plutus_v1_scripts = vec![script];
        t.witness_set.redeemers = vec![Redeemer {
            tag: RedeemerTag::Mint,
            index: 0,
            data: PlutusData::Integer(0.into()),
            ex_units: ExUnits {
                mem: 1_000_000,
                steps: 500_000_000,
            },
        }];
        t.body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
            &t.witness_set.redeemers,
            &[],
            &params.cost_models,
            true,
            false,
            false,
            None,
            None,
            true,
        ));
        t
    }

    /// The REAL verdict re-runs Phase-2 when the ticked basis differs from the recorded one: a
    /// pooled tx whose minting policy fails is in the snapshot while its recorded Phase-2
    /// verdict still holds (same basis: Phase-2 is skipped, as `reapplyValidatedTx` skips the
    /// static rules), and is left out for a slot after a boundary that moves the protocol
    /// version (Phase-2 runs and the script fails) or when no basis is recorded (fail closed).
    /// The same tx with a policy that succeeds is in every snapshot, so the exclusion is the
    /// evaluation's and not a Phase-1 rule of the new protocol version.
    #[test]
    fn a_rerun_of_phase2_at_the_tick_leaves_out_a_tx_whose_script_fails() {
        let mut ls = ledger();
        ls.epochs.protocol_params.cost_models = CostModels {
            plutus_v1: Some(vec![100; 166]),
            ..Default::default()
        };
        let mut next = ls.epochs.protocol_params.clone();
        next.protocol_version_major = 11;
        std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
            dugite_ledger::state::FuturePParams::DefinitePParamsUpdate(Box::new(next));
        for tag in [0xB1u8, 0xB2, 0xC1, 0xC2] {
            ls.utxo
                .utxo_set
                .insert(outpoint(tag, 0), key_output(10_000_000));
        }
        let params = ls.epochs.protocol_params.clone();
        let fails = plutus_mint(
            0x11,
            outpoint(0xB1, 0),
            outpoint(0xB2, 0),
            dugite_uplc::term::Term::Error,
            &params,
        );
        let passes = plutus_mint(
            0x12,
            outpoint(0xC1, 0),
            outpoint(0xC2, 0),
            dugite_uplc::term::Term::Const(dugite_uplc::term::Constant::Unit),
            &params,
        );
        let (fails_h, passes_h) = (fails.hash, passes.hash);
        let pool = pool(vec![fails, passes]);
        let tip_basis = dugite_ledger::validation::Phase2Basis::of(&params);
        let at = |slot: u64, recorded: Option<&dugite_ledger::validation::Phase2Basis>| {
            snapshot_at(
                &pool,
                &LedgerView::tip(&ls),
                &slot_config(),
                SlotNo(slot),
                recorded,
                500,
                &Default::default(),
                Room::Block,
                &|| false,
            )
            .block
            .iter()
            .map(|t| t.hash)
            .collect::<Vec<_>>()
        };
        let this_epoch = ls.first_slot_of_epoch(4) + 10;
        let next_epoch = ls.first_slot_of_epoch(5) + 10;
        assert_eq!(
            at(this_epoch, Some(&tip_basis)),
            vec![fails_h, passes_h],
            "same basis: Phase-2 is not re-run"
        );
        assert_eq!(
            at(next_epoch, Some(&tip_basis)),
            vec![passes_h],
            "the boundary moves the protocol version: Phase-2 runs and the failing policy is left out"
        );
        assert_eq!(
            at(this_epoch, None),
            vec![passes_h],
            "nothing recorded: fail closed"
        );
        assert!(pool.contains(&fails_h), "the pool is not modified");
    }
    /// The UTxO effect recorded for an accepted tx is the ledger's: a phase-2-valid tx spends
    /// its inputs and produces its outputs; a phase-2-invalid one spends only its collateral
    /// and produces only its collateral return, at index `|outputs|`.
    #[test]
    fn the_block_delta_records_the_ledger_effect_of_each_validity_tag() {
        let mut on_chain = dugite_ledger::utxo::UtxoSet::new();
        for index in 0..3 {
            on_chain.insert(outpoint(0xA1, index), output(10_000_000));
        }
        let spend =
            |tag: u8, input: TransactionInput| Arc::new(tx(tag, input, 10_000_000, 600_000));

        let mut block = UtxoDelta::default();
        block.record(&spend(0x01, outpoint(0xA1, 0)));
        let there = |block: &UtxoDelta, input| block.view(&on_chain).contains(&input);
        assert!(!there(&block, outpoint(0xA1, 0)), "spent by the block");
        assert!(there(&block, outpoint(0xA1, 1)));
        assert!(there(&block, outpoint(0x01, 0)), "made by the block");

        let mut block = UtxoDelta::default();
        let mut invalid = tx(0x04, outpoint(0xA1, 1), 10_000_000, 600_000);
        invalid.is_valid = false;
        invalid.body.collateral = vec![outpoint(0xA1, 2)];
        invalid.body.collateral_return = Some(output(1_000_000));
        block.record(&Arc::new(invalid));
        assert!(there(&block, outpoint(0xA1, 1)), "its inputs are not spent");
        assert!(!there(&block, outpoint(0xA1, 2)));
        assert!(there(&block, outpoint(0x04, 1)), "output |outputs|");
        assert!(!there(&block, outpoint(0x04, 0)));
    }
}
