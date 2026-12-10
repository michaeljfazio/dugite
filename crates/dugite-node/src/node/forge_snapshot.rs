//! The forger's view of the mempool: the pool revalidated against the ledger ticked to the
//! forging slot.
//!
//! Haskell's forging loop asks the mempool for `getSnapshotFor` the ticked ledger state, and
//! `implGetSnapshotFor` (ouroboros-consensus release-5.4.0.1, `Mempool/Query.hs:29-50`) answers
//! with `computeSnapshot` (`Mempool/Impl/Common.hs:532-557`): every pooled tx is
//! `reapplyTxs`-ed, in order, against the TICKED state and only those that still apply are in
//! the snapshot. The pool itself is not changed.
//!
//! dugite used to take the FIFO prefix of the pool as the post-block sweep left it, so the
//! first block forged after an epoch boundary could carry verdicts from before it: a tx the
//! boundary's new parameters refuse, or whose Phase-2 result changed with the protocol version
//! or cost models. The forger would apply its own block, find it invalid and miss the slot
//! (`TraceForgedInvalidBlock`); it never announced it.

use dugite_ledger::state::LedgerState;
use dugite_ledger::utxo::UtxoLookup;
use dugite_ledger::validation::{ValidationContext, ValidationError};
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::Transaction;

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
    if dugite_tx_admission::mempool_only_refusal(tx, ctx, params.protocol_version_major, utxo_view)
        .is_some()
    {
        return Err(PooledTxRefusal::UnelectedCommitteeVoter);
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

#[derive(Debug)]
pub(crate) enum PooledTxRefusal {
    UnelectedCommitteeVoter,
    Invalid(Vec<ValidationError>),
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
}

/// Whether `tx` spends, reads or posts collateral from an output of a transaction in
/// `excluded`: a child of a tx the snapshot dropped cannot be in it either, though the pool's
/// virtual UTxO still lists the parent's outputs.
fn depends_on_excluded(tx: &Transaction, excluded: &std::collections::HashSet<Hash32>) -> bool {
    !excluded.is_empty()
        && tx
            .body
            .inputs
            .iter()
            .chain(tx.body.reference_inputs.iter())
            .chain(tx.body.collateral.iter())
            .any(|i| excluded.contains(&i.transaction_id))
}

/// The transactions the forger may put in a block at `forge_slot`: the FIFO prefix of the pool
/// that fits `max_*`, restricted to those that still apply against the ledger ticked to
/// `forge_slot` (`implGetSnapshotFor`). The pool is NOT modified: a tx dropped here stays for
/// the next sweep to judge, as in Haskell.
///
/// The ticked parameters are [`LedgerState::protocol_params_after_tick`] (a queued update that is
/// only `PotentialPParamsUpdate`, `Just` or not, yields the CURRENT ones, as TICKF does);
/// Phase-2 is re-run when their basis differs from `recorded_basis` (`None` counts as different: fail closed).
/// A tx that fails, and every tx that spends its outputs, is left out.
///
/// Limits (shared with admission, see the module doc of `reapply_tx_for_mempool`): the tick is
/// modelled for the PARAMETER change only; a governance enactment other than a parameter
/// update, a committee change, and the re-decode of pooled txs in a new era at a hard fork are
/// not applied at the tick. The era sweep after the fork block handles the last.
#[allow(clippy::too_many_arguments)]
pub(crate) fn forge_snapshot(
    mempool: &dugite_mempool::Mempool,
    ls: &LedgerState,
    slot_config: &dugite_ledger::plutus::SlotConfig,
    forge_slot: SlotNo,
    recorded_basis: Option<&dugite_ledger::validation::Phase2Basis>,
    max_count: usize,
    max_block_body_size: usize,
    max_block_ex_mem: u64,
    max_block_ex_steps: u64,
) -> Vec<Transaction> {
    if mempool.is_empty() {
        return Vec::new();
    }
    let ctx = ls.mempool_validation_context();
    let view = dugite_ledger::utxo::CompositeUtxoView::new(
        &ls.utxo.utxo_set,
        mempool.virtual_utxo_snapshot(),
    );
    forge_snapshot_by(
        mempool,
        ls,
        forge_slot,
        recorded_basis,
        (
            max_count,
            max_block_body_size,
            max_block_ex_mem,
            max_block_ex_steps,
        ),
        |tx, params, rerun| {
            pooled_tx_verdict(tx, &view, params, forge_slot.0, slot_config, &ctx, rerun)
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
/// to re-run Phase-2).
fn forge_snapshot_by(
    mempool: &dugite_mempool::Mempool,
    ls: &LedgerState,
    forge_slot: SlotNo,
    recorded_basis: Option<&dugite_ledger::validation::Phase2Basis>,
    limits: (usize, usize, u64, u64),
    verdict: impl FnMut(
        &Transaction,
        &dugite_primitives::protocol_params::ProtocolParameters,
        bool,
    ) -> Result<(), PooledTxRefusal>,
) -> Vec<Transaction> {
    let started = std::time::Instant::now();
    let (ticked, rerun_phase2) = ticked_params_and_rerun(ls, forge_slot, recorded_basis);
    let (txs, dropped) = select(mempool, forge_slot, &ticked, rerun_phase2, limits, verdict);
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if dropped > 0 || rerun_phase2 {
        tracing::info!(
            target: "forge",
            slot = forge_slot.0,
            selected = txs.len(),
            dropped,
            rerun_phase2,
            elapsed_ms,
            "TraceForgingMempoolSnapshot: pool revalidated against the ticked ledger"
        );
    } else {
        tracing::debug!(
            target: "forge",
            slot = forge_slot.0,
            selected = txs.len(),
            elapsed_ms,
            "TraceForgingMempoolSnapshot: pool revalidated against the ticked ledger"
        );
    }
    txs
}

/// The selection loop of [`forge_snapshot`], with the verdict injected: the FIFO prefix that
/// fits `limits` (count, body bytes, ExUnits mem, steps), restricted to the txs `verdict`
/// accepts, where a refused tx (a TTL expiry included: the verdict at the forging slot judges
/// it) and every tx spending its outputs is left out. Returns the txs and the number dropped.
fn select(
    mempool: &dugite_mempool::Mempool,
    forge_slot: SlotNo,
    ticked: &dugite_primitives::protocol_params::ProtocolParameters,
    rerun_phase2: bool,
    limits: (usize, usize, u64, u64),
    mut verdict: impl FnMut(
        &Transaction,
        &dugite_primitives::protocol_params::ProtocolParameters,
        bool,
    ) -> Result<(), PooledTxRefusal>,
) -> (Vec<Transaction>, usize) {
    let mut excluded: std::collections::HashSet<Hash32> = std::collections::HashSet::new();
    let mut dropped = 0usize;
    let txs = mempool.get_txs_for_block_filtered(limits.0, limits.1, limits.2, limits.3, |tx| {
        if depends_on_excluded(tx, &excluded) {
            excluded.insert(tx.hash);
            dropped += 1;
            return false;
        }
        match verdict(tx, ticked, rerun_phase2) {
            Ok(()) => true,
            Err(why) => {
                tracing::warn!(
                    target: "forge",
                    tx = %tx.hash,
                    slot = forge_slot.0,
                    ?why,
                    "TraceForgeDropInvalidAtTick: tx no longer applies to the ledger ticked \
                     to the forging slot — left out of the block (kept in the pool)"
                );
                excluded.insert(tx.hash);
                dropped += 1;
                false
            }
        }
    });
    (txs, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_ledger::byron_fixture;
    use dugite_primitives::era::Era;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::transaction::*;
    use dugite_primitives::value::{Lovelace, Value};
    use std::collections::BTreeMap;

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

    fn slot_config() -> dugite_ledger::plutus::SlotConfig {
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

    fn snapshot(pool: &dugite_mempool::Mempool, ls: &LedgerState, slot: u64) -> Vec<Hash32> {
        let basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
        forge_snapshot(
            pool,
            ls,
            &slot_config(),
            SlotNo(slot),
            Some(&basis),
            500,
            90_000,
            u64::MAX,
            u64::MAX,
        )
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
        let src = include_str!("mod.rs");
        let forge = src
            .find("TraceForgeTickedLedgerState")
            .expect("the forge step exists");
        let tail = &src[forge..];
        let snapshot = tail
            .find("forge_snapshot::forge_snapshot(")
            .expect("the forger selects through the ticked snapshot");
        let forge_block = tail
            .find("crate::forge::forge_block(")
            .expect("and then forges");
        assert!(snapshot < forge_block);
        assert!(
            !tail[..forge_block].contains("get_txs_for_block_with_ex_units_at("),
            "no unfiltered pool selection between the tick and the forge"
        );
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
                &ls,
                SlotNo(slot),
                recorded,
                (500, 90_000, u64::MAX, u64::MAX),
                |_, params, rerun| {
                    calls.push((params.protocol_version_major, rerun));
                    Ok(())
                },
            );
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
}
