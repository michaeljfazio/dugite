//! `nesRu`, the reward update of the running epoch, of an imported cardano-node snapshot.

use super::non_myopic::{Likelihood, NonMyopic};
use super::reward_pulser::{RewardEntry, RewardFold};
use super::rewards::{compute_reward_update, start_step_member_terms};
use super::{haskell_credential_to_hash32, LedgerState, StakeSnapshot};
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_serialization::haskell_snapshot::types::HaskellReward;
use dugite_serialization::haskell_snapshot::HaskellRewardUpdate;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::info;

/// An error that names the field, if the snapshot has another value than dugite computes.
fn same(field: &str, computed: i128, found: i64) -> Result<(), String> {
    if computed == i128::from(found) {
        return Ok(());
    }
    Err(format!("{field}: expected {computed}, found {found}"))
}

/// There is a likelihood for every pool of the go snapshot, and for no other.
fn same_pools(
    field: &str,
    computed: &HashMap<Hash28, Likelihood>,
    found: &HashMap<Hash28, Vec<f32>>,
) -> Result<(), String> {
    let others = found.keys().filter(|p| !computed.contains_key(*p)).count();
    if computed.len() == found.len() && others == 0 {
        return Ok(());
    }
    Err(format!(
        "{field}: expected the {} pools of the go snapshot, found {} pools, {others} of them not \
         in it",
        computed.len(),
        found.len()
    ))
}

/// The same credentials, with the same rewards from the same pools.
fn same_rewards(
    computed: &HashMap<Hash32, Vec<RewardEntry>>,
    found: &[((u8, Hash28), Vec<HaskellReward>)],
) -> Result<(), String> {
    if computed.len() != found.len() {
        let mut others = found.iter().filter(|((tag, hash), _)| {
            !computed.contains_key(&haskell_credential_to_hash32(*tag, hash))
        });
        return Err(format!(
            "rs: expected {} credentials, found {}, of which {:?} is not among them",
            computed.len(),
            found.len(),
            others.next(),
        ));
    }
    for ((tag, hash), found) in found {
        let mut computed: Vec<HaskellReward> = computed
            .get(&haskell_credential_to_hash32(*tag, hash))
            .into_iter()
            .flatten()
            .map(|e| (e.is_member, e.pool_id, e.amount))
            .collect();
        let mut found = found.clone();
        computed.sort_unstable();
        found.sort_unstable();
        if computed != found {
            return Err(format!(
                "rs of credential {tag}:{}: expected {computed:?}, found {found:?}",
                hash.to_hex()
            ));
        }
    }
    Ok(())
}

impl LedgerState {
    /// Take over the reward update of an imported snapshot, at the point where it stands.
    ///
    /// Call this after [`Self::finalise_genesis_derived_windows`]: it needs the supply, `k`
    /// and the active slot coefficient. The amounts come from dugite's own computation, on the
    /// same frozen inputs of the snapshot that the boundary would read, and are compared with
    /// the snapshot's. The snapshot gives the accounts registered when the computation started,
    /// how far it is, and the pools' likelihoods, which are not the same on every machine
    /// ([`super::EpochSubState::frozen_non_myopic`]).
    ///
    /// # Errors
    ///
    /// The ledger is then not to be used. There are two reasons:
    ///
    /// - There is an update where the tip's slot allows none, or none where there must be one.
    ///   RUPD (cardano-ledger 8af7a3a915, `Shelley/Rules/Rupd.hs` L98-103 and L122-150) runs in
    ///   the tick of every block. It leaves `SNothing` up to and including slot
    ///   `epochInfoFirst + randomnessStabilisationWindow` and never after it, and NEWEPOCH sets
    ///   it back to `SNothing`. So the slot of the last block alone decides.
    /// - The update was computed from other inputs than the snapshot has now. A boundary that
    ///   computed the rewards from these could pay others than cardano-node, which applies the
    ///   update. One valid state is refused by this: a block that crosses the boundary and is
    ///   past the mark as well starts the computation from the state BEFORE the boundary, and
    ///   the snapshot no longer has that go snapshot. See `EpochSubState::rupd_pulser_started`.
    ///
    /// ```haskell
    /// -- cardano-ledger 8af7a3a915, Shelley/Rules/Tick.hs L260-275 (bheadTransition)
    /// TRC ((), nes0@(NewEpochState _ bprev _ es _ _ _), slot) <- judgmentContext
    /// nes1 <- validatingTickTransition @TICK nes0 slot
    /// ru'' <- trans @(EraRule "RUPD" era) $ TRC (RupdEnv bprev es, nesRu nes1, slot)
    /// ```
    pub fn import_reward_update(
        &mut self,
        update: Option<&HaskellRewardUpdate>,
    ) -> Result<(), String> {
        let mark = self
            .first_slot_of_epoch(self.epoch.0)
            .saturating_add(self.randomness_stabilisation_window);
        let slot = self.tip.point.slot().map_or(0, |s| s.0);
        let update = match (self.epochs.rupd_pulser_started, update) {
            (false, None) => return Ok(()),
            (true, Some(update)) => update,
            (true, None) => {
                return Err(format!(
                    "NewEpochState.nesRu (reward update): expected one, as the last block is at \
                     slot {slot}, after slot {mark}; found none"
                ))
            }
            (false, Some(_)) => {
                return Err(format!(
                    "NewEpochState.nesRu (reward update): expected none, as the last block is at \
                     slot {slot}, not after slot {mark}; found one"
                ))
            }
        };

        self.freeze_reward_pulser();
        self.set_imported_pulser(update).map_err(|why| {
            format!(
                "NewEpochState.nesRu (reward update): {why}. It does not follow from the rest of \
                 the state. The state can be valid, if the first block of its epoch came after \
                 slot {mark}, but dugite cannot continue it. Import another Mithril snapshot. One \
                 from the next epoch does not have this reward update"
            )
        })
    }

    /// The part of [`Self::import_reward_update`] after the freeze. An error names the field in
    /// which the update and the state differ.
    fn set_imported_pulser(&mut self, update: &HaskellRewardUpdate) -> Result<(), String> {
        let monetary = self.epochs.rupd_monetary.ok_or("no monetary step")?;
        let (HaskellRewardUpdate::Pulsing { fees, .. }
        | HaskellRewardUpdate::Complete { fees, .. }) = update;
        same("fees", self.epochs.snapshots.ss_fee.0.into(), *fees)?;

        let go = self.epochs.snapshots.go.clone();
        let go = go.unwrap_or_else(|| StakeSnapshot::empty(self.epoch));
        let credentials = go.delegations.len();
        let pulse = RewardFold::pulse_size(credentials, self.security_param);
        let (_, mut likelihoods, leaders) = start_step_member_terms(
            &self.epochs,
            &go,
            &monetary,
            &self.epochs.prev_d,
            self.epochs.prev_protocol_version_major,
            self.epoch_length,
        );

        let mut updated_non_myopic = None;
        let (done, accounts) = match update {
            HaskellRewardUpdate::Complete {
                delta_treasury,
                delta_reserves,
                rewards,
                non_myopic,
                ..
            } => {
                let pot = i64::try_from(non_myopic.reward_pot).unwrap_or(i64::MAX);
                same("deltaT", monetary.delta_t1.into(), *delta_treasury)?;
                same("rewardPotNM", monetary.r.into(), pot)?;
                same_pools("likelihoodsNM", &likelihoods, &non_myopic.likelihoods)?;
                let computed = self.whole_reward_update(&go);
                same_rewards(&computed.raw_rewards, rewards)?;
                same("deltaR", computed.delta_reserves, *delta_reserves)?;
                updated_non_myopic = Some(NonMyopic::from_haskell_snapshot(non_myopic));
                (credentials, None)
            }
            HaskellRewardUpdate::Pulsing {
                delta_r1,
                delta_t1,
                likelihoods: found,
                total_stake,
                accounts,
                pulse_size,
                remaining,
                ..
            } => {
                same("rewDeltaR1", monetary.delta_r1.into(), *delta_r1)?;
                same("rewDeltaT1", monetary.delta_t1.into(), *delta_t1)?;
                same("fvTotalStake", monetary.total_stake.into(), *total_stake)?;
                let size = i64::try_from(*pulse_size).unwrap_or(i64::MAX);
                same("pulse size", pulse as i128, size)?;
                // Every pulse takes `pulse` credentials, and the last one what is left
                // (`pulseM`, `RewardUpdate.hs` L303-309).
                let done = credentials
                    .checked_sub(*remaining)
                    .filter(|done| *remaining == 0 || done % pulse == 0)
                    .ok_or_else(|| {
                        format!(
                            "balance: expected {credentials} credentials less a multiple of \
                             {pulse}, found {remaining}"
                        )
                    })?;
                same_pools("rewLikelihoods", &likelihoods, found)?;
                for (pool, weights) in &mut likelihoods {
                    weights.0.clone_from(&found[pool]);
                }
                let accounts = accounts
                    .iter()
                    .map(|(tag, hash)| haskell_credential_to_hash32(*tag, hash));
                (done, Some(Arc::new(accounts.collect())))
            }
        };

        let epochs = &mut self.epochs;
        let pulser = epochs.rupd_snapshot.as_mut().ok_or("no pulser")?;
        let snap = pulser.snapshot_mut();
        snap.likelihoods = likelihoods;
        snap.leaders = leaders;
        // Not the accounts of today, which the freeze has just taken. Only replies have them:
        // rewards depend on them up to protocol version 6 (`epochs.rupd_addrs_rew`), and the
        // decoder takes Conway's states only.
        snap.free_vars.addrs_rew = accounts;
        if let Some(updated) = updated_non_myopic {
            let mut finished = pulser.clone().complete();
            finished.snapshot_mut().non_myopic = updated;
            epochs.rupd_snapshot = Some(finished);
        }
        // As in a ledger loaded from dugite's own snapshot: the next block builds the rewards
        // done so far again, from the number of pulses.
        epochs.rupd_fold = Default::default();
        epochs.rupd_pulses = done.div_ceil(pulse) as u64;
        info!(
            credentials,
            done, "Took over the reward update of the snapshot"
        );
        Ok(())
    }

    /// The reward update as the boundary computes it, from the frozen terms.
    fn whole_reward_update(&self, go: &StakeSnapshot) -> super::PendingRewardUpdate {
        let epochs = &self.epochs;
        let accounts = self.certs.reward_accounts.iter();
        compute_reward_update(
            &epochs.prev_protocol_params,
            &epochs.prev_d,
            epochs.prev_protocol_version_major,
            Some(go),
            &epochs.snapshots.bprev_blocks_by_pool,
            epochs.snapshots.ss_fee,
            epochs.reserves,
            epochs.treasury,
            &accounts.map(|(k, v)| (*k, *v)).collect(),
            epochs.rupd_addrs_rew.as_deref(),
            self.epoch_length,
            self.shelley_transition_epoch,
            self.max_lovelace_supply,
            &epochs.non_myopic,
            epochs.rupd_monetary,
            None,
        )
    }
}
