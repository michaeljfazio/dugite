/// Shelley era ledger rules (covers Shelley, Allegra, and Mary eras).
///
/// Shelley (protocol version 2) introduces:
/// - Ouroboros Praos consensus (VRF-based leader election)
/// - Staking and delegation (stake credentials, pool registration)
/// - Reward distribution (monetary expansion, pool rewards)
/// - Multi-signature scripts
///
/// Allegra (protocol version 3) adds:
/// - Transaction validity intervals (valid_from / ttl)
/// - Timelock script primitives
///
/// Mary (protocol version 4) adds:
/// - Multi-asset (native tokens in UTxO outputs)
/// - Minting/burning policies
///
/// The core ledger pipeline (UTXOW/UTXO/DELEG/POOL rules) is shared
/// across all three eras, so a single `ShelleyRules` implementation covers
/// them all. The differences are in transaction body fields and script
/// capabilities, not in the LEDGER rule application order.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use dugite_primitives::address::Address;
use dugite_primitives::block::{Block, BlockHeader};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{Certificate, Transaction, TransactionInput};
use dugite_primitives::value::Lovelace;
use tracing::{debug, info};

use super::common;
use super::{EraRules, RuleContext};
use crate::state::substates::*;
use crate::state::{apply_reserves_delta, BlockValidationMode, LedgerError, StakeSnapshot};
use crate::utxo_diff::UtxoDiff;

/// Stateless Shelley/Allegra/Mary era rule strategy.
///
/// This struct carries no mutable state. All state lives in the component
/// sub-states passed as parameters to each method.
#[derive(Default, Debug, Clone, Copy)]
pub struct ShelleyRules;

impl ShelleyRules {
    pub fn new() -> Self {
        ShelleyRules
    }
}

// ---------------------------------------------------------------------------
// Shelley → Allegra hard-fork state transformation
// ---------------------------------------------------------------------------

/// Implements `returnRedeemAddrsToReserves` from
/// `Cardano.Ledger.Allegra.Translation` (cardano-ledger).
///
/// Scans every live UTxO entry.  Any entry whose address is a Byron
/// bootstrap address with `addr_type == 2` (AVVM / ATRedeem) is removed
/// from the UTxO set and its coin is accumulated into reserves.
///
/// Haskell reference (verbatim):
/// ```haskell
/// returnRedeemAddrsToReserves es = es { esChainAccountState = acnt'
///                                     , esLState = ls' }
///   where
///     UTxO utxo = utxosUtxo us
///     (redeemers, nonredeemers) =
///       Map.partition
///         (maybe False isBootstrapRedeemer . view bootAddrTxOutF)
///         utxo
///     acnt' = acnt { casReserves = casReserves acnt <+> sumCoinUTxO (UTxO redeemers) }
///     us'   = us   { utxosUtxo   = UTxO nonredeemers }
/// ```
///
/// `isBootstrapRedeemer addr = addrType addr == ATRedeem`
/// (`Cardano.Chain.Common.AddrType` — value `2` in the CBOR encoding).
///
/// `sumCoinUTxO` sums the `coin` field only (lovelace); multi-asset UTxOs
/// did not exist in the Shelley era so this is equivalent to summing the
/// entire value.
/// Byron→Shelley reserves initialisation: `reserves = maxLovelaceSupply −
/// sumCoinUTxO(liveByronUTxO)` (Haskell `Cardano.Ledger.Shelley.API
/// .ByronTranslation`). Recomputes reserves from the live UTxO at the fork so
/// the Byron-era burned transaction fees (removed from the UTxO, credited
/// nowhere) are reflected — the bootstrap path's `max − Σ(genesis avvmDistr)`
/// init misses them. At the fork treasury/rewards/deposits are all 0.
/// Byron→Shelley: drop every UTxO entry whose coin value is zero, matching the
/// `coinTxOutL /= zero` filter in Haskell `translateUTxOByronToShelley`
/// (`Cardano.Ledger.Shelley.API.ByronTranslation`). At this boundary every live
/// UTxO entry is a Byron-era output, so this scans the whole set. A zero-value
/// Byron output that survived into Shelley would let dugite accept a spend that
/// cardano-node rejects with `BadInputsUTxO` — a permanent membership divergence.
/// See issue #798.
///
/// `at_block` is false for the translation at the start of a chain
/// ([`translate_genesis_utxo_to_start_era`]): no block exists whose diff could
/// hold the removal, and no rollback can go behind it.
fn drop_zero_value_byron_txouts(utxo: &mut UtxoSubState, at_block: bool) {
    // scan-collect-remove (cannot mutate the set mid-scan), mirroring
    // `return_redeem_addrs_to_reserves`.
    let mut zero_inputs: Vec<TransactionInput> = Vec::new();
    utxo.utxo_set.scan_all(|input, output| {
        if output.value.coin.0 == 0 {
            zero_inputs.push(input.clone());
        }
    });
    let dropped = zero_inputs.len();
    for input in &zero_inputs {
        // Record the removal in the block's diff (#1412): `on_era_transition`
        // runs before the block's own diff exists, and a removal outside it is
        // invisible to `rollback_via_seq` and to `LedgerSeq` reconstruction.
        if let Some(output) = utxo.utxo_set.remove(input) {
            if at_block {
                utxo.diff_seq
                    .era_transition_diff
                    .record_delete(input.clone(), output);
            }
        }
    }
    if dropped > 0 {
        info!(
            dropped,
            "Byron->Shelley: purged zero-value Byron TxOuts (translateUTxOByronToShelley \
             coinTxOutL /= zero filter, #798)"
        );
    }
}

fn recompute_shelley_initial_reserves(
    utxo: &mut UtxoSubState,
    epochs: &mut EpochSubState,
    max_lovelace_supply: u64,
) {
    let mut utxo_sum: u64 = 0;
    // DIAG (issue: reserves=0 / 2x UTxO inflation): break the scanned sum down by
    // address class so we can tell genesis double-seed / stale-LSM from a genuine
    // ledger non-conservation. Redeem (AVVM) entries should equal the *unredeemed*
    // remainder of the ICO; non-redeem entries the circulating supply.
    let mut redeem_sum: u64 = 0;
    let mut redeem_count: u64 = 0;
    let mut scan_count: u64 = 0;
    utxo.utxo_set.scan_all(|_input, output| {
        // Shelley-era outputs are ADA-only; coin == full value.
        utxo_sum = utxo_sum.saturating_add(output.value.coin.0);
        scan_count += 1;
        if matches!(&output.address, Address::Byron(b) if b.is_redeem()) {
            redeem_sum = redeem_sum.saturating_add(output.value.coin.0);
            redeem_count += 1;
        }
    });
    // Invariant tripwire: the live UTxO can never sum to MORE than the maximum
    // lovelace supply — `sumCoinUTxO ≤ maxLovelaceSupply` always holds on a
    // correct chain (Haskell computes `reserves = maxLovelaceSupply <-> sumCoinUTxO`
    // over `Coin = Integer`, which would silently go negative; dugite stores
    // reserves as `u64`). If `utxo_sum > max_lovelace_supply` the UTxO set is
    // corrupt — almost always because a from-genesis ledger replay ran on top of
    // a stale on-disk UTxO store that was never cleared (the genesis + Byron UTxOs
    // were summed ON TOP of a previously-synced tip set). Silently clamping
    // reserves to 0 here produces a permanently wrong ledger and surfaces later as
    // a cryptic "MIR reserves debit underflows" panic three lines of context away.
    // Fail loud at the root instead, naming the cause and the remedy.
    assert!(
        utxo_sum <= max_lovelace_supply,
        "Byron->Shelley reserves init: sumCoinUTxO(liveByronUTxO)={utxo_sum} exceeds \
         maxLovelaceSupply={max_lovelace_supply} (redeem_sum={redeem_sum} redeem_count={redeem_count} \
         scan_count={scan_count}). The UTxO set is corrupt — a from-genesis replay almost certainly \
         ran on top of a stale on-disk UTxO store. Stop the node, move `utxo-store` and every \
         `ledger-snapshot*` file out of the database directory, all of them together, and \
         restart: the ledger is then computed again from the stored blocks.",
    );
    let new_reserves = max_lovelace_supply.saturating_sub(utxo_sum);
    let old_reserves = epochs.reserves.0;
    epochs.reserves = Lovelace(new_reserves);
    info!(
        utxo_sum,
        old_reserves,
        new_reserves,
        delta_lovelace = new_reserves as i128 - old_reserves as i128,
        redeem_sum,
        redeem_count,
        nonredeem_sum = utxo_sum.saturating_sub(redeem_sum),
        nonredeem_count = scan_count.saturating_sub(redeem_count),
        scan_count,
        len_count = utxo.utxo_set.len() as u64,
        "Byron->Shelley: reserves = maxLovelaceSupply - sumCoinUTxO(liveByronUTxO)"
    );
}

/// The translations of the genesis UTxO that cardano-node runs when it builds the
/// initial ledger state of a chain that does not start in Byron.
///
/// `injectInitialExtLedgerState` (ouroboros-consensus 5.5.0.0,
/// `HardFork/Combinator/Embed/Nary.hs`) extends the Byron genesis state to slot 0,
/// "executing any scheduled hard forks in the first slot": every era translation up
/// to the start era runs before the first block. Two of them change the UTxO:
///
/// - Byron to Shelley, `translateUTxOByronToShelley` (cardano-ledger 8af7a3a915,
///   `Shelley/API/ByronTranslation.hs` L74-88), keeps an output only if
///   `txOutShelley ^. coinTxOutL /= zero`;
/// - Shelley to Allegra, `returnRedeemAddrsToReserves` (`Allegra/Translation.hs`
///   L65, with the deletions of `translateLedgerStateShelleyToAllegraWrapper`,
///   `Cardano/CanHardFork.hs` L483-544), removes the AVVM outputs and adds their
///   coin to the reserves.
///
/// On a chain that starts in Byron the same two run in `on_era_transition`, at the
/// block that changes the era. A chain that starts later has no such block, so they
/// must run here: call this after the BYRON genesis outputs are seeded and before
/// the Shelley `initialFunds` are, which cardano-node injects after the translations
/// (`shelleyInjection`, `Cardano/Node.hs` L929-946) and which keep their zero
/// entries.
///
/// Nothing is recorded in a block's diff, and no reward update waits for the AVVM
/// coin (`nesRu` is `SNothing` at the start).
pub fn translate_genesis_utxo_to_start_era(
    utxo: &mut UtxoSubState,
    epochs: &mut EpochSubState,
    start_era: Era,
) {
    if !start_era.is_shelley_based() {
        return;
    }
    drop_zero_value_byron_txouts(utxo, false);
    if start_era >= Era::Allegra {
        return_redeem_addrs_to_reserves(utxo, epochs, false);
    }
}

/// `at_block` is false for the translation at the start of a chain, see
/// [`translate_genesis_utxo_to_start_era`].
fn return_redeem_addrs_to_reserves(
    utxo: &mut UtxoSubState,
    epochs: &mut EpochSubState,
    at_block: bool,
) {
    // Phase 1: scan the full UTxO set and collect every redeem-address input.
    // We cannot mutate the UTxO set while scanning (borrow-checker), so we
    // collect the inputs first, then remove in a second pass.
    let mut redeem_inputs: Vec<TransactionInput> = Vec::new();
    let mut redeem_coin: u64 = 0;

    utxo.utxo_set.scan_all(|input, output| {
        let is_redeem = matches!(&output.address, Address::Byron(b) if b.is_redeem());
        if is_redeem {
            redeem_inputs.push(input.clone());
            // sumCoinUTxO: add the coin (lovelace) component only.
            // All Shelley-era outputs are ADA-only so value.coin == full value.
            redeem_coin = redeem_coin.saturating_add(output.value.coin.0);
        }
    });

    let redeem_count = redeem_inputs.len();

    // Phase 2: remove them from the UTxO set.
    for input in &redeem_inputs {
        // Recorded in the block's diff (#1412), as in the zero-value purge.
        if let Some(output) = utxo.utxo_set.remove(input) {
            if at_block {
                utxo.diff_seq
                    .era_transition_diff
                    .record_delete(input.clone(), output);
            }
        }
    }

    // Phase 3: credit the total coin to reserves.
    // Haskell: casReserves acnt <+> sumCoinUTxO (UTxO redeemers)
    // `<+>` is `Coin` addition (saturating).
    epochs.reserves = Lovelace(epochs.reserves.0.saturating_add(redeem_coin));

    // Record the AVVM return so the SAME-boundary reward update is computed from
    // PRE-AVVM reserves (Haskell `nesRu` was pulsed in the previous epoch, before
    // the era-translation AVVM return). See `EpochSubState::pending_avvm_return`.
    // At the start of a chain no reward update was begun before the return.
    if at_block {
        epochs.pending_avvm_return = redeem_coin;
    }

    let redeem_ada = redeem_coin / 1_000_000;
    info!(
        redeem_utxo_count = redeem_count,
        redeem_coin_lovelace = redeem_coin,
        redeem_coin_ada = redeem_ada,
        reserves_after = epochs.reserves.0,
        "Shelley→Allegra: returnRedeemAddrsToReserves — purged AVVM redeem UTxOs, \
         credited coin to reserves",
    );
}

impl EraRules for ShelleyRules {
    /// Shelley/Allegra/Mary have no ExUnit budgets or reference scripts.
    ///
    /// Block body validation is trivially successful — Plutus scripts were
    /// not introduced until the Alonzo era.
    fn validate_block_body(
        &self,
        _block: &Block,
        _ctx: &RuleContext,
        _utxo: &UtxoSubState,
    ) -> Result<(), LedgerError> {
        Ok(())
    }

    /// Apply a single valid Shelley/Allegra/Mary transaction.
    ///
    /// Implements the Shelley LEDGER rule pipeline:
    /// 1. Drain withdrawal accounts (zero reward balances consumed by tx).
    /// 2. Process Shelley-era certificates (registrations, delegations, pools).
    /// 3. Apply UTxO changes (consume inputs, produce outputs, accumulate fee).
    ///
    /// In Shelley/Allegra/Mary ALL transactions are valid — there is no
    /// `is_valid` flag. The IsValid concept was introduced in Alonzo.
    fn apply_valid_tx(
        &self,
        tx: &Transaction,
        _mode: BlockValidationMode,
        ctx: &RuleContext,
        utxo: &mut UtxoSubState,
        certs: &mut CertSubState,
        gov: &mut GovSubState,
        epochs: &mut EpochSubState,
    ) -> Result<UtxoDiff, LedgerError> {
        // Step 1: Drain withdrawal accounts.
        // Per the Cardano spec, the withdrawal amount must exactly equal the
        // reward balance. During sync we may not have accumulated all rewards,
        // so mismatches are logged at DEBUG level (best-effort).
        common::drain_withdrawal_accounts(tx, certs);

        // Step 2: Process certificates (StakeReg, StakeDeReg, Delegation,
        // PoolRegistration, PoolRetirement).
        // The tx_index is derived from the slot — callers set this to the
        // transaction's position within the block. For the era-rules interface
        // we use 0 since the orchestrator (Task 12) will provide the correct
        // index. Certificate pointer map entries are not critical for correctness
        // (only used for pointer address resolution in snapshots).
        common::process_shelley_certs(tx, ctx.current_slot, ctx.tx_index, certs, epochs, gov);

        // Step 3: Apply UTxO changes (consume inputs, produce outputs).
        let diff = common::apply_utxo_changes(tx, utxo, certs, epochs);

        Ok(diff)
    }

    /// Shelley/Allegra/Mary have no IsValid concept.
    ///
    /// All transactions in these eras are structurally valid or rejected
    /// outright. Calling this method for a Shelley-era transaction is a
    /// programming error — the IsValid=false path was introduced in Alonzo
    /// with Plutus Phase-2 evaluation.
    fn apply_invalid_tx(
        &self,
        tx: &Transaction,
        _mode: BlockValidationMode,
        _ctx: &RuleContext,
        _utxo: &mut UtxoSubState,
        _certs: &mut CertSubState,
        _epochs: &mut EpochSubState,
    ) -> Result<UtxoDiff, LedgerError> {
        Err(LedgerError::InvalidTransaction(format!(
            "Shelley/Allegra/Mary eras do not support invalid transactions \
             (is_valid flag). Transaction {} should not reach apply_invalid_tx.",
            tx.hash.to_hex()
        )))
    }

    /// Process a Shelley/Allegra/Mary epoch boundary transition.
    ///
    /// Implements the pre-Conway subset of Haskell's NEWEPOCH STS rule:
    ///
    /// 1. Flush pending treasury donations.
    /// 2. Apply pending reward update (legacy compatibility).
    /// 3. Rotate snapshots (mark -> set -> go) and take new mark snapshot.
    /// 4. Apply future pool parameter updates (re-registrations).
    /// 5. Process pool retirements for this epoch.
    /// 6. Apply pre-Conway PP update proposals (genesis key votes).
    /// 7. Recalculate totalObligation from scratch.
    /// 8. Compute new epoch nonce (TICKN rule).
    /// 9. Reset per-epoch accumulators (fees, block counters).
    ///
    /// NOTE: Reward calculation (`calculate_rewards_full`) is NOT performed
    /// here because it requires access to the full `LedgerState` (for reading
    /// total ADA supply, protocol params, etc.). The existing `LedgerState::
    /// process_epoch_transition()` handles rewards. When the orchestrator
    /// (Task 12) wires era rules, it will need to either:
    /// - Continue using the LedgerState method for reward calculation, or
    /// - Extract reward calculation into a standalone function.
    ///
    /// This implementation covers all non-reward epoch transition operations
    /// faithfully, matching the Haskell ordering.
    fn process_epoch_transition(
        &self,
        new_epoch: EpochNo,
        ctx: &RuleContext,
        utxo: &mut UtxoSubState,
        certs: &mut CertSubState,
        gov: &mut GovSubState,
        epochs: &mut EpochSubState,
        consensus: &mut ConsensusSubState,
    ) -> Result<(), LedgerError> {
        debug!("Shelley epoch transition: -> {}", new_epoch.0);

        // Capture bprev BEFORE any param updates (nesBprev = nesBcur).
        let bprev_block_count = consensus.epoch_block_count;
        let bprev_blocks_by_pool = Arc::clone(&consensus.epoch_blocks_by_pool);

        // Step 0: Flush pending treasury donations.
        if utxo.pending_donations.0 > 0 {
            let flushed = utxo.pending_donations;
            epochs.treasury = flushed
                .lovelace()
                .and_then(|donated| epochs.treasury.checked_add(donated))
                .expect("treasury overflow on pending-donations flush");
            utxo.pending_donations = dugite_primitives::value::Pot(0);
            debug!(
                epoch = new_epoch.0,
                donations_lovelace = flushed.0,
                "Flushed pending treasury donations"
            );
        }

        // Step 1: Apply pending reward update (backward compat for old snapshots).
        if let Some(rupd) = epochs.pending_reward_update.take() {
            // Signed reserves adjustment — see issue #796.
            epochs.reserves.0 = apply_reserves_delta(epochs.reserves.0, rupd.delta_reserves);
            epochs.treasury.0 = epochs
                .treasury
                .0
                .checked_add(rupd.delta_treasury)
                .expect("RUPD delta_treasury overflows treasury u64");
            for (cred_hash, reward) in &rupd.rewards {
                if reward.0 > 0 {
                    if certs.reward_accounts.contains_key(cred_hash) {
                        *certs
                            .reward_accounts
                            .entry(*cred_hash)
                            .or_insert(Lovelace(0)) += *reward;
                    } else {
                        epochs.treasury.0 = epochs
                            .treasury
                            .0
                            .checked_add(reward.0)
                            .expect("treasury overflow on undistributed reward");
                    }
                }
            }
            // Capture for post-boundary debug dumpers (see
            // `epoch_state_debug::maybe_dump`).  Mirror in Conway path.
            epochs.last_applied_rupd = Some(rupd);
        } else {
            // Clear any stale entry from a previous boundary so dumpers do
            // not double-report.
            epochs.last_applied_rupd = None;
        }

        // Step 2: Compute and apply RUPD using GO snapshot + bprev + ss_fee.
        //
        // Issue #438: fire RUPD unconditionally at every boundary, even at
        // boundary 0→1 when GO/bprev/ss_fee are still empty.  Haskell's
        // `startStep` runs mid-epoch starting in epoch 0 (it produces a
        // `RewardUpdate` with `ssFee = 0` from `emptySnapShots`), and
        // `applyRUpd` applies that RewardUpdate at boundary 0→1 — draining
        // the genesis monetary expansion's tau cut from reserves to
        // treasury (~9M ADA on preview).  Previously gating on
        // `rupd_ready` left dugite with that 9M ADA in reserves instead of
        // treasury, which compounded geometrically into +4.887M ADA
        // reserves excess by preview epoch 1269 and a +25K-lovelace per-pool
        // reward overshoot at every subsequent boundary.
        // Skip the RUPD at the Byron→Shelley hard fork (entering the FIRST
        // Shelley epoch). Haskell creates the first `RewardUpdate` mid-epoch
        // (startStep) DURING the first Shelley epoch and applies it at the NEXT
        // boundary — never at the fork itself, where the Shelley reward
        // machinery does not yet exist. Firing it here drains a spurious extra
        // tau cut (≈8.3M ADA on mainnet) from reserves to treasury, doubling the
        // first-epoch treasury (observed: ep209 treasury 16.66M vs Koios 8.33M).
        // Networks that genesis directly in Shelley (preview/devnet,
        // shelley_transition_epoch == 0) never match a real boundary here, so
        // their genesis 0→1 RUPD (issue #438) is unaffected.
        //
        // SUBSUMED by the #1072 gate below, and retained deliberately.
        // `rupd_pulser_started` is set only by a block with `era != Byron`
        // (`apply.rs`), and it is cleared at every boundary — so through the
        // final Byron epoch nothing can set it, and the gate already declines
        // to apply a reward update at this exact boundary. This condition
        // cannot change the outcome.
        //
        // Phase 5 called for retiring it. Not done, and the reason is the
        // point: no network available here reaches a Byron→Shelley boundary —
        // the devnet genesises in Conway, and the mainnet replay that would
        // exercise it is blocked on disk (§5b of the pulser design). Deleting
        // a guard whose redundancy rests on an argument, on a path no test can
        // reach, for tidiness alone, is how #1057 was made worse. It stays
        // until something can actually run the boundary; the argument for its
        // redundancy is written down so the next person does not have to
        // rediscover it.
        let is_byron_to_shelley_fork =
            ctx.shelley_transition_epoch > 0 && new_epoch.0 == ctx.shelley_transition_epoch;
        // #1072: Haskell's NEWEPOCH applies a reward update only when a pulser
        // exists. `nesRu` is `SNothing` whenever no block landed strictly after
        // this epoch's `4k/f` mark, and the `SNothing` arm is `pure es` — no
        // deltaR, no deltaT, no rewards credited, no `ssFee` drain. dugite
        // applied one unconditionally, which diverges permanently once it
        // happens. See `state::reward_pulser`.
        if !epochs.rupd_pulser_started {
            // INFO, not debug: this is the only externally visible evidence that
            // the #1072 gate fired, and the live differential test greps for it.
            // At the devnet's default `info` level a `debug!` here is invisible,
            // which made the gate indistinguishable from "no reward was due
            // anyway" — the measures-nothing family.
            info!(
                epoch = new_epoch.0,
                "No RUPD pulser for the closed epoch (no block after 4k/f) — \
                 applying no reward update, matching Haskell's SNothing arm"
            );
        }
        if !is_byron_to_shelley_fork && epochs.rupd_pulser_started {
            let go_ref = epochs.snapshots.go.as_ref();
            // Issue #438: RUPD uses Haskell's `prevPParams` (= the protocol
            // parameters that were active in the PREVIOUS epoch), NOT
            // `curPParams`.  When `n_opt`, `a0`, `rho`, `tau`, `asc`, or
            // `protocolVersion` changes via PPUP/governance, the change
            // takes effect at this boundary as `curPParams` but Haskell's
            // pulser already ran during the just-ending epoch with the
            // pre-change values.  Cross-validated against cardano-node
            // `cardano-cli debug log-epoch-state` at preview boundary 9→10
            // where n_opt change 150→500 caused dugite max_pool to shrink
            // by ratio 0.728, missing 60.679K ADA per boundary.
            let rupd_pp = &epochs.prev_protocol_params;
            // compute_reward_update expects &std::HashMap; convert once per epoch boundary.
            let reward_accounts_std: std::collections::HashMap<_, _> = certs
                .reward_accounts
                .iter()
                .map(|(k, v)| (*k, *v))
                .collect();
            // #11/AVVM: at the Shelley→Allegra boundary the era translation already
            // added the unredeemed-AVVM coin to `epochs.reserves` (on_era_transition
            // runs before this), while Haskell computed `nesRu` from PRE-AVVM
            // reserves.
            //
            // This USED to be corrected here, by subtracting a `pending_avvm_return`
            // carried in `EpochSubState` from the reserves handed to the reward
            // update. That patch is now unnecessary: `startStep` freezes both the
            // monetary terms AND `total_stake` at the 4k/f mark, which is before the
            // era translation, so the frozen values are already pre-AVVM and
            // `compute_reward_update` reads them in preference to anything derived
            // from the reserves passed in.
            //
            // The correction is still applied when there is no freeze to read —
            // a boundary whose epoch never reached its mark. That case applies no
            // reward update at all (#1072), so the value is unused, but computing it
            // the old way keeps the fallback honest rather than silently pre-AVVM.
            let reward_reserves = Lovelace(
                epochs
                    .reserves
                    .0
                    .saturating_sub(std::mem::take(&mut epochs.pending_avvm_return)),
            );
            let mut rupd = crate::compute_reward_update(
                rupd_pp,
                &epochs.prev_d,
                epochs.prev_protocol_version_major,
                go_ref,
                &epochs.snapshots.bprev_blocks_by_pool,
                epochs.snapshots.ss_fee,
                reward_reserves,
                epochs.treasury,
                &reward_accounts_std,
                // #11: pv≤6 prefilter uses the startStep-frozen fvAddrsRew set,
                // not boundary-time accounts (None ⇒ fall back to boundary).
                epochs.rupd_addrs_rew.as_deref(),
                ctx.epoch_length,
                ctx.shelley_transition_epoch,
                ctx.max_lovelace_supply,
                &epochs.non_myopic,
                epochs.rupd_monetary,
                // Hand the boundary whatever the per-block pulses accumulated.
                // `take` clears it with the rest of the RUPD freeze below, so a
                // fold cannot survive into the next epoch and be resumed
                // against a rotated GO snapshot.
                epochs.rupd_fold.fold.take(),
            );
            if let Some(non_myopic) = epochs.frozen_non_myopic() {
                rupd.non_myopic = non_myopic;
            }

            // Issue #438/#471: per-boundary reward-debug dump.  No-op
            // unless the crate is built with `--features
            // reward-debug-dump` AND `DUGITE_REWARD_DEBUG_DUMP=<dir>` is
            // set at runtime.  Only fires when GO is non-empty.
            #[cfg(feature = "reward-debug-dump")]
            if let Some(go) = go_ref {
                // `certs.reward_accounts` is an imbl map (k-window sharing); the
                // debug dumper takes a plain `&HashMap`, so collect a snapshot.
                let ra_std: std::collections::HashMap<Hash32, Lovelace> = certs
                    .reward_accounts
                    .iter()
                    .map(|(k, v)| (*k, *v))
                    .collect();
                crate::state::reward_debug::maybe_dump(
                    ctx.current_epoch.0,
                    new_epoch.0,
                    rupd_pp,
                    &epochs.prev_d,
                    epochs.prev_protocol_version_major,
                    epochs.reserves,
                    epochs.treasury,
                    epochs.snapshots.ss_fee,
                    go,
                    &epochs.snapshots.bprev_blocks_by_pool,
                    &ra_std,
                    &rupd,
                );
            }

            // Apply RUPD: adjust reserves and treasury (signed — issue #796)
            epochs.reserves.0 = apply_reserves_delta(epochs.reserves.0, rupd.delta_reserves);
            epochs.treasury.0 = epochs
                .treasury
                .0
                .checked_add(rupd.delta_treasury)
                .expect("RUPD delta_treasury overflows treasury u64");

            // Distribute rewards to registered accounts; unregistered → treasury
            for (cred_hash, reward) in &rupd.rewards {
                if reward.0 > 0 {
                    if certs.reward_accounts.contains_key(cred_hash) {
                        *certs
                            .reward_accounts
                            .entry(*cred_hash)
                            .or_insert(Lovelace(0)) += *reward;
                    } else {
                        epochs.treasury.0 = epochs
                            .treasury
                            .0
                            .checked_add(reward.0)
                            .expect("treasury overflow on undistributed reward");
                    }
                }
            }

            // `frTotalUnregistered` / `compactCoinOrError` for a NEGATIVE
            // aggregated reward (reserves above the max supply).
            crate::state::apply_negative_rewards(
                &rupd.negative_rewards,
                &rupd.negative_entries,
                |c| certs.reward_accounts.contains_key(c),
                &mut epochs.treasury.0,
            );

            // `applyRUpd` installs the reward update's `nonMyopic` as the new
            // `esNonMyopic` — a wholesale replacement; the decay-and-combine
            // already happened in `updateNonMyopic`.
            epochs.non_myopic = rupd.non_myopic.clone();

            // #615d: expose the freshly-applied RUPD to the epoch-state dumper.
            // Without this, `epoch_state_debug::rewards_summary` sees `None` and
            // emits `total_distributed = 0`, masking the real per-pool payout.
            epochs.last_applied_rupd = Some(rupd);
        } else {
            // #1072 (F7): no update was applied, so the debug dumper must not
            // report the PREVIOUS boundary's one as fresh. Haskell's
            // `rewardUpdate` field is null on this path; a stale `Some` here
            // manufactures phantom diffs in the cross-validation harness at
            // exactly the boundary it would be inspecting.
            epochs.last_applied_rupd = None;
        }

        // Issue #670: drain `utxo.epoch_fees` by the same `ssFee` that the
        // RUPD just consumed. Haskell `applyRUpd` does
        // `lsUTxOStateL . utxosFeesL %~ (`addDeltaCoin` deltaF ru)` where
        // `deltaF = -ssFee` (the snapshot fee captured at startStep). The
        // residual stays in `utxosFees` and only the current `ssFee` portion
        // leaves — `utxosFees` is therefore a multi-epoch running total, not
        // a per-epoch counter. Mirror the drain here so dugite's
        // `epoch_fees` reaches the same final value as the Haskell ancillary
        // import at the same anchor (verify-ledger-snapshot field
        // `epoch_fees`). The reset to zero at the end of the function is
        // removed below.
        // #1072: the drain is part of the REWARD UPDATE, not of the boundary.
        // `deltaF = invert (toDeltaCoin feesSS)` is a field of `RewardUpdate`
        // (PulsingReward.hs:276) applied only by `updateRewards`, so on the
        // `SNothing` arm Haskell leaves `utxosFees` untouched and SNAP captures
        // the FULL undrained pot into the next `ssFee`. Draining it here
        // regardless would destroy `ss_fee` lovelace on exactly the boundary
        // this gate exists to protect — a pot-conservation break, plus a
        // short fee pot for the NEXT reward update.
        if epochs.rupd_pulser_started {
            let drained = epochs.snapshots.ss_fee;
            utxo.epoch_fees.0 -= drained.0;
        }

        // MIR rule — Haskell NEWEPOCH ordering: applyRUpd → MIR → EPOCH(SNAP → POOLREAP
        // → UPEC).  `Cardano.Ledger.Shelley.Rules.NewEpoch.newEpochTransition` runs
        // `es'' <- trans @(EraRule "MIR") es'` BEFORE `trans @(EraRule "EPOCH")`, and
        // SNAP is EPOCH's first sub-rule — so MIR's treasury/reserves → reward-account
        // credits MUST be applied BEFORE the mark snapshot is taken below.  Previously
        // this ran at the END of the boundary (after the mark snapshot was built), so a
        // treasury/reserve MIR credited at the boundary was excluded from go.pool_stake /
        // total_active_stake (the apparent-performance sigmaA denominator) → uniform
        // ~4.99 ppm reward under-scaling (e.g. mainnet ep246 reserves +82,270,482 /
        // treasury -55,269, traced to dd1971's ep242 treasury-MIR of 2,483,312,791).
        // `Cardano.Ledger.Shelley.Rules.Mir.applyMIR`: irwd = iRTreasury ∩ accountsMap;
        // casTreasury -= totT; accounts += irwd.  See issues #631, #0.
        crate::state::certificates::apply_pending_mir(certs, epochs);

        // Step 3: SNAP — rotate snapshots, capture fees, update bprev.
        //
        // Per Haskell SNAP rule: `ssFee = utxosFees` of the **post-applyRUpd**
        // state. We already applied RUPD and drained above, so `epoch_fees`
        // is the post-drain residual; capturing it here matches Haskell's
        // ordering exactly.
        let captured_fees = utxo.epoch_fees;
        epochs.snapshots.go = epochs.snapshots.set.take();
        epochs.snapshots.set = epochs.snapshots.mark.take();
        epochs.snapshots.ss_fee = captured_fees;
        epochs.snapshots.bprev_block_count = bprev_block_count;
        epochs.snapshots.bprev_blocks_by_pool = bprev_blocks_by_pool;
        epochs.snapshots.rupd_ready = true;

        // Build pool_stake from current stake distribution + delegations.
        let mut pool_stake: HashMap<Hash28, Lovelace> =
            HashMap::with_capacity(certs.pool_params.len());
        for (cred_hash, pool_id) in certs.delegations.iter() {
            let utxo_stake = certs
                .stake_distribution
                .stake_map
                .get(cred_hash)
                .copied()
                .unwrap_or(Lovelace(0));
            let reward_balance = certs
                .reward_accounts
                .get(cred_hash)
                .copied()
                .unwrap_or(Lovelace(0));
            let total_stake = Lovelace(utxo_stake.0.saturating_add(reward_balance.0));
            *pool_stake.entry(*pool_id).or_insert(Lovelace(0)) += total_stake;
        }

        // Resolve deferred pointer-addressed UTxO stake at SNAP time.
        if !epochs.ptr_stake.is_empty() {
            for (pointer, &coin) in &epochs.ptr_stake {
                if coin == 0 {
                    continue;
                }
                if let Some(cred_hash) = certs.pointer_map.get(pointer) {
                    if certs.reward_accounts.contains_key(cred_hash) {
                        if let Some(pool_id) = certs.delegations.get(cred_hash) {
                            *pool_stake.entry(*pool_id).or_insert(Lovelace(0)) += Lovelace(coin);
                        }
                    }
                }
            }
        }

        // Build per-credential snapshot_stake (only delegated credentials).
        let mut snapshot_stake: HashMap<Hash32, Lovelace> =
            HashMap::with_capacity(certs.delegations.len());
        for cred_hash in certs.delegations.keys() {
            let utxo_stake = certs
                .stake_distribution
                .stake_map
                .get(cred_hash)
                .copied()
                .unwrap_or(Lovelace(0));
            let reward_balance = certs
                .reward_accounts
                .get(cred_hash)
                .copied()
                .unwrap_or(Lovelace(0));
            let total = Lovelace(utxo_stake.0.saturating_add(reward_balance.0));
            if total.0 > 0 {
                snapshot_stake.insert(*cred_hash, total);
            }
        }

        // Resolve pointer-addressed UTxO coins into per-credential snapshot_stake.
        if !epochs.ptr_stake.is_empty() {
            for (pointer, &coin) in &epochs.ptr_stake {
                if coin == 0 {
                    continue;
                }
                if let Some(cred_hash) = certs.pointer_map.get(pointer) {
                    if certs.reward_accounts.contains_key(cred_hash)
                        && certs.delegations.contains_key(cred_hash)
                    {
                        *snapshot_stake.entry(*cred_hash).or_insert(Lovelace(0)) += Lovelace(coin);
                    }
                }
            }
        }

        // Create the new mark snapshot.
        // Convert imbl::HashMap delegations → Arc<std::HashMap> for StakeSnapshot.
        // Only credentials that carry stake belong in the mark snapshot (see
        // `delegations_with_stake`).
        let mark_delegations =
            crate::state::delegations_with_stake(&certs.delegations, &snapshot_stake);
        let (pool_num_delegators, pool_self_delegated_owners) = crate::state::pool_delegator_data(
            certs.delegations.values(),
            |k| certs.delegations.get(k),
            &certs.pool_params,
            &certs.unusual,
        );
        epochs.snapshots.mark = Some(StakeSnapshot {
            pool_num_delegators,
            pool_self_delegated_owners,
            epoch: new_epoch,
            delegations: mark_delegations,
            pool_stake,
            pool_params: Arc::clone(&certs.pool_params),
            stake_distribution: Arc::new(snapshot_stake),
            epoch_fees: utxo.epoch_fees,
            epoch_block_count: consensus.epoch_block_count,
            // Frozen: this `Arc::clone` makes the later `Arc::make_mut(..).clear()`
            // copy-on-write rather than mutating the map the snapshot holds, so do not
            // "optimise" that clone away. `nesBprev` is `snapshots.bprev_blocks_by_pool`,
            // not this copy.
            epoch_blocks_by_pool: Arc::clone(&consensus.epoch_blocks_by_pool),
            leios_committee_size: 0,
            leios_max_key_age: 0,
            unusual: None,
            committee: Default::default(),
        });

        // Apply future pool parameters (re-registrations deferred from previous epoch).
        if !certs.future_pool_params.is_empty() {
            let pool_params = Arc::make_mut(&mut certs.pool_params);
            for (pool_id, pool_reg) in std::mem::take(&mut certs.future_pool_params) {
                if pool_params.contains_key(&pool_id) {
                    pool_params.insert(pool_id, pool_reg);
                }
                // Pools only in future (retired between re-reg and boundary): dropped.
            }
        }

        // Process pending pool retirements for this epoch.
        let retiring_pools: Vec<Hash28> = certs
            .pending_retirements
            .iter()
            .filter_map(|(pool_id, epoch)| {
                if *epoch == new_epoch {
                    Some(*pool_id)
                } else {
                    None
                }
            })
            .collect();
        if !retiring_pools.is_empty() {
            for pool_id in &retiring_pools {
                certs.pending_retirements.remove(pool_id);
            }
            for pool_id in &retiring_pools {
                if let Some(pool_reg) = Arc::make_mut(&mut certs.pool_params).remove(pool_id) {
                    let pool_deposit = Lovelace(certs.take_pool_deposit(pool_id));
                    let op_key = reward_account_to_hash(&pool_reg.reward_account);
                    if certs.reward_accounts.contains_key(&op_key) {
                        *certs.reward_accounts.entry(op_key).or_insert(Lovelace(0)) += pool_deposit;
                    } else {
                        epochs.treasury.0 = epochs
                            .treasury
                            .0
                            .checked_add(pool_deposit.0)
                            .expect("treasury overflow on pool deposit refund");
                    }
                    certs
                        .delegations
                        .retain(|_, delegated_pool| delegated_pool != pool_id);
                    debug!(
                        "Pool retired at epoch {}: {} (deposit {} refunded)",
                        new_epoch.0,
                        pool_id.to_hex(),
                        pool_deposit.0
                    );
                }
            }
        }
        // Clean up retirements from past epochs.
        certs
            .pending_retirements
            .retain(|_, epoch| *epoch > new_epoch);

        // (MIR rule moved EARLIER — see `apply_pending_mir` after applyRUpd, before SNAP.
        //  Haskell applies MIR in NEWEPOCH before EPOCH/SNAP so the mark snapshot reflects
        //  the MIR'd reward balances; running it here, after SNAP+POOLREAP, excluded a
        //  boundary's MIR credit from total_active_stake.  See issue #0.)

        // Capture prevPParams BEFORE PPUP updates.
        //
        // Post-Babbage (PV >= 7) `d` is conceptually 0 (no overlay slots —
        // Babbage drops `ppDG` from PParams). dugite carries a flat
        // `ProtocolParameters` across all eras, so we synthesise the
        // post-Babbage Rational zero here.  Pre-Babbage we keep the exact
        // rational from PParams — never go through f64 (issue #629).
        let old_d = if epochs.protocol_params.protocol_version_major >= 7 {
            dugite_primitives::transaction::Rational {
                numerator: 0,
                denominator: 1,
            }
        } else {
            epochs.protocol_params.d.clone()
        };
        let old_proto_major = epochs.protocol_params.protocol_version_major;
        let old_params = epochs.protocol_params.clone();

        // Apply pre-Conway PP update proposals (PPUP/UPEC rule).
        //
        // Haskell's `votedFuturePParams` (Shelley.Rules.Ppup) enacts a
        // pre-Conway PPUP only when a quorum of genesis delegates voted for
        // the byte-identical `PParamsUpdate` value; it never counts
        // distinct proposers and field-merges their proposals together.
        // Ties or a value short of quorum enact nothing. Issue #784.
        let lookup_epoch = EpochNo(new_epoch.0.saturating_sub(1));
        if let Some(proposals) = epochs.pending_pp_updates.remove(&lookup_epoch) {
            let proposal_map = crate::validation::ppup::fold_pp_proposals(&proposals);
            if let Some(winner) = crate::validation::ppup::voted_future_pparams(
                &proposal_map,
                ctx.update_quorum,
                &epochs.protocol_params,
            ) {
                // Apply the winning (quorum-reaching) update to protocol params.
                apply_pp_update(&mut epochs.protocol_params, &winner);
                // ppExtraEntropy is consumed only by the epoch-nonce TICKN, so
                // it lives in the consensus sub-state rather than
                // ProtocolParameters. Sticky: only an update that carries the
                // field changes it (`Some(Neutral)` explicitly resets it).
                if let Some(extra) = winner.extra_entropy {
                    consensus.extra_entropy = extra;
                }
                debug!(
                    epoch = new_epoch.0,
                    "Pre-Conway protocol parameter update applied (voted quorum)"
                );
            }
        }
        // Clean up past-epoch proposals.
        epochs
            .pending_pp_updates
            .retain(|epoch, _| *epoch >= lookup_epoch);

        // Promote future proposals -> current.
        if !epochs.future_pp_updates.is_empty() {
            let promoted = std::mem::take(&mut epochs.future_pp_updates);
            for (epoch, proposals) in promoted {
                epochs
                    .pending_pp_updates
                    .entry(epoch)
                    .or_default()
                    .extend(proposals);
            }
        }

        // Recalculate totalObligation (deposits) from scratch.
        {
            let obl_stake: u64 = certs.stake_key_deposits.values().sum();
            let obl_pool: u64 = certs.pool_deposits.values().sum();
            let obl_drep: u64 = gov.governance.dreps.values().map(|d| d.deposit.0).sum();
            let obl_proposal: u64 = gov
                .governance
                .proposals
                .values()
                .map(|p| p.procedure.deposit.0)
                .sum();
            certs.total_stake_key_deposits = obl_stake;
            debug!(
                epoch = new_epoch.0,
                obl_stake, obl_pool, obl_drep, obl_proposal, "totalObligation recalculated"
            );
        }

        // Compute the new epoch nonce.
        //
        // TPraos eras (Shelley/Allegra/Mary/Alonzo) run the TICKN rule
        // (Haskell `Cardano.Protocol.TPraos.Rules.Tickn.tickTransition`):
        //   η0 = candidateNonce ⭒ prevHashNonce ⭒ extraEntropy
        // extraEntropy is NeutralNonce on virtually every epoch, but mainnet
        // injected a non-neutral value effective epoch 259 — omitting it
        // desynchronises the epoch nonce (and thus every VRF check) from there.
        //
        // #1015: this function is ALSO the shared pre-Conway boundary for
        // BABBAGE, which is a **Praos** era — `tickChainDepState` folds only
        // TWO terms and `extraEntropy` does not exist for Praos at all. Folding
        // the third term there was wrong. The mode is derived from `ctx.era`
        // inside `compute_epoch_boundary_nonce`'s caller so there is one code
        // path and no way to select the wrong formula; see `EpochNonceMode`.
        let candidate = consensus.candidate_nonce;
        let prev_hash_nonce = consensus.last_epoch_block_nonce;
        let nonce_mode = super::common::EpochNonceMode::for_era(ctx.era);
        if nonce_mode == super::common::EpochNonceMode::Praos {
            // `praosStatePreviousEpochNonce` (ouroboros-consensus 11.2.4 `Protocol/Praos.hs`
            // L464-465). The state of TPraos has no such field (`Protocol/TPraos.hs` L263-266);
            // its translation at the Babbage fork sets it to the epoch nonce (`Protocol/Praos.hs`
            // L775-776), which the tick of that same boundary then does again.
            consensus.previous_epoch_nonce = consensus.epoch_nonce;
        }
        consensus.epoch_nonce = super::common::compute_epoch_boundary_nonce(
            nonce_mode,
            candidate,
            prev_hash_nonce,
            consensus.extra_entropy,
        );

        // DIAGNOSTIC (#15 epoch-nonce debug): log the TICKN inputs + result so we
        // can cross-validate the epoch nonce against the live mainnet value.
        // debug-level: fires every epoch boundary during from-genesis replay,
        // which floods the default INFO log.
        tracing::debug!(
            epoch = new_epoch.0,
            candidate = %candidate.to_hex(),
            prev_hash_nonce = %prev_hash_nonce.to_hex(),
            lab_nonce = %consensus.lab_nonce.to_hex(),
            epoch_nonce = %consensus.epoch_nonce.to_hex(),
            old_d = %format!("{}/{}", old_d.numerator, old_d.denominator),
            new_d = %format!(
                "{}/{}",
                epochs.protocol_params.d.numerator, epochs.protocol_params.d.denominator
            ),
            evolving = %consensus.evolving_nonce.to_hex(),
            frozen = %(consensus.candidate_nonce != consensus.evolving_nonce),
            extra_entropy = ?consensus.extra_entropy,
            "TICKN epoch nonce computed"
        );

        // Update prevHashNonce to current labNonce for NEXT epoch.
        consensus.last_epoch_block_nonce = consensus.lab_nonce;

        // Set prevPParams from values captured BEFORE PPUP.
        epochs.prev_d = old_d;
        epochs.prev_protocol_version_major = old_proto_major;
        epochs.prev_protocol_params = old_params;

        // Reset per-epoch accumulators.
        //
        // Issue #670: `utxo.epoch_fees` is NOT reset here — it was drained
        // earlier by `ssFee` (matching Haskell `applyRUpd`'s
        // `utxosFees -= ssFee` semantics). The residual carries forward as
        // the multi-epoch running total Haskell tracks in `utxosFees`.
        Arc::make_mut(&mut consensus.epoch_blocks_by_pool).clear();
        consensus.epoch_block_count = 0;

        Ok(())
    }

    /// Evolve nonce state after a Shelley+ block header.
    ///
    /// Delegates to `common::compute_shelley_nonce` which implements Haskell's
    /// `reupdateChainDepState` nonce state machine: evolving nonce, candidate
    /// nonce freeze, lab nonce, and block production tracking.
    fn evolve_nonce(
        &self,
        header: &BlockHeader,
        ctx: &RuleContext,
        consensus: &mut ConsensusSubState,
    ) {
        // Compute first slots of current and next epochs.
        let first_slot_of_current_epoch = common::first_slot_of_shelley_epoch(
            ctx.current_epoch.0,
            ctx.shelley_transition_epoch,
            ctx.byron_epoch_length,
            ctx.epoch_length,
        );
        let first_slot_of_next_epoch = first_slot_of_current_epoch.saturating_add(ctx.epoch_length);

        // For Babbage+ (proto >= 7), Haskell forces d=0 (full Praos).
        // Pre-Babbage uses the current pparams d as a rational.
        let (d_num, d_den) = if ctx.params.protocol_version_major >= 7 {
            (0u64, 1u64)
        } else {
            (ctx.params.d.numerator, ctx.params.d.denominator.max(1))
        };

        // Shelley through Mary use 3k/f stability window (not 4k/f).
        common::compute_shelley_nonce(
            header,
            ctx.current_slot,
            first_slot_of_current_epoch,
            first_slot_of_next_epoch,
            ctx.stability_window_3kf,
            d_num,
            d_den,
            consensus,
        );
    }

    /// Shelley minimum fee: `min_fee_a * tx_size + min_fee_b`.
    ///
    /// Simple linear fee formula. Same formula applies across Shelley, Allegra,
    /// and Mary eras — the coefficients come from the current protocol params.
    fn min_fee(&self, tx: &Transaction, ctx: &RuleContext, _utxo: &UtxoSubState) -> u64 {
        let tx_size = tx.raw_cbor.as_ref().map_or(0, |b| b.len() as u64);
        ctx.params
            .min_fee_a
            .checked_mul(tx_size)
            .and_then(|product| product.checked_add(ctx.params.min_fee_b))
            .unwrap_or(u64::MAX)
    }

    /// Era transition handler for Shelley/Allegra/Mary boundaries.
    ///
    /// **Shelley → Allegra (`from_era == Shelley, ctx.era == Allegra`)**
    ///
    /// Implements `returnRedeemAddrsToReserves` from
    /// `Cardano.Ledger.Allegra.Translation` (cardano-ledger):
    ///
    /// ```haskell
    /// returnRedeemAddrsToReserves es = es { esChainAccountState = acnt'
    ///                                     , esLState = ls' }
    ///   where
    ///     UTxO utxo = utxosUtxo us
    ///     (redeemers, nonredeemers) =
    ///       Map.partition (maybe False isBootstrapRedeemer . view bootAddrTxOutF) utxo
    ///     acnt' = acnt { casReserves = casReserves acnt <+> sumCoinUTxO (UTxO redeemers) }
    ///     us'   = us   { utxosUtxo   = UTxO nonredeemers }
    /// ```
    ///
    /// `isBootstrapRedeemer` = the TxOut's address is a Byron `BootstrapAddress`
    /// whose inner `addr_type` field is `2` (ATRedeem / AVVM voucher-redemption
    /// address).  All such UTxOs are removed from the live set and their coin
    /// (lovelace only — multi-asset did not exist in Shelley) is added to reserves.
    ///
    /// This runs exactly ONCE at the Shelley→Allegra hard fork. On mainnet
    /// this purges the remaining unredeemed AVVM vouchers (~299 M ADA) and
    /// adds them back to reserves.
    ///
    /// **All other boundaries (Byron→Shelley, Allegra→Mary)**
    ///
    /// PV carry-forward is a no-op: `upgradeXxxPParams` in Haskell does a
    /// zero-cost `coerce`; PV bumps are driven by PPUP proposals, not by the
    /// era transition itself.  Byron→Shelley staking state (genesis delegates,
    /// initial funds) is already initialised during `LedgerState` construction.
    fn on_era_transition(
        &self,
        from_era: Era,
        ctx: &RuleContext,
        utxo: &mut UtxoSubState,
        _certs: &mut CertSubState,
        _gov: &mut GovSubState,
        _consensus: &mut ConsensusSubState,
        epochs: &mut EpochSubState,
    ) -> Result<(), LedgerError> {
        // Byron → Shelley: initialise Shelley reserves from the LIVE Byron UTxO.
        // Haskell (Cardano.Ledger.Shelley.API.ByronTranslation,
        // translateToShelleyLedgerStateFromUtxo):
        //   reserves = word64ToCoin maxLovelaceSupply <-> sumCoinUTxO utxoShelley
        // where utxoShelley is the live Byron UTxO at the fork (NOT the genesis
        // distribution). The from-genesis bootstrap path initialises reserves as
        // `max - Σ(byron genesis avvmDistr)` BEFORE replaying Byron, which does
        // not account for the Byron transaction fees BURNED over the Byron era
        // (Byron fees are removed from the UTxO and credited nowhere). Recompute
        // from the live UTxO so reserves matches Haskell exactly (treasury,
        // rewards and deposits are all 0 at the fork). The unredeemed AVVM redeem
        // UTxOs are still in the UTxO here (they move to reserves only at the
        // Shelley→Allegra boundary, below), so they are correctly counted against
        // reserves now. On the Mithril-import path this branch never fires (the
        // node starts post-Byron with Haskell-correct reserves).
        if from_era == Era::Byron && ctx.era == Era::Shelley {
            // Haskell `translateUTxOByronToShelley`
            // (Cardano.Ledger.Shelley.API.ByronTranslation) filters the translated
            // UTxO with the guard `txOutShelley ^. coinTxOutL /= zero`:
            //   "In some testnets there are a few TxOuts with zero values injected at
            //    initialization of Byron. We do not allow zero values in TxOuts in
            //    Shelley."
            // Drop them BEFORE recomputing reserves so the live Shelley UTxO membership
            // matches Haskell exactly. (Zero-coin entries contribute 0 to sumCoinUTxO,
            // so reserves is unaffected; the divergence this prevents is a later spend
            // of a zero-value Byron output that Haskell would reject as BadInputsUTxO.)
            // See issue #798.
            drop_zero_value_byron_txouts(utxo, true);
            recompute_shelley_initial_reserves(utxo, epochs, ctx.max_lovelace_supply);
            // Byron fees are burned, not carried forward: Haskell's
            // `translateToShelleyLedgerStateFromUtxo` constructs a brand-new
            // `UTxOState` with `utxosFees = Coin 0` and `esSnapshots =
            // emptySnapShots` (ssFee = Coin 0) — there is no accumulated
            // Byron fee-pot value to preserve. The reserves recomputation
            // above is the ONLY place burned Byron fees are accounted for
            // (they're implicitly absent from `sumCoinUTxO(liveByronUTxO)`,
            // which flows automatically into reserves). Oracle-confirmed
            // 2026-07-06 against IntersectMBO/cardano-ledger
            // `ByronTranslation.hs:103-181` (issue #797). Without this reset,
            // ValidateAll's Byron path accumulates the real implicit fee
            // (inputs - outputs) into `epoch_fees` while ApplyOnly
            // accumulates `tx.body.fee.0` (always 0 for decoded Byron txs),
            // so the two modes hold different `ss_fee` at the fork and
            // diverge forever.
            utxo.epoch_fees = dugite_primitives::value::Pot(0);
            return Ok(());
        }

        // Shelley → Allegra: returnRedeemAddrsToReserves
        // Haskell: Cardano.Ledger.Allegra.Translation (TranslateEra AllegraEra ShelleyEra)
        if from_era == Era::Shelley && ctx.era == Era::Allegra {
            return_redeem_addrs_to_reserves(utxo, epochs, true);
            return Ok(());
        }

        debug!(
            "{:?} -> {:?} era transition (ctx.era={:?}): no ledger-side state \
             mutation; PV carry-forward is a no-op, PPUP drives all bumps",
            from_era, ctx.era, ctx.era,
        );
        Ok(())
    }

    /// Compute the set of required VKey witnesses for a Shelley/Allegra/Mary transaction.
    ///
    /// Required witnesses come from three sources:
    /// 1. **Spending inputs**: payment credential key hashes from UTxO outputs being consumed.
    /// 2. **Withdrawals**: reward account credential key hashes.
    /// 3. **Certificates**: key hashes from stake credential operations and pool operations.
    ///
    /// Script credentials (hash prefix 0x01 in byte 28) are excluded — they require
    /// script witnesses, not VKey witnesses.
    fn required_witnesses(
        &self,
        tx: &Transaction,
        _ctx: &RuleContext,
        utxo: &UtxoSubState,
        _certs: &CertSubState,
        _gov: &GovSubState,
    ) -> HashSet<Hash28> {
        let mut witnesses = HashSet::new();

        // 1. Spending input pubkey hashes.
        for input in &tx.body.inputs {
            if let Some(output) = utxo.utxo_set.lookup(input) {
                if let Some(Credential::VerificationKey(hash)) = output.address.payment_credential()
                {
                    witnesses.insert(*hash);
                }
            }
        }

        // 2. Withdrawal key hashes.
        for reward_account in tx.body.withdrawals.keys() {
            if reward_account.len() >= 29 {
                // Bit 4 of header byte: 0 = key, 1 = script.
                // Only require VKey witness for key-based reward accounts.
                if reward_account[0] & 0x10 == 0 {
                    let mut key_bytes = [0u8; 28];
                    key_bytes.copy_from_slice(&reward_account[1..29]);
                    witnesses.insert(Hash28::from_bytes(key_bytes));
                }
            }
        }

        // 3. Certificate key hashes.
        for cert in &tx.body.certificates {
            match cert {
                Certificate::StakeRegistration(Credential::VerificationKey(hash))
                | Certificate::StakeDeregistration(Credential::VerificationKey(hash)) => {
                    witnesses.insert(*hash);
                }
                Certificate::StakeDelegation {
                    credential: Credential::VerificationKey(hash),
                    ..
                } => {
                    witnesses.insert(*hash);
                }
                Certificate::PoolRegistration(params) => {
                    // Pool operator key hash is required.
                    witnesses.insert(params.operator);
                    // Pool owner key hashes are required.
                    for owner in &params.pool_owners {
                        witnesses.insert(*owner);
                    }
                }
                Certificate::PoolRetirement { pool_hash, .. } => {
                    witnesses.insert(*pool_hash);
                }
                _ => {}
            }
        }

        witnesses
    }
}

// ---------------------------------------------------------------------------
// Helper: extract Hash32 from reward account bytes
// ---------------------------------------------------------------------------

/// Extract a Hash32 from a raw reward account byte string (29 bytes:
/// 1-byte header + 28-byte credential hash).
///
/// Mirrors `LedgerState::reward_account_to_hash` and
/// `common::reward_account_to_hash`.
fn reward_account_to_hash(reward_account: &[u8]) -> Hash32 {
    let mut key_bytes = [0u8; 32];
    if reward_account.len() >= 29 {
        key_bytes[..28].copy_from_slice(&reward_account[1..29]);
        if reward_account[0] & 0x10 != 0 {
            key_bytes[28] = 0x01;
        }
    }
    Hash32::from_bytes(key_bytes)
}

// ---------------------------------------------------------------------------
// Helper: apply protocol parameter update to ProtocolParameters
// ---------------------------------------------------------------------------

/// Apply a merged ProtocolParamUpdate to the current ProtocolParameters.
///
/// Each field in the update, if `Some`, overrides the corresponding field
/// in the protocol parameters.
pub(crate) fn apply_pp_update(
    params: &mut ProtocolParameters,
    update: &dugite_primitives::transaction::ProtocolParamUpdate,
) {
    if let Some(v) = update.min_fee_a {
        params.min_fee_a = v;
    }
    if let Some(v) = update.min_fee_b {
        params.min_fee_b = v;
    }
    if let Some(v) = update.max_block_body_size {
        params.max_block_body_size = v;
    }
    if let Some(v) = update.max_tx_size {
        params.max_tx_size = v;
    }
    if let Some(v) = update.max_block_header_size {
        params.max_block_header_size = v;
    }
    if let Some(v) = &update.key_deposit {
        params.key_deposit = *v;
    }
    if let Some(v) = &update.pool_deposit {
        params.pool_deposit = *v;
    }
    if let Some(v) = update.e_max {
        params.e_max = v;
    }
    if let Some(v) = update.n_opt {
        params.n_opt = v;
    }
    if let Some(v) = &update.a0 {
        params.a0 = v.clone();
    }
    if let Some(v) = &update.rho {
        params.rho = v.clone();
    }
    if let Some(v) = &update.tau {
        params.tau = v.clone();
    }
    if let Some(v) = &update.d {
        params.d = v.clone();
    }
    if let Some(v) = &update.min_pool_cost {
        params.min_pool_cost = *v;
    }
    if let Some(v) = &update.min_utxo_value {
        params.min_utxo_value = *v;
    }
    if let Some(v) = &update.ada_per_utxo_byte {
        // Key-17 disambiguation — must run BEFORE `update.protocol_version_major`
        // is applied below (issue #919; see
        // `ProtocolParameters::apply_key17_update`).
        params.apply_key17_update(*v);
    }
    if let Some(v) = &update.cost_models {
        params.cost_models = v.clone();
    }
    if let Some(v) = &update.execution_costs {
        params.execution_costs = v.clone();
    }
    if let Some(v) = &update.max_tx_ex_units {
        params.max_tx_ex_units = *v;
    }
    if let Some(v) = &update.max_block_ex_units {
        params.max_block_ex_units = *v;
    }
    if let Some(v) = update.max_val_size {
        params.max_val_size = v;
    }
    if let Some(v) = update.collateral_percentage {
        params.collateral_percentage = v;
    }
    if let Some(v) = update.max_collateral_inputs {
        params.max_collateral_inputs = v;
    }
    if let Some(v) = update.protocol_version_major {
        params.protocol_version_major = v;
    }
    if let Some(v) = update.protocol_version_minor {
        params.protocol_version_minor = v;
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eras::{EraRules, EraRulesImpl, RuleContext};
    use crate::state::{
        BlockValidationMode, EpochSnapshots, GovernanceState, PoolRegistration,
        StakeDistributionState,
    };
    use crate::utxo::UtxoSet;
    use crate::utxo_diff::DiffSeq;
    use dugite_primitives::address::Address;
    use dugite_primitives::block::{BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::{BlockNo, SlotNo};
    use dugite_primitives::transaction::{
        OutputDatum, TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet,
    };
    use dugite_primitives::value::Value;
    use std::collections::BTreeMap;

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    fn make_shelley_ctx(params: &ProtocolParameters) -> RuleContext<'_> {
        let delegates = Box::leak(Box::new(HashMap::new()));
        RuleContext {
            params,
            current_slot: 100,
            current_epoch: EpochNo(5),
            era: Era::Shelley,
            slot_config: None,
            node_network: None,
            genesis_delegates: delegates,
            update_quorum: 5,
            epoch_length: 432000,
            shelley_transition_epoch: 0,
            byron_epoch_length: 21600,
            stability_window: 129600,
            stability_window_3kf: 129600,
            randomness_stabilisation_window: 129600,
            tx_index: 0,
            conway_genesis: None,
            dijkstra_genesis: None,
            max_lovelace_supply: crate::state::MAX_LOVELACE_SUPPLY,
            leios_max_key_age: 0,
        }
    }

    fn make_utxo_sub(entries: Vec<(TransactionInput, TransactionOutput)>) -> UtxoSubState {
        let mut utxo_set = UtxoSet::new();
        for (input, output) in entries {
            utxo_set.insert(input, output);
        }
        UtxoSubState {
            utxo_set,
            diff_seq: DiffSeq::new(),
            epoch_fees: dugite_primitives::value::Pot(0),
            pending_donations: dugite_primitives::value::Pot(0),
        }
    }

    fn make_cert_sub() -> CertSubState {
        CertSubState {
            delegations: imbl::HashMap::new(),
            pool_params: Arc::new(HashMap::new()),
            future_pool_params: Default::default(),
            pending_retirements: HashMap::new(),
            vrf_key_hashes: Default::default(),
            reward_accounts: imbl::HashMap::new(),
            stake_key_deposits: imbl::HashMap::new(),
            pool_deposits: HashMap::new(),
            total_stake_key_deposits: 0,
            pointer_map: HashMap::new(),
            stake_distribution: StakeDistributionState {
                stake_map: HashMap::new(),
            },
            script_stake_credentials: HashSet::new(),
            pending_mir_reserves: std::collections::HashMap::new(),
            pending_mir_treasury: std::collections::HashMap::new(),
            pending_mir_delta_reserves: 0,
            pending_mir_delta_treasury: 0,
            bls_key_hashes: Default::default(),
            unusual: Default::default(),
        }
    }

    fn make_gov_sub() -> GovSubState {
        GovSubState {
            governance: Arc::new(GovernanceState::default()),
        }
    }

    fn make_epoch_sub() -> EpochSubState {
        EpochSubState {
            snapshots: EpochSnapshots::default(),
            treasury: Lovelace(0),
            reserves: Lovelace(0),
            pending_reward_update: None,
            non_myopic: Default::default(),
            last_applied_rupd: None,
            pending_pp_updates: BTreeMap::new(),
            future_pp_updates: BTreeMap::new(),
            ptr_stake: HashMap::new(),
            ptr_stake_excluded: false,
            protocol_params: ProtocolParameters::mainnet_defaults(),
            prev_protocol_params: ProtocolParameters::mainnet_defaults(),
            prev_protocol_version_major: 2,
            prev_d: dugite_primitives::transaction::Rational {
                numerator: 1,
                denominator: 1,
            },
            rupd_addrs_rew: None,
            rupd_pulser_started: false,
            rupd_monetary: None,
            rupd_snapshot: None,
            rupd_fold: Default::default(),
            rupd_pulses: 0,
            pending_avvm_return: 0,
        }
    }

    fn make_consensus_sub() -> ConsensusSubState {
        ConsensusSubState {
            evolving_nonce: Hash32::ZERO,
            candidate_nonce: Hash32::ZERO,
            epoch_nonce: Hash32::ZERO,
            previous_epoch_nonce: Hash32::ZERO,
            lab_nonce: Hash32::ZERO,
            last_epoch_block_nonce: Hash32::ZERO,
            extra_entropy: dugite_primitives::nonce::Nonce::Neutral,
            rolling_nonce: Hash32::ZERO,
            first_block_hash_of_epoch: None,
            prev_epoch_first_block_hash: None,
            epoch_blocks_by_pool: Arc::new(HashMap::new()),
            epoch_block_count: 0,
            opcert_counters: HashMap::new(),
        }
    }

    fn make_block_header(prev_hash: Hash32, issuer_vkey: Vec<u8>) -> BlockHeader {
        BlockHeader {
            header_hash: Hash32::ZERO,
            prev_hash,
            issuer_vkey,
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            block_number: BlockNo(0),
            slot: SlotNo(0),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion { major: 2, minor: 0 },
            kes_signature: vec![],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
        }
    }

    fn make_output(address: Address, coin: u64) -> TransactionOutput {
        TransactionOutput {
            address,
            value: Value::lovelace(coin),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        }
    }

    fn make_input(tx_id_byte: u8, index: u32) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([tx_id_byte; 32]),
            index,
        }
    }

    fn make_tx(
        tx_id_byte: u8,
        inputs: Vec<TransactionInput>,
        outputs: Vec<TransactionOutput>,
        fee: u64,
    ) -> Transaction {
        let body = TransactionBody {
            inputs,
            outputs,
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
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        };
        Transaction {
            era: Era::Shelley,
            hash: Hash32::from_bytes([tx_id_byte; 32]),
            body,
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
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
            raw_cbor: Some(vec![0u8; 200]),
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    fn make_enterprise_address(key_hash: Hash28) -> Address {
        let mut addr_bytes = vec![0x61]; // Enterprise, key credential, network 1
        addr_bytes.extend_from_slice(key_hash.as_bytes());
        Address::from_bytes(&addr_bytes).expect("valid enterprise address")
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    /// Verify that EraRulesImpl::for_era correctly maps Shelley/Allegra/Mary.
    #[test]
    fn test_era_rules_impl_for_shelley_allegra_mary() {
        assert!(matches!(
            EraRulesImpl::for_era(Era::Shelley),
            EraRulesImpl::Shelley(_)
        ));
        assert!(matches!(
            EraRulesImpl::for_era(Era::Allegra),
            EraRulesImpl::Shelley(_)
        ));
        assert!(matches!(
            EraRulesImpl::for_era(Era::Mary),
            EraRulesImpl::Shelley(_)
        ));
    }

    /// validate_block_body always succeeds for Shelley (no ExUnit checks).
    #[test]
    fn test_validate_block_body_always_succeeds() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let utxo = make_utxo_sub(vec![]);

        let block = dugite_primitives::block::Block {
            era: Era::Shelley,
            header: make_block_header(Hash32::ZERO, vec![]),
            transactions: vec![],
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        };

        assert!(rules.validate_block_body(&block, &ctx, &utxo).is_ok());
    }

    /// Apply an empty valid transaction — no inputs consumed, no outputs produced.
    #[test]
    fn test_apply_valid_tx_empty_tx() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();

        let tx = make_tx(0x01, vec![], vec![], 0);
        let result = rules.apply_valid_tx(
            &tx,
            BlockValidationMode::ApplyOnly,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
        );
        assert!(result.is_ok());
        let diff = result.unwrap();
        assert!(diff.inserts.is_empty());
        assert!(diff.deletes.is_empty());
    }

    /// Apply a valid transaction that spends a UTxO and produces a new one.
    #[test]
    fn test_apply_valid_tx_with_utxo() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);

        let key_hash = Hash28::from_bytes([0x42; 28]);
        let addr = make_enterprise_address(key_hash);
        let input = make_input(0xAA, 0);
        let spent_output = make_output(addr.clone(), 5_000_000);
        let mut utxo = make_utxo_sub(vec![(input.clone(), spent_output)]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();

        let tx = make_tx(
            0xBB,
            vec![input],
            vec![make_output(addr, 4_800_000)],
            200_000,
        );

        let result = rules.apply_valid_tx(
            &tx,
            BlockValidationMode::ApplyOnly,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
        );
        assert!(result.is_ok());
        let diff = result.unwrap();
        assert_eq!(diff.deletes.len(), 1);
        assert_eq!(diff.inserts.len(), 1);
        assert_eq!(utxo.epoch_fees.0, 200_000);
    }

    /// Shelley apply_invalid_tx must return an error.
    #[test]
    fn test_apply_invalid_tx_returns_error() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let mut utxo = make_utxo_sub(vec![]);

        let tx = make_tx(0x01, vec![], vec![], 0);
        let mut certs = make_cert_sub();
        let mut epochs = make_epoch_sub();
        let result = rules.apply_invalid_tx(
            &tx,
            BlockValidationMode::ApplyOnly,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut epochs,
        );
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            LedgerError::InvalidTransaction(_)
        ));
    }

    /// Minimum fee computation: min_fee_a * tx_size + min_fee_b.
    #[test]
    fn test_min_fee_linear() {
        let rules = ShelleyRules::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.min_fee_a = 44;
        params.min_fee_b = 155_381;
        let ctx = make_shelley_ctx(&params);
        let utxo = make_utxo_sub(vec![]);

        let tx = make_tx(0x01, vec![], vec![], 0); // 200 bytes raw_cbor
        let fee = rules.min_fee(&tx, &ctx, &utxo);
        // 44 * 200 + 155_381 = 8_800 + 155_381 = 164_181
        assert_eq!(fee, 164_181);
    }

    /// Byron -> Shelley bumps protocol_version to (2, 0). Mirrors the HFC
    /// era-crossing tick (issue #615, same class as resolved #481).
    #[test]
    fn test_on_era_transition_byron_to_shelley_does_not_bump_pv() {
        // After #630: on_era_transition must NOT write PV — PPUP via UPEC/NEWPP does that.
        // PV at Byron→Shelley comes from shelley-genesis.json::protocolParams::protocolVersion.
        let rules = ShelleyRules::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 2;
        params.protocol_version_minor = 0;
        let ctx = make_shelley_ctx(&params); // ctx.era = Era::Shelley
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();
        epochs.protocol_params.protocol_version_major = 2;
        epochs.protocol_params.protocol_version_minor = 0;

        let result = rules.on_era_transition(
            Era::Byron,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());
        assert_eq!(
            epochs.protocol_params.protocol_version_major, 2,
            "on_era_transition must NOT bump PV — PPUP via UPEC/NEWPP does that",
        );
        assert_eq!(epochs.protocol_params.protocol_version_minor, 0);
    }

    /// Issue #797: Byron→Shelley translation must zero `epoch_fees`, mirroring
    /// Haskell `translateToShelleyLedgerStateFromUtxo` (`ByronTranslation.hs`)
    /// which constructs a brand-new `UTxOState { utxosFees = Coin 0, .. }` and
    /// `esSnapshots = emptySnapShots` (`ssFee = Coin 0`) — Byron never had a
    /// running fee-pot accumulator to carry forward; burned Byron fees are
    /// accounted for solely via the reserves recomputation (they're absent
    /// from `sumCoinUTxO(liveByronUTxO)`). Without this reset, ValidateAll
    /// (which accumulates the real implicit Byron fee) and ApplyOnly (which
    /// accumulates `tx.body.fee.0`, always 0 for decoded Byron txs) hold
    /// different `ss_fee` at the fork and diverge forever.
    #[test]
    fn test_on_era_transition_byron_to_shelley_zeroes_epoch_fees() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params); // ctx.era = Era::Shelley
        let mut utxo = make_utxo_sub(vec![]);
        // Simulate ValidateAll's Byron path having accumulated real implicit
        // fees (inputs - outputs) over the Byron era.
        utxo.epoch_fees = dugite_primitives::value::Pot(123_456_789);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();

        let result = rules.on_era_transition(
            Era::Byron,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());
        assert_eq!(
            utxo.epoch_fees.0, 0,
            "Byron->Shelley translation must zero epoch_fees (Byron fees are burned, \
             not carried into the Shelley fee pot)"
        );
    }

    /// Shelley -> Allegra preserves protocol_version (PPUP drives bumps).
    #[test]
    fn test_on_era_transition_shelley_to_allegra_does_not_bump_pv() {
        let rules = ShelleyRules::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 3;
        let mut ctx = make_shelley_ctx(&params);
        ctx.era = Era::Allegra;
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();
        epochs.protocol_params.protocol_version_major = 3;
        epochs.protocol_params.protocol_version_minor = 0;

        let result = rules.on_era_transition(
            Era::Shelley,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());
        assert_eq!(
            epochs.protocol_params.protocol_version_major, 3,
            "on_era_transition must NOT bump PV — PPUP via UPEC/NEWPP does that",
        );
        assert_eq!(epochs.protocol_params.protocol_version_minor, 0);
    }

    /// Allegra -> Mary preserves protocol_version (PPUP drives bumps).
    #[test]
    fn test_on_era_transition_allegra_to_mary_does_not_bump_pv() {
        let rules = ShelleyRules::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 4;
        let mut ctx = make_shelley_ctx(&params);
        ctx.era = Era::Mary;
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();
        epochs.protocol_params.protocol_version_major = 4;
        epochs.protocol_params.protocol_version_minor = 0;

        let result = rules.on_era_transition(
            Era::Allegra,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());
        assert_eq!(
            epochs.protocol_params.protocol_version_major, 4,
            "on_era_transition must NOT bump PV — PPUP via UPEC/NEWPP does that",
        );
        assert_eq!(epochs.protocol_params.protocol_version_minor, 0);
    }

    /// Defensive: ShelleyRules is a no-op regardless of ctx.era.
    #[test]
    fn test_on_era_transition_shelleyrules_no_pv_mutation() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut ctx = make_shelley_ctx(&params);
        ctx.era = Era::Conway; // shouldn't happen in production, but must not mutate
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();
        epochs.protocol_params.protocol_version_major = 9;
        epochs.protocol_params.protocol_version_minor = 0;

        let result = rules.on_era_transition(
            Era::Byron,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());
        assert_eq!(
            epochs.protocol_params.protocol_version_major, 9,
            "ShelleyRules must never mutate PV",
        );
    }

    /// Basic epoch transition: fees reset, block count reset, mark snapshot created.
    #[test]
    fn test_process_epoch_transition_basic() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();

        utxo.epoch_fees = dugite_primitives::value::Pot(1_000_000);
        consensus.epoch_block_count = 100;

        let result = rules.process_epoch_transition(
            EpochNo(6),
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
            &mut consensus,
        );
        assert!(result.is_ok());

        // Issue #670: `epoch_fees` mirrors Haskell `utxosFees` (multi-epoch
        // cumulative). applyRUpd drains by the prior `ssFee` (zero here
        // since `make_epoch_sub` seeds it that way), so the 1_000_000
        // lovelace carries forward and is also captured into the new
        // `ssFee` for the next boundary's RUPD.
        assert_eq!(utxo.epoch_fees.0, 1_000_000);
        assert_eq!(consensus.epoch_block_count, 0);
        assert!(epochs.snapshots.mark.is_some());
        assert_eq!(epochs.snapshots.ss_fee.0, 1_000_000);
    }

    /// Epoch transition with pool retirement: pool removed, deposit refunded.
    #[test]
    fn test_process_epoch_transition_pool_retirement() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();

        // Register a pool.
        let pool_id = Hash28::from_bytes([0xAA; 28]);
        let pool_reg = PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::ZERO,
            pledge: Lovelace(10_000_000_000),
            cost: Lovelace(340_000_000),
            margin_numerator: 1,
            margin_denominator: 100,
            reward_account: vec![0xe0; 29],
            owners: vec![Hash28::from_bytes([0xCC; 28])],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        Arc::make_mut(&mut certs.pool_params).insert(pool_id, pool_reg);
        certs.pool_deposits.insert(pool_id, 500_000_000);

        // Register the operator's reward account.
        let op_key = reward_account_to_hash(&[0xe0; 29]);
        certs.reward_accounts.insert(op_key, Lovelace(0));

        // Schedule retirement at epoch 6.
        certs.pending_retirements.insert(pool_id, EpochNo(6));

        let result = rules.process_epoch_transition(
            EpochNo(6),
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
            &mut consensus,
        );
        assert!(result.is_ok());

        assert!(!certs.pool_params.contains_key(&pool_id));
        assert_eq!(certs.reward_accounts.get(&op_key).unwrap().0, 500_000_000);
        assert!(certs.pending_retirements.is_empty());
    }

    /// Run one retirement of a pool through `ShelleyRules.process_epoch_transition`
    /// with `stored` as its deposit entry (`None` = no entry) and a current
    /// `poolDeposit` that differs from it. Returns the operator's balance.
    fn shelley_retire_with_stored_deposit(stored: Option<u64>) -> Lovelace {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        assert_ne!(params.pool_deposit.0, 123_000_000);
        let ctx = make_shelley_ctx(&params);
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();
        let pool_id = Hash28::from_bytes([0xAB; 28]);
        let reward_addr = vec![0xe0u8; 29];
        Arc::make_mut(&mut certs.pool_params).insert(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::ZERO,
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin_numerator: 0,
                margin_denominator: 1,
                reward_account: reward_addr.clone(),
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );
        if let Some(deposit) = stored {
            certs.pool_deposits.insert(pool_id, deposit);
        }
        certs.pending_retirements.insert(pool_id, EpochNo(6));
        let op_key = reward_account_to_hash(&reward_addr);
        certs.reward_accounts.insert(op_key, Lovelace(0));
        rules
            .process_epoch_transition(
                EpochNo(6),
                &ctx,
                &mut utxo,
                &mut certs,
                &mut gov,
                &mut epochs,
                &mut consensus,
            )
            .unwrap();
        *certs.reward_accounts.get(&op_key).unwrap()
    }

    /// POOLREAP refunds the deposit STORED at registration, not the current
    /// `poolDeposit` (`PoolReap.hs`: `spsDeposit sps`).
    #[test]
    fn test_shelley_pool_reap_refunds_the_stored_deposit_not_the_current_one() {
        assert_eq!(
            shelley_retire_with_stored_deposit(Some(123_000_000)),
            Lovelace(123_000_000)
        );
        assert_eq!(shelley_retire_with_stored_deposit(Some(0)), Lovelace(0));
    }

    /// A retiring pool with no stored deposit is corrupt state: fail closed
    /// instead of crediting the current `poolDeposit`.
    #[test]
    #[should_panic(expected = "holds no stored deposit")]
    fn test_shelley_pool_reap_without_a_stored_deposit_fails_closed() {
        shelley_retire_with_stored_deposit(None);
    }

    /// Evolve nonce with VRF output updates evolving_nonce, lab_nonce, block count.
    #[test]
    fn test_evolve_nonce_with_vrf_output() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let mut consensus = make_consensus_sub();

        let mut header = make_block_header(Hash32::from_bytes([0x01; 32]), vec![0x99; 32]);
        header.nonce_vrf_output = vec![0x42; 32];

        rules.evolve_nonce(&header, &ctx, &mut consensus);

        assert_ne!(consensus.evolving_nonce, Hash32::ZERO);
        assert_eq!(consensus.lab_nonce, header.prev_hash);
        assert_eq!(consensus.epoch_block_count, 1);
    }

    /// Required witnesses include spending input key hashes.
    #[test]
    fn test_required_witnesses_spending_inputs() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);

        let key_hash = Hash28::from_bytes([0x42; 28]);
        let addr = make_enterprise_address(key_hash);
        let input = make_input(0xAA, 0);
        let utxo = make_utxo_sub(vec![(input.clone(), make_output(addr, 5_000_000))]);
        let certs = make_cert_sub();
        let gov = make_gov_sub();

        let tx = make_tx(0xBB, vec![input], vec![], 0);
        let witnesses = rules.required_witnesses(&tx, &ctx, &utxo, &certs, &gov);
        assert!(witnesses.contains(&key_hash));
    }

    /// Required witnesses include withdrawal key hashes.
    #[test]
    fn test_required_witnesses_withdrawals() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let utxo = make_utxo_sub(vec![]);
        let certs = make_cert_sub();
        let gov = make_gov_sub();

        let key_hash = Hash28::from_bytes([0x55; 28]);
        let mut reward_account = vec![0xe0]; // key-based
        reward_account.extend_from_slice(key_hash.as_bytes());

        let mut tx = make_tx(0x01, vec![], vec![], 0);
        tx.body
            .withdrawals
            .insert(reward_account, Lovelace(1_000_000));

        let witnesses = rules.required_witnesses(&tx, &ctx, &utxo, &certs, &gov);
        assert!(witnesses.contains(&key_hash));
    }

    /// Required witnesses include certificate key hashes.
    #[test]
    fn test_required_witnesses_certificates() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let utxo = make_utxo_sub(vec![]);
        let certs = make_cert_sub();
        let gov = make_gov_sub();

        let key_hash = Hash28::from_bytes([0x77; 28]);
        let mut tx = make_tx(0x01, vec![], vec![], 0);
        tx.body.certificates = vec![Certificate::StakeDelegation {
            credential: Credential::VerificationKey(key_hash),
            pool_hash: Hash28::from_bytes([0x88; 28]),
        }];

        let witnesses = rules.required_witnesses(&tx, &ctx, &utxo, &certs, &gov);
        assert!(witnesses.contains(&key_hash));
    }

    /// Script-based withdrawal should NOT be in required witnesses (needs script witness instead).
    #[test]
    fn test_required_witnesses_script_withdrawal_excluded() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let utxo = make_utxo_sub(vec![]);
        let certs = make_cert_sub();
        let gov = make_gov_sub();

        let key_hash = Hash28::from_bytes([0x55; 28]);
        let mut reward_account = vec![0xf0]; // script-based (bit 4 set)
        reward_account.extend_from_slice(key_hash.as_bytes());

        let mut tx = make_tx(0x01, vec![], vec![], 0);
        tx.body
            .withdrawals
            .insert(reward_account, Lovelace(1_000_000));

        let witnesses = rules.required_witnesses(&tx, &ctx, &utxo, &certs, &gov);
        // Script-based withdrawal should NOT produce a VKey witness requirement.
        assert!(!witnesses.contains(&key_hash));
    }

    /// Epoch transition flushes pending treasury donations.
    #[test]
    fn test_process_epoch_transition_flushes_donations() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();

        utxo.pending_donations = dugite_primitives::value::Pot(5_000_000);
        epochs.treasury = Lovelace(100_000_000);

        let result = rules.process_epoch_transition(
            EpochNo(6),
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
            &mut consensus,
        );
        assert!(result.is_ok());
        assert_eq!(utxo.pending_donations.0, 0);
        assert_eq!(epochs.treasury.0, 105_000_000);
    }

    /// Issue #784: a pre-Conway PPUP quorum requires a quorum of genesis
    /// delegates to vote the byte-identical `PParamsUpdate` value. Counting
    /// *distinct proposers* across two different values and field-merging
    /// them (the pre-fix bug) is wrong — Haskell's `votedFuturePParams`
    /// enacts nothing when no single value reaches quorum, even if the
    /// union of proposers would.
    #[test]
    fn test_process_epoch_transition_ppup_split_vote_enacts_nothing() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params); // update_quorum = 5
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();

        let original_min_fee_a = epochs.protocol_params.min_fee_a;
        let original_max_body = epochs.protocol_params.max_block_body_size;

        // 3 genesis delegates vote for `ppu_a`, 2 vote for `ppu_b`. Union of
        // proposers is 5 (>= quorum), but neither value alone reaches 5.
        let ppu_a = dugite_primitives::transaction::ProtocolParamUpdate {
            min_fee_a: Some(55),
            ..Default::default()
        };
        let ppu_b = dugite_primitives::transaction::ProtocolParamUpdate {
            max_block_body_size: Some(65536),
            ..Default::default()
        };
        let mut proposals = Vec::new();
        for i in 0u8..3 {
            proposals.push((Hash32::from_bytes([i; 32]), ppu_a.clone()));
        }
        for i in 3u8..5 {
            proposals.push((Hash32::from_bytes([i; 32]), ppu_b.clone()));
        }
        epochs.pending_pp_updates.insert(EpochNo(5), proposals);

        let result = rules.process_epoch_transition(
            EpochNo(6),
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
            &mut consensus,
        );
        assert!(result.is_ok());

        // Neither value reached quorum: enact nothing. The old bug would
        // have field-merged `ppu_a` and `ppu_b` together and applied both.
        assert_eq!(epochs.protocol_params.min_fee_a, original_min_fee_a);
        assert_eq!(
            epochs.protocol_params.max_block_body_size,
            original_max_body
        );
        assert!(epochs.pending_pp_updates.is_empty());
    }

    #[test]
    fn test_shelley_epoch_transition_computes_rupd() {
        // Set up state with a GO snapshot containing one pool that produced blocks.
        // After epoch transition, reserves should decrease (indicating RUPD ran).
        //
        // #1072: a reward update is applied only when a pulser exists — i.e. a
        // block landed strictly after `epoch_first + 4k/f`. This test's premise
        // IS that one did, so it must say so; Haskell's `SNothing` arm would
        // otherwise (correctly) apply nothing. See the sibling test
        // `epoch_transition_applies_no_rupd_without_a_pulser`.
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let rules = ShelleyRules::new();

        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();
        epochs.rupd_pulser_started = true;

        let pool_id = Hash28::from_bytes([1u8; 28]);
        let owner_key = Hash28::from_bytes([2u8; 28]);
        let delegator_cred = Hash32::from_bytes([3u8; 32]);

        // Set up pool registration with pledge met via delegator stake.
        let pool_reg = PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::ZERO,
            pledge: Lovelace(1_000_000_000), // 1000 ADA pledge
            cost: Lovelace(340_000_000),     // 340 ADA cost
            margin_numerator: 1,
            margin_denominator: 100,
            reward_account: vec![],
            owners: vec![owner_key],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };

        // Register the pool and set up delegation.
        Arc::make_mut(&mut certs.pool_params).insert(pool_id, pool_reg.clone());
        certs.delegations.insert(delegator_cred, pool_id);

        // Register a reward account for the delegator.
        certs.reward_accounts.insert(delegator_cred, Lovelace(0));

        // Build a GO snapshot with the pool having stake.
        let mut pool_stake = HashMap::new();
        pool_stake.insert(pool_id, Lovelace(10_000_000_000_000)); // 10M ADA
        let mut stake_dist = HashMap::new();
        stake_dist.insert(delegator_cred, Lovelace(10_000_000_000_000));

        let go_snapshot = crate::state::StakeSnapshot {
            epoch: EpochNo(3),
            delegations: std::sync::Arc::new(
                certs
                    .delegations
                    .iter()
                    .map(|(k, v)| (*k, *v))
                    .collect::<std::collections::HashMap<_, _>>(),
            ),
            pool_stake,
            pool_params: Arc::clone(&certs.pool_params),
            stake_distribution: Arc::new(stake_dist),
            epoch_fees: dugite_primitives::value::Pot(500_000_000), // 500 ADA fees
            epoch_block_count: 100,
            epoch_blocks_by_pool: Arc::new(HashMap::new()),
            pool_num_delegators: Default::default(),
            pool_self_delegated_owners: Default::default(),
            leios_committee_size: 0,
            leios_max_key_age: 0,
            unusual: None,
            committee: Default::default(),
        };

        epochs.snapshots.go = Some(go_snapshot);
        epochs.snapshots.rupd_ready = true;

        // Pool produced blocks in previous epoch.
        let mut blocks_by_pool = HashMap::new();
        blocks_by_pool.insert(pool_id, 50);
        epochs.snapshots.bprev_blocks_by_pool = Arc::new(blocks_by_pool);
        epochs.snapshots.ss_fee = dugite_primitives::value::Pot(500_000_000);

        // Set reserves high enough for expansion.
        let initial_reserves = 10_000_000_000_000_000u64; // 10B ADA
        epochs.reserves = Lovelace(initial_reserves);
        let initial_treasury = epochs.treasury.0;

        // Set d < 0.8 so decentralisation allows pool rewards.
        epochs.prev_d = dugite_primitives::transaction::Rational {
            numerator: 1,
            denominator: 2,
        };

        let result = rules.process_epoch_transition(
            EpochNo(6),
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
            &mut consensus,
        );
        assert!(result.is_ok());

        // Reserves should have decreased (monetary expansion distributed).
        assert!(
            epochs.reserves.0 < initial_reserves,
            "Reserves should decrease after RUPD: was {}, now {}",
            initial_reserves,
            epochs.reserves.0
        );

        // Treasury should have increased (tau fraction of expansion).
        assert!(
            epochs.treasury.0 > initial_treasury,
            "Treasury should increase after RUPD: was {}, now {}",
            initial_treasury,
            epochs.treasury.0
        );
    }

    // -----------------------------------------------------------------------
    // returnRedeemAddrsToReserves tests (Shelley → Allegra transition)
    // -----------------------------------------------------------------------

    /// Build a minimal Byron address payload in the outer wire format
    /// (`array(2)[tag(24, bstr(inner)), crc32]`).
    ///
    /// `addr_type`: 0 = PubKey, 2 = Redeem (ATRedeem/AVVM); the decoder
    /// rejects every other tag (cardano-ledger `DecCBOR AddrType`).
    fn make_byron_payload(addr_type: u32) -> Vec<u8> {
        use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};
        ByronAddressPayload {
            addr_type: match addr_type {
                0 => ByronAddrType::PubKey,
                2 => ByronAddrType::Redeem,
                other => panic!("{other} is not a Byron address type"),
            },
            root: [0xABu8; 28],     // synthetic root
            attributes: vec![0xa0], // empty attributes (mainnet)
        }
        .to_wire_bytes()
    }

    fn make_byron_output(addr_type: u32, lovelace: u64) -> TransactionOutput {
        use dugite_primitives::address::ByronAddress;
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: make_byron_payload(addr_type),
            }),
            value: Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    fn make_redeem_input(tx_id: u8, index: u32) -> TransactionInput {
        use dugite_primitives::hash::Hash32;
        TransactionInput {
            transaction_id: Hash32::from_bytes([tx_id; 32]),
            index,
        }
    }

    /// Byron→Shelley reserves init recomputes `reserves = maxLovelaceSupply −
    /// sumCoinUTxO(liveByronUTxO)`, overwriting whatever reserves held before.
    #[test]
    fn epoch_transition_applies_no_rupd_without_a_pulser() {
        // Set up state with a GO snapshot containing one pool that produced blocks.
        // After epoch transition, reserves should decrease (indicating RUPD ran).
        //
        // #1072: a reward update is applied only when a pulser exists — i.e. a
        // block landed strictly after `epoch_first + 4k/f`. This test's premise
        // IS that one did, so it must say so; Haskell's `SNothing` arm would
        // otherwise (correctly) apply nothing. See the sibling test
        // `epoch_transition_applies_no_rupd_without_a_pulser`.
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_shelley_ctx(&params);
        let rules = ShelleyRules::new();

        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        let mut consensus = make_consensus_sub();
        // #1072: NO pulser — no block landed after `epoch_first + 4k/f`.
        epochs.rupd_pulser_started = false;

        // F1: the fee pot MUST be non-zero and `ss_fee` non-zero, or the drain
        // is invisible — `saturating_sub` on a zero pot masks it, which is why
        // the sibling test could not have caught the ungated drain.
        utxo.epoch_fees = dugite_primitives::value::Pot(7_777_777);
        epochs.snapshots.ss_fee = dugite_primitives::value::Pot(5_555_555);

        let pool_id = Hash28::from_bytes([1u8; 28]);
        let owner_key = Hash28::from_bytes([2u8; 28]);
        let delegator_cred = Hash32::from_bytes([3u8; 32]);

        // Set up pool registration with pledge met via delegator stake.
        let pool_reg = PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::ZERO,
            pledge: Lovelace(1_000_000_000), // 1000 ADA pledge
            cost: Lovelace(340_000_000),     // 340 ADA cost
            margin_numerator: 1,
            margin_denominator: 100,
            reward_account: vec![],
            owners: vec![owner_key],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };

        // Register the pool and set up delegation.
        Arc::make_mut(&mut certs.pool_params).insert(pool_id, pool_reg.clone());
        certs.delegations.insert(delegator_cred, pool_id);

        // Register a reward account for the delegator.
        certs.reward_accounts.insert(delegator_cred, Lovelace(0));

        // Build a GO snapshot with the pool having stake.
        let mut pool_stake = HashMap::new();
        pool_stake.insert(pool_id, Lovelace(10_000_000_000_000)); // 10M ADA
        let mut stake_dist = HashMap::new();
        stake_dist.insert(delegator_cred, Lovelace(10_000_000_000_000));

        let go_snapshot = crate::state::StakeSnapshot {
            epoch: EpochNo(3),
            delegations: std::sync::Arc::new(
                certs
                    .delegations
                    .iter()
                    .map(|(k, v)| (*k, *v))
                    .collect::<std::collections::HashMap<_, _>>(),
            ),
            pool_stake,
            pool_params: Arc::clone(&certs.pool_params),
            stake_distribution: Arc::new(stake_dist),
            epoch_fees: dugite_primitives::value::Pot(500_000_000), // 500 ADA fees
            epoch_block_count: 100,
            epoch_blocks_by_pool: Arc::new(HashMap::new()),
            pool_num_delegators: Default::default(),
            pool_self_delegated_owners: Default::default(),
            leios_committee_size: 0,
            leios_max_key_age: 0,
            unusual: None,
            committee: Default::default(),
        };

        epochs.snapshots.go = Some(go_snapshot);
        epochs.snapshots.rupd_ready = true;

        // Pool produced blocks in previous epoch.
        let mut blocks_by_pool = HashMap::new();
        blocks_by_pool.insert(pool_id, 50);
        epochs.snapshots.bprev_blocks_by_pool = Arc::new(blocks_by_pool);
        epochs.snapshots.ss_fee = dugite_primitives::value::Pot(500_000_000);

        // Set reserves high enough for expansion.
        let initial_reserves = 10_000_000_000_000_000u64; // 10B ADA
        epochs.reserves = Lovelace(initial_reserves);
        let initial_treasury = epochs.treasury.0;

        // Set d < 0.8 so decentralisation allows pool rewards.
        epochs.prev_d = dugite_primitives::transaction::Rational {
            numerator: 1,
            denominator: 2,
        };

        let result = rules.process_epoch_transition(
            EpochNo(6),
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
            &mut consensus,
        );
        assert!(result.is_ok());

        // Haskell `NewEpoch.hs:162`: `SNothing -> pure es`. With no pulser the
        // boundary applies NOTHING — no deltaR, no deltaT, no rewards, no fee
        // drain. dugite applied a full update unconditionally before #1072,
        // which diverges permanently the first time a chain goes quiet across
        // its `4k/f` mark (an 80-slot window on the devnet, shorter than the
        // chaos suite's outage).
        //
        // Disarming the fix — dropping `&& epochs.rupd_pulser_started` from the
        // boundary guard — turns this red on the reserves assertion.
        assert_eq!(
            epochs.reserves.0, initial_reserves,
            "reserves must not move when no RUPD pulser exists (#1072)"
        );
        assert_eq!(
            epochs.treasury.0, initial_treasury,
            "treasury must not move when no RUPD pulser exists (#1072)"
        );
        // `deltaF` is a FIELD of RewardUpdate (PulsingReward.hs:276), applied
        // only by `updateRewards`. On the SNothing arm Haskell leaves
        // `utxosFees` alone and SNAP captures the FULL pot into the next
        // `ssFee`. Draining it anyway destroys lovelace outright — it leaves
        // the fee pot without entering any other pot — and shorts the next
        // reward update by the same amount.
        assert_eq!(
            utxo.epoch_fees.0, 7_777_777,
            "epoch_fees must not be drained when no RUPD pulser exists (#1072 F1)"
        );
    }

    #[test]
    fn recompute_initial_reserves_subtracts_full_utxo_sum() {
        let max = 45_000_000_000_000_000u64;
        let mut utxo = make_utxo_sub(vec![
            (
                make_redeem_input(0x01, 0),
                make_byron_output(2, 31_000_000_000_000_000),
            ),
            (
                make_redeem_input(0x02, 0),
                make_byron_output(0, 112_484_745_000_000),
            ),
        ]);
        let mut epochs = make_epoch_sub();
        epochs.reserves = Lovelace(7); // arbitrary stale value — must be overwritten
        recompute_shelley_initial_reserves(&mut utxo, &mut epochs, max);
        assert_eq!(
            epochs.reserves.0,
            max - 31_112_484_745_000_000,
            "reserves must be maxLovelaceSupply minus the summed live Byron UTxO"
        );
    }

    /// Defense-in-depth tripwire: a live Byron UTxO sum that EXCEEDS
    /// maxLovelaceSupply is impossible on a correct chain and signals a corrupt
    /// UTxO set (e.g. a from-genesis replay layered on a stale on-disk store).
    /// The recompute must abort loudly rather than clamp reserves to 0 — the
    /// latter silently corrupts the ledger and later surfaces as a cryptic MIR
    /// reserves-debit underflow.
    #[test]
    #[should_panic(expected = "exceeds maxLovelaceSupply")]
    fn recompute_initial_reserves_tripwire_on_inflated_utxo() {
        let max = 45_000_000_000_000_000u64;
        // Two 40M-ADA-equivalent entries sum to ~62.98B-style inflation > max.
        let mut utxo = make_utxo_sub(vec![
            (
                make_redeem_input(0x01, 0),
                make_byron_output(0, 40_000_000_000_000_000),
            ),
            (
                make_redeem_input(0x02, 0),
                make_byron_output(0, 40_000_000_000_000_000),
            ),
        ]);
        let mut epochs = make_epoch_sub();
        recompute_shelley_initial_reserves(&mut utxo, &mut epochs, max);
    }

    /// #798: the Byron→Shelley translation drops zero-value TxOuts
    /// (`translateUTxOByronToShelley` guard `coinTxOutL /= zero`). A zero-value
    /// entry must be removed from the live UTxO set; a non-zero entry must remain.
    #[test]
    fn byron_to_shelley_drops_zero_value_txouts_798() {
        let zero_in = make_redeem_input(0x0a, 0);
        let live_in = make_redeem_input(0x0b, 0);
        let mut utxo = make_utxo_sub(vec![
            (zero_in.clone(), make_byron_output(0, 0)), // zero-value — must be dropped
            (live_in.clone(), make_byron_output(0, 5_000_000)), // must survive
        ]);
        drop_zero_value_byron_txouts(&mut utxo, true);
        assert!(
            utxo.utxo_set.lookup(&zero_in).is_none(),
            "zero-value Byron TxOut must be purged at the Byron->Shelley boundary (#798)"
        );
        assert!(
            utxo.utxo_set.lookup(&live_in).is_some(),
            "non-zero Byron TxOut must survive the purge"
        );
    }

    /// The translations a chain skips at its start run on the genesis UTxO, per
    /// start era (`injectInitialExtLedgerState` runs every hard fork scheduled
    /// for the first slot): none in Byron, the zero-value filter from Shelley
    /// on, the AVVM return from Allegra on. Nothing goes into a block's diff
    /// and no reward update waits for the AVVM coin.
    #[test]
    fn the_genesis_utxo_is_translated_to_the_start_era() {
        let zero_in = make_redeem_input(0x0a, 0);
        let redeem_in = make_redeem_input(0x0b, 0);
        let plain_in = make_redeem_input(0x0c, 0);
        let (redeem_coin, plain_coin, reserves) = (7_000_000u64, 5_000_000u64, 1_000_000_000u64);
        for start_era in [
            Era::Byron,
            Era::Shelley,
            Era::Allegra,
            Era::Mary,
            Era::Alonzo,
            Era::Babbage,
            Era::Conway,
            Era::Dijkstra,
        ] {
            let mut utxo = make_utxo_sub(vec![
                (zero_in.clone(), make_byron_output(0, 0)),
                (redeem_in.clone(), make_byron_output(2, redeem_coin)),
                (plain_in.clone(), make_byron_output(0, plain_coin)),
            ]);
            let mut epochs = make_epoch_sub();
            epochs.reserves = Lovelace(reserves);

            translate_genesis_utxo_to_start_era(&mut utxo, &mut epochs, start_era);

            let has = |input: &TransactionInput| utxo.utxo_set.lookup(input).is_some();
            let shelley_based = start_era != Era::Byron;
            let past_shelley = shelley_based && start_era != Era::Shelley;
            assert_eq!(has(&zero_in), !shelley_based, "zero output, {start_era:?}");
            assert_eq!(has(&redeem_in), !past_shelley, "AVVM output, {start_era:?}");
            assert!(has(&plain_in), "plain output, {start_era:?}");
            let returned = if past_shelley { redeem_coin } else { 0 };
            assert_eq!(
                epochs.reserves,
                Lovelace(reserves + returned),
                "{start_era:?}"
            );
            assert_eq!(epochs.pending_avvm_return, 0, "{start_era:?}");
            let diff = &utxo.diff_seq.era_transition_diff;
            assert!(
                diff.inserts.is_empty() && diff.deletes.is_empty(),
                "no block diff at the start, {start_era:?}"
            );
        }
    }

    /// At the block that changes the era the same removals ARE recorded in the
    /// block's diff, and the AVVM coin waits for the boundary's reward update.
    #[test]
    fn the_translations_at_a_block_are_recorded_in_its_diff() {
        let zero_in = make_redeem_input(0x0a, 0);
        let redeem_in = make_redeem_input(0x0b, 0);
        let mut utxo = make_utxo_sub(vec![
            (zero_in.clone(), make_byron_output(0, 0)),
            (redeem_in.clone(), make_byron_output(2, 7_000_000)),
        ]);
        let mut epochs = make_epoch_sub();
        drop_zero_value_byron_txouts(&mut utxo, true);
        return_redeem_addrs_to_reserves(&mut utxo, &mut epochs, true);
        let deleted: Vec<_> = utxo
            .diff_seq
            .era_transition_diff
            .deletes
            .iter()
            .map(|(input, _)| input.clone())
            .collect();
        assert_eq!(deleted, vec![zero_in, redeem_in]);
        assert_eq!(epochs.pending_avvm_return, 7_000_000);
    }

    /// Reserves are identical whether or not zero-value entries are purged (they
    /// contribute 0 to sumCoinUTxO), so the #798 filter must not perturb the
    /// reserves recomputation — only UTxO-set membership.
    #[test]
    fn byron_to_shelley_zero_purge_does_not_change_reserves_798() {
        let max = 45_000_000_000_000_000u64;
        let mut utxo = make_utxo_sub(vec![
            (make_redeem_input(0x01, 0), make_byron_output(0, 10_000_000)),
            (make_redeem_input(0x02, 0), make_byron_output(0, 0)),
        ]);
        let mut epochs = make_epoch_sub();
        drop_zero_value_byron_txouts(&mut utxo, true);
        recompute_shelley_initial_reserves(&mut utxo, &mut epochs, max);
        assert_eq!(
            epochs.reserves.0,
            max - 10_000_000,
            "reserves must equal maxLovelaceSupply minus the non-zero UTxO sum"
        );
    }

    /// Shelley → Allegra transition purges AVVM (redeem) UTxOs from the UTxO
    /// set and credits their coin to reserves.
    ///
    /// Haskell: `Cardano.Ledger.Allegra.Translation.returnRedeemAddrsToReserves`
    #[test]
    fn test_shelley_to_allegra_purges_redeem_utxos_and_credits_reserves() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut ctx = make_shelley_ctx(&params);
        ctx.era = Era::Allegra;

        // UTxO set:
        //   - 2 × redeem (AVVM, addr_type=2), 100 ADA each
        //   - 1 × PubKey (addr_type=0), 500 ADA  — must survive
        let redeem_1 = (
            make_redeem_input(0x01, 0),
            make_byron_output(2, 100_000_000),
        );
        let redeem_2 = (
            make_redeem_input(0x02, 0),
            make_byron_output(2, 100_000_000),
        );
        let pubkey = (
            make_redeem_input(0x03, 0),
            make_byron_output(0, 500_000_000),
        );
        let mut utxo = make_utxo_sub(vec![redeem_1.clone(), redeem_2.clone(), pubkey.clone()]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        epochs.reserves = Lovelace(1_000_000_000_000); // 1M ADA baseline
        let mut consensus = make_consensus_sub();

        let result = rules.on_era_transition(
            Era::Shelley,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok(), "on_era_transition must not error");

        // Only the PubKey UTxO survives.
        assert_eq!(
            utxo.utxo_set.len(),
            1,
            "only the non-redeem UTxO should remain"
        );
        assert!(
            utxo.utxo_set.lookup(&pubkey.0).is_some(),
            "PubKey UTxO must survive"
        );
        assert!(
            utxo.utxo_set.lookup(&redeem_1.0).is_none(),
            "redeem UTxO 1 must be purged"
        );
        assert!(
            utxo.utxo_set.lookup(&redeem_2.0).is_none(),
            "redeem UTxO 2 must be purged"
        );

        // Reserves: 1_000_000_000_000 + 200_000_000 (two × 100 ADA).
        assert_eq!(
            epochs.reserves.0, 1_000_200_000_000,
            "reserves must be credited with sumCoinUTxO of redeem entries"
        );
    }

    /// Non-redeem Byron addresses (PubKey addr_type=0, Script addr_type=1) are
    /// NOT purged by returnRedeemAddrsToReserves.
    #[test]
    fn test_shelley_to_allegra_preserves_non_redeem_byron_utxos() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut ctx = make_shelley_ctx(&params);
        ctx.era = Era::Allegra;

        let pubkey_utxo = (make_redeem_input(0x10, 0), make_byron_output(0, 50_000_000));
        // (The old script type 1 no longer decodes: cardano-ledger's `AddrType` has
        // only PubKey and Redeem.)
        let script_utxo = (make_redeem_input(0x11, 0), make_byron_output(0, 75_000_000));
        let mut utxo = make_utxo_sub(vec![pubkey_utxo.clone(), script_utxo.clone()]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        epochs.reserves = Lovelace(0);
        let mut consensus = make_consensus_sub();

        let result = rules.on_era_transition(
            Era::Shelley,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());

        // All entries survive — none are redeem type.
        assert_eq!(utxo.utxo_set.len(), 2);
        assert_eq!(
            epochs.reserves.0, 0,
            "reserves unchanged when no redeem UTxOs present"
        );
    }

    /// When the UTxO set is empty the transition is a no-op.
    #[test]
    fn test_shelley_to_allegra_empty_utxo_is_noop() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut ctx = make_shelley_ctx(&params);
        ctx.era = Era::Allegra;

        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        epochs.reserves = Lovelace(42_000_000_000_000);
        let mut consensus = make_consensus_sub();

        let result = rules.on_era_transition(
            Era::Shelley,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());
        assert_eq!(utxo.utxo_set.len(), 0);
        assert_eq!(epochs.reserves.0, 42_000_000_000_000, "reserves unchanged");
    }

    /// Allegra → Mary transition must NOT invoke returnRedeemAddrsToReserves.
    /// (This is a guard: the purge only fires at Shelley→Allegra.)
    #[test]
    fn test_allegra_to_mary_does_not_purge_redeem_utxos() {
        let rules = ShelleyRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut ctx = make_shelley_ctx(&params);
        ctx.era = Era::Mary;

        let redeem = (
            make_redeem_input(0x20, 0),
            make_byron_output(2, 100_000_000),
        );
        let mut utxo = make_utxo_sub(vec![redeem.clone()]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();
        epochs.reserves = Lovelace(0);
        let mut consensus = make_consensus_sub();

        let result = rules.on_era_transition(
            Era::Allegra,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());

        // Redeem UTxO must still be present — purge only happens at Shelley→Allegra.
        assert_eq!(
            utxo.utxo_set.len(),
            1,
            "Allegra→Mary must NOT purge redeem UTxOs"
        );
        assert_eq!(epochs.reserves.0, 0, "reserves must be unchanged");
    }
}
