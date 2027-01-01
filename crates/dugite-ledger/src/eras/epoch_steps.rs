//! The steps of the epoch boundary that Conway and Dijkstra share.
//!
//! Both eras do the same things at a boundary but in another order, and each has steps of its own
//! (cardano-ledger 12.0.1 `Conway/Rules/Epoch.hs` and `Dijkstra/Rules/Epoch.hs`). What is here is
//! what does not differ; the order is the era's.

use std::collections::HashMap;
use std::sync::Arc;

use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::Rational;
use dugite_primitives::value::Lovelace;
use tracing::{debug, info};

use super::common;
use super::RuleContext;
use crate::state::governance::{
    expire_committee_members, prune_committee_state, ratify_at_boundary, update_dormant_epochs,
    update_drep_activity,
};
use crate::state::substates::*;
use crate::state::{apply_reserves_delta, StakeSnapshot, UnusualStake};

/// What the closing epoch leaves for the end of the boundary, taken before anything changes:
/// `prevPParams` of the new epoch is `curPParams` as it is before the enactment.
pub(super) struct ClosedEpoch {
    params: dugite_primitives::protocol_params::ProtocolParameters,
}

impl ClosedEpoch {
    pub(super) fn of(epochs: &EpochSubState) -> Self {
        ClosedEpoch {
            params: epochs.protocol_params.clone(),
        }
    }

    /// The protocol version in force before the boundary.
    pub(super) fn protocol_version(&self) -> (u64, u64) {
        (
            self.params.protocol_version_major,
            self.params.protocol_version_minor,
        )
    }

    /// The last step: `prevPParams`, and the block counts of the new epoch at zero.
    ///
    /// `utxo.epoch_fees` is not reset. The reward update took `ssFee` off it, and the rest
    /// carries over as `utxosFees` does (#670).
    pub(super) fn finish(self, epochs: &mut EpochSubState, consensus: &mut ConsensusSubState) {
        // `d` is 0 since Babbage: the parameters have no `ppDG` any more.
        epochs.prev_d = Rational {
            numerator: 0,
            denominator: 1,
        };
        epochs.prev_protocol_version_major = self.params.protocol_version_major;
        epochs.prev_protocol_params = self.params;
        Arc::make_mut(&mut consensus.epoch_blocks_by_pool).clear();
        consensus.epoch_block_count = 0;
    }
}

/// `treasury += utxosDonation`. Haskell adds the donations at the end of the enactment step; no
/// step before reads the treasury, so where it happens in the boundary makes no difference.
pub(super) fn flush_donations(
    new_epoch: EpochNo,
    utxo: &mut UtxoSubState,
    epochs: &mut EpochSubState,
) {
    // Flush pending treasury donations BEFORE snapshot.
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
}

/// NEWEPOCH's first step: the reward update of the closed epoch, if there is one
/// (`updateRewards` in `Conway/Rules/NewEpoch.hs`), fees included.
pub(super) fn apply_reward_update(
    new_epoch: EpochNo,
    ctx: &RuleContext,
    utxo: &mut UtxoSubState,
    certs: &mut CertSubState,
    epochs: &mut EpochSubState,
) {
    // Apply pending reward update (backward compat for old snapshots).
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
                    credit(certs, *cred_hash, *reward);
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
        // `epoch_state_debug::maybe_dump`).  Mirrors the Shelley path.
        epochs.last_applied_rupd = Some(rupd);
    } else {
        // Clear any stale entry from a previous boundary so dumpers do
        // not double-report.
        epochs.last_applied_rupd = None;
    }

    // Compute and apply RUPD using GO snapshot + bprev + ss_fee.
    // Same logic as Shelley/Babbage — monetary expansion and per-pool reward
    // distribution using the GO snapshot captured two epochs ago.
    //
    // Issue #438: fire RUPD unconditionally at every boundary, even at
    // boundary 0→1 when GO/bprev/ss_fee are still empty.  Haskell's
    // `startStep` runs mid-epoch starting in epoch 0 and produces a
    // `RewardUpdate` with `ssFee = 0` (from `emptySnapShots`); that
    // update is applied at boundary 0→1, draining the genesis monetary
    // expansion's tau cut from reserves to treasury (~9M ADA on
    // preview).  Previously gating on `rupd_ready` left dugite with
    // that 9M ADA in reserves instead of treasury, compounding into
    // +4.887M ADA reserves excess by preview epoch 1269 and a
    // +25K-lovelace per-pool reward overshoot at every subsequent
    // boundary.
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
    if epochs.rupd_pulser_started {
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
        let mut rupd = crate::compute_reward_update(
            rupd_pp,
            &epochs.prev_d,
            epochs.prev_protocol_version_major,
            go_ref,
            &epochs.snapshots.bprev_blocks_by_pool,
            epochs.snapshots.ss_fee,
            epochs.reserves,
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
        // set at runtime.  Only fires when GO is non-empty (the
        // diagnostic only makes sense when there are pools to inspect).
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

        // Distribute rewards to registered accounts; unregistered -> treasury
        for (cred_hash, reward) in &rupd.rewards {
            if reward.0 > 0 {
                if certs.reward_accounts.contains_key(cred_hash) {
                    credit(certs, *cred_hash, *reward);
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
        // `esNonMyopic`. It is a wholesale replacement, not a merge — the
        // decay-and-combine already happened in `updateNonMyopic`.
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
    // RUPD just consumed. Mirrors Haskell `applyRUpd`'s
    // `utxosFees -= ssFee` semantics so `utxosFees` is a multi-epoch
    // running total. See `shelley.rs` for the full rationale; the
    // reset to zero at the end of this function is removed below.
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
}

/// The rotation of the SNAP rule: go <- set <- mark <- the stake of now.
pub(super) fn rotate_snapshots(
    new_epoch: EpochNo,
    utxo: &UtxoSubState,
    certs: &CertSubState,
    epochs: &mut EpochSubState,
    consensus: &ConsensusSubState,
) {
    // `nesBprev` = `nesBcur` of the epoch that ends.
    let bprev_block_count = consensus.epoch_block_count;
    let bprev_blocks_by_pool = Arc::clone(&consensus.epoch_blocks_by_pool);

    // Rotate snapshots: go <- set <- mark, capture fees.
    //
    // SNAP captures `ssFee` from the post-applyRUpd `utxosFees`, which
    // is `epoch_fees` after the drain above.
    let captured_fees = utxo.epoch_fees;
    epochs.snapshots.go = epochs.snapshots.set.take();
    epochs.snapshots.set = epochs.snapshots.mark.take();
    epochs.snapshots.ss_fee = captured_fees;
    epochs.snapshots.bprev_block_count = bprev_block_count;
    epochs.snapshots.bprev_blocks_by_pool = Arc::clone(&bprev_blocks_by_pool);
    epochs.snapshots.rupd_ready = true;

    // The stake of each account that delegates: that of its outputs and its balance, as `Word64`s
    // (`resolveActiveInstantStakeCredentials`, cardano-ledger-core 12.0.1 `State/Stake.hs`
    // L220-246). Pointer addresses have none since Conway.
    //
    // A pool whose delegators have no stake has an entry of 0.
    let mut pool_stake: HashMap<Hash28, Lovelace> = HashMap::with_capacity(certs.pool_params.len());
    let mut snapshot_stake: HashMap<Hash32, Lovelace> =
        HashMap::with_capacity(certs.delegations.len());
    let mut total_active_stake = 0u128;
    for (account, pool) in certs.delegations.iter() {
        let of_outputs = certs.stake_distribution.stake_map.get(account);
        let balance = certs.reward_accounts.get(account);
        let stake = of_outputs
            .map_or(0, |stake| stake.0)
            .wrapping_add(balance.map_or(0, |balance| balance.0));
        let of_pool = pool_stake.entry(*pool).or_insert(Lovelace(0));
        of_pool.0 = of_pool.0.wrapping_add(stake);
        if stake > 0 {
            snapshot_stake.insert(*account, Lovelace(stake));
            total_active_stake += u128::from(stake);
        }
    }
    count_unusual_delegators(certs, &snapshot_stake, &mut pool_stake);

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
    // A pool that lists nobody is in no `PoolDistr`.
    for (pool, _) in &certs.unusual.not_listed {
        if !pool_num_delegators.contains_key(pool) {
            pool_stake.remove(pool);
        }
    }
    let sum_of_pools: u128 = pool_stake.values().map(|stake| u128::from(stake.0)).sum();
    let is_unusual = certs.unusual.has_other_delegators() || sum_of_pools != total_active_stake;
    epochs.snapshots.mark = Some(StakeSnapshot {
        unusual: is_unusual.then_some(UnusualStake { total_active_stake }),
        pool_num_delegators,
        pool_self_delegated_owners,
        epoch: new_epoch,
        delegations: mark_delegations,
        pool_stake,
        pool_params: Arc::clone(&certs.pool_params),
        stake_distribution: Arc::new(snapshot_stake),
        epoch_fees: utxo.epoch_fees,
        epoch_block_count: bprev_block_count,
        epoch_blocks_by_pool: bprev_blocks_by_pool,
        leios_committee_size: 0,
        leios_max_key_age: 0,
        committee: Default::default(),
    });
}

/// `addToBalanceAccounts` (`State/Account.hs` L132-149), for an account that is there.
pub(super) fn credit(certs: &mut CertSubState, account: Hash32, coin: Lovelace) {
    if let Some(balance) = certs.reward_accounts.get_mut(&account) {
        *balance = balance.wrapping_add(coin);
    }
}

/// The stake of a pool is that of the accounts that it lists (`mkStakePoolSnapShot`,
/// `State/SnapShots.hs` L214-261). `pool_stake` has that of those that delegate to it.
fn count_unusual_delegators(
    certs: &CertSubState,
    snapshot_stake: &HashMap<Hash32, Lovelace>,
    pool_stake: &mut HashMap<Hash28, Lovelace>,
) {
    let stake_of = |account| snapshot_stake.get(account).map_or(0, |stake| stake.0);
    for (pool, account) in &certs.unusual.not_listed {
        if let Some(stake) = pool_stake.get_mut(pool) {
            stake.0 = stake.0.wrapping_sub(stake_of(account));
        }
    }
    for (pool, account) in &certs.unusual.listed {
        let stake = pool_stake.entry(*pool).or_insert(Lovelace(0));
        stake.0 = stake.0.wrapping_add(stake_of(account));
    }
}

/// Removes the pools that retire: deposits go back to the registered reward accounts or else to
/// the treasury, delegations to the pools end.
pub(super) fn remove_retired_pools(
    new_epoch: EpochNo,
    retiring_pools: &[Hash28],
    certs: &mut CertSubState,
    epochs: &mut EpochSubState,
) {
    if !retiring_pools.is_empty() {
        for pool_id in retiring_pools {
            certs.pending_retirements.remove(pool_id);
        }
        let registered: Vec<Hash28> = retiring_pools
            .iter()
            .filter(|pool| certs.pool_params.contains_key(pool))
            .copied()
            .collect();
        certs.end_delegations_to(&registered);
        for pool_id in retiring_pools {
            if let Some(pool_reg) = Arc::make_mut(&mut certs.pool_params).remove(pool_id) {
                let pool_deposit = Lovelace(certs.take_pool_deposit(pool_id));
                let op_key = common::reward_account_to_hash(&pool_reg.reward_account);
                if certs.reward_accounts.contains_key(&op_key) {
                    credit(certs, op_key, pool_deposit);
                } else {
                    epochs.treasury.0 = epochs
                        .treasury
                        .0
                        .checked_add(pool_deposit.0)
                        .expect("treasury overflow on pool deposit refund");
                }
                debug!(
                    "Pool retired at epoch {}: {} (deposit {} refunded)",
                    new_epoch.0,
                    pool_id.to_hex(),
                    pool_deposit.0
                );
            }
        }
    }
}

/// Ratification result, enactment, and what follows from it in the governance state
/// (`applyRatifyState`'s part of both EPOCH rules).
///
/// `ratify_at_boundary` gets the epoch that ends, `reCurrentEpoch` of the DRep pulser. An action
/// whose last epoch that is can still be ratified, and expires only when it is not.
pub(super) fn enact_ratified(
    ctx: &RuleContext,
    new_epoch: EpochNo,
    certs: &mut CertSubState,
    gov: &mut GovSubState,
    epochs: &mut EpochSubState,
) {
    ratify_at_boundary(ctx.current_epoch, new_epoch, epochs, certs, gov);
    update_dormant_epochs(new_epoch, epochs, gov);
    expire_committee_members(new_epoch, gov);
    // `updateCommitteeState`: the hot keys and resignations of who is no longer a member go, all
    // of them after a motion of no confidence.
    prune_committee_state(gov);
    update_drep_activity(new_epoch, epochs, gov);
}

/// `utxosDeposited` = `totalObligation`, here only its share of the stake keys.
pub(super) fn recalculate_total_obligation(
    new_epoch: EpochNo,
    certs: &mut CertSubState,
    gov: &GovSubState,
) {
    let obl_stake: u64 = certs.stake_key_deposits.values().sum();
    let obl_pool: u64 = certs.pool_deposits.values().sum();
    let dreps = gov.governance.dreps.values();
    let obl_drep: u128 = dreps.map(|d| u128::from(d.deposit.0)).sum();
    let proposals = gov.governance.proposals.values();
    let obl_proposal: u128 = proposals.map(|p| u128::from(p.procedure.deposit.0)).sum();
    certs.total_stake_key_deposits = obl_stake;
    certs.unusual.deposits = 0;
    debug!(
        epoch = new_epoch.0,
        obl_stake, obl_pool, obl_drep, obl_proposal, "totalObligation recalculated"
    );
}

/// The epoch nonce, which is the consensus protocol's (`tickChainDepState`).
pub(super) fn rotate_nonces(ctx: &RuleContext, consensus: &mut ConsensusSubState) {
    // Compute the new epoch nonce.
    //
    // Conway is a **Praos** era, so `tickChainDepState` folds TWO terms and
    // never `extraEntropy`:
    //   praosStateEpochNonce = candidateNonce ⭒ lastEpochBlockNonce
    //
    // #1015: this was a hand-inlined re-implementation of
    // `combine_nonce`'s body — correct, but a third copy of the concept.
    // Now it shares the one `compute_epoch_boundary_nonce` with Shelley and
    // Babbage, so the TPraos/Praos split lives in exactly one place. That
    // duplication WAS the mechanism by which Babbage kept folding a third
    // term: Conway had the right formula, and its sibling reused the wrong
    // era's code wholesale instead.
    let candidate = consensus.candidate_nonce;
    let prev_hash_nonce = consensus.last_epoch_block_nonce;
    // `praosStatePreviousEpochNonce` (ouroboros-consensus 11.2.4 `Protocol/Praos.hs` L464-465).
    consensus.previous_epoch_nonce = consensus.epoch_nonce;
    consensus.epoch_nonce = common::compute_epoch_boundary_nonce(
        common::EpochNonceMode::for_era(ctx.era),
        candidate,
        prev_hash_nonce,
        consensus.extra_entropy,
    );

    // Update prevHashNonce to current labNonce for NEXT epoch.
    consensus.last_epoch_block_nonce = consensus.lab_nonce;
}
