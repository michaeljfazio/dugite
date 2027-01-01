use super::governance::{
    epoch_boundary_governance_step, expire_committee_members, prune_committee_state,
    ratify_at_boundary, update_dormant_epochs, update_drep_activity,
};
use super::{LedgerState, StakeSnapshot};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use dugite_primitives::value::Lovelace;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, info, warn};

/// The stake of a set of outputs, added up output by output: Haskell's
/// `InstantStake`.
///
/// It holds only non-zero stake, so an output of 0 lovelace makes no entry.
/// Registration lives in the accounts map, not here.
pub struct StakeOfOutputs {
    pub(super) credentials: HashMap<Hash32, Lovelace>,
    pub(super) pointers: HashMap<dugite_primitives::credentials::Pointer, u64>,
    /// From Conway on, pointer addresses carry no stake.
    pointers_excluded: bool,
}

impl StakeOfOutputs {
    /// For the outputs of `ledger`, by the rules of the era it is in.
    pub fn new(ledger: &LedgerState) -> Self {
        // The present number of credentials, to rehash as little as possible.
        let held = ledger.certs.stake_distribution.stake_map.len();
        let mut credentials = HashMap::with_capacity(held);
        let beside = ledger.certs.unusual.stake_beside_outputs.iter();
        credentials.extend(beside.map(|(credential, coin)| (*credential, Lovelace(*coin))));
        StakeOfOutputs {
            credentials,
            pointers: HashMap::new(),
            pointers_excluded: ledger.epochs.ptr_stake_excluded,
        }
    }

    pub fn add(&mut self, output: &dugite_primitives::transaction::TransactionOutput) {
        use super::StakeRouting;
        let coin = output.value.coin.0;
        if coin == 0 {
            return;
        }
        match super::stake_routing(&output.address, self.pointers_excluded) {
            StakeRouting::Credential(credential) => {
                let stake = self.credentials.entry(credential).or_insert(Lovelace(0));
                stake.0 = stake.0.wrapping_add(coin);
                if stake.0 == 0 {
                    self.credentials.remove(&credential);
                }
            }
            StakeRouting::Pointer(pointer) => *self.pointers.entry(pointer).or_insert(0) += coin,
            StakeRouting::None => {}
        }
    }

    /// The number of credentials with stake.
    pub fn credential_count(&self) -> usize {
        self.credentials.len()
    }

    /// How the stake `ledger` holds differs from this one, in words; `None` where it does not.
    pub fn other_than_in(&self, ledger: &LedgerState) -> Option<String> {
        let difference = self.difference_from(ledger)?;
        Some(format!(
            "{} credentials and {} pointers differ, by {} lovelace in all; the largest: {}",
            difference.credentials,
            difference.pointers,
            difference.lovelace,
            difference.examples()
        ))
    }

    /// Where the stake `ledger` holds is not this one, if anywhere. No entry and an entry
    /// of 0 are the same.
    pub(super) fn difference_from(&self, ledger: &LedgerState) -> Option<StakeDifference> {
        let mut found = StakeDifference::default();
        let held = &ledger.certs.stake_distribution.stake_map;
        for_each_difference(
            held,
            &self.credentials,
            |coin| coin.0,
            |key, held, added| {
                found.credentials += 1;
                found.note(held, added, || format!("credential {}", key.to_hex()));
            },
        );
        let held = &ledger.epochs.ptr_stake;
        for_each_difference(
            held,
            &self.pointers,
            |coin| *coin,
            |key, held, added| {
                found.pointers += 1;
                found.note(held, added, || {
                    format!("pointer {}/{}/{}", key.slot, key.tx_index, key.cert_index)
                });
            },
        );
        (found.credentials + found.pointers > 0).then_some(found)
    }
}

/// How the stake a ledger holds differs from that of its outputs.
#[derive(Debug, Default)]
pub(super) struct StakeDifference {
    pub(super) credentials: usize,
    pub(super) pointers: usize,
    /// The sum of the differences, each without its sign.
    pub(super) lovelace: u128,
    /// The largest differences, the largest first, each with its size.
    largest: Vec<(u64, String)>,
}

impl StakeDifference {
    const EXAMPLES: usize = 3;

    fn note(&mut self, held: u64, added: u64, name: impl Fn() -> String) {
        let size = held.abs_diff(added);
        self.lovelace += u128::from(size);
        let full = self.largest.len() == Self::EXAMPLES;
        if full && self.largest.last().is_some_and(|(least, _)| size < *least) {
            return;
        }
        let text = format!("{}: held {held}, outputs {added}", name());
        self.largest.push((size, text));
        self.largest
            .sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        self.largest.truncate(Self::EXAMPLES);
    }

    pub(super) fn examples(&self) -> String {
        let texts: Vec<&str> = self.largest.iter().map(|(_, text)| text.as_str()).collect();
        texts.join("; ")
    }
}

/// Call `each` with the key and both amounts wherever `held` and `added` differ.
fn for_each_difference<K: Eq + std::hash::Hash, V>(
    held: &HashMap<K, V>,
    added: &HashMap<K, V>,
    coin: impl Fn(&V) -> u64,
    mut each: impl FnMut(&K, u64, u64),
) {
    for (key, amount) in held {
        let (held, added) = (coin(amount), added.get(key).map_or(0, &coin));
        if held != added {
            each(key, held, added);
        }
    }
    for (key, amount) in added {
        if !held.contains_key(key) && coin(amount) != 0 {
            each(key, 0, coin(amount));
        }
    }
}

impl LedgerState {
    /// Process an epoch transition.
    ///
    /// Matches Haskell's NEWEPOCH STS rule ordering (Conway/Rules/NewEpoch.hs):
    ///
    /// 1. Complete and apply the pending RUPD (computed during the previous epoch)
    ///    - applyRUpd: treasury += deltaT, reserves += deltaR, rewards += rs
    ///    - deltaF is subtracted from accumulated fees (clears fees used by RUPD)
    /// 2. Run EPOCH sub-rules:
    ///    a. SNAP: rotate mark→set→go, capture ss_fee from accumulated fees
    ///    b. POOLREAP: process pending pool retirements
    ///    c. RATIFY: governance ratification
    /// 3. Reset block counters: nesBprev = nesBcur, nesBcur = empty
    /// 4. nesRu = SNothing (RUPD for next epoch starts fresh)
    ///
    /// The RUPD computed DURING epoch E uses:
    ///   - `ssStakeGo`: the GO snapshot (epoch E-2 stake data)
    ///   - `ss_fee`: fees captured by SNAP at the E-1→E boundary
    ///   - `nesBprev`: blocks from epoch E-1
    ///
    /// At genesis all snapshots are empty (Haskell's emptySnapShots).
    /// The first RUPD fires during epoch 0 with empty GO, ss_fee=0, empty blocks.
    /// With d>=0.8: eta=1, expansion = rho*reserves, treasury gets tau*expansion.
    /// No pool rewards (empty GO has no pools). Applied at 0→1 boundary.
    /// Test-only convenience entry point that drives the epoch-transition
    /// pipeline directly on a `LedgerState`.
    ///
    /// Production code MUST go through [`Self::apply_block`], which dispatches
    /// to the per-era `EraRulesImpl::process_epoch_transition` (a different
    /// trait method that takes explicit sub-state references and returns a
    /// `Result`).  This method is retained for unit and property tests where
    /// constructing a synthetic block + era context for every transition
    /// would be prohibitively heavy.
    ///
    /// `#[doc(hidden)]` because it should not appear in the rustdoc surface
    /// — the public API is `apply_block`.
    #[doc(hidden)]
    pub fn process_epoch_transition(&mut self, new_epoch: EpochNo) {
        debug!("Epoch transition: {} -> {}", self.epoch.0, new_epoch.0);

        // Capture bprev (nesBprev = nesBcur) BEFORE any param updates.
        //
        // In Haskell, `incrBlocks` checks `isOverlaySlot` for each block
        // DURING the epoch using curPParams.d. We don't do per-block overlay
        // checking — instead we count ALL blocks and rely on the fact that:
        // - When d >= 0.8 (overlay), genesis delegates produce blocks with
        //   key hashes that DON'T match any pool_id in the GO snapshot
        // - The pool-block guard in calculate_rewards skips pools without
        //   matching blocks in bprev
        // - So overlay-era blocks naturally produce no pool rewards
        //
        // This avoids the timing issue where the d value at boundary capture
        // time differs from the d value during the epoch (due to PPUP updates).
        let bprev_block_count = self.consensus.epoch_block_count;
        let bprev_blocks_by_pool = Arc::clone(&self.consensus.epoch_blocks_by_pool);

        // Step 1: Apply any pending reward update (backward compat for old snapshots).
        self.apply_pending_reward_update();

        // Step 2a: Compute and apply the RUPD that was "pulsed" during the epoch
        // that just ended. In Haskell this is completed by the TICK rule and applied
        // here in NEWEPOCH. We compute it now using the CURRENT GO snapshot and
        // ss_fee — these represent what Haskell's mid-epoch RUPD would have used.
        //
        // At genesis (first boundary, 0→1), Haskell's TICK rule still computes the
        // reward update during epoch 0: GO=empty, bprev=empty, ss_fee=0.  With no
        // pools in GO the monetary expansion (rho × reserves) still fires and the
        // treasury cut (tau × expansion) moves reserves → treasury.  No individual
        // rewards are distributed (no pools).  We must replicate this — skipping it
        // creates a permanent reserves/treasury offset.
        // #1072: gated on a pulser existing, exactly as the production era
        // paths are. This helper is `#[doc(hidden)]` and test-only, but leaving
        // it ungated is the #977 / #1015 trap verbatim — the third copy is the
        // one every unit test drives, so a test written against it would go
        // green on always-apply semantics while production correctly skips.
        if self.epochs.rupd_pulser_started {
            // Haskell's startStep uses THREE separate data sources:
            //   1. ssStakeGo: stake/pool/delegation data (2 epochs ago)
            //   2. nesBprev (BlocksMade): block production from previous epoch
            //   3. ssFee: fees captured by SNAP at previous boundary
            //
            // GO provides stake distribution. Block counts come from bprev
            // (= nesBprev = previous epoch's blocks, separate from snapshot rotation).
            // At the very first boundary (0→1) all three are empty/zero, which is
            // correct: the RUPD yields pure monetary expansion with no pool rewards.
            let go_snapshot = self
                .epochs
                .snapshots
                .go
                .clone()
                .unwrap_or_else(|| StakeSnapshot::empty(EpochNo(0)));
            let bprev = StakeSnapshot {
                epoch_block_count: self.epochs.snapshots.bprev_block_count,
                epoch_blocks_by_pool: Arc::clone(&self.epochs.snapshots.bprev_blocks_by_pool),
                ..StakeSnapshot::empty(EpochNo(0))
            };
            let rupd =
                self.calculate_rewards_full(&go_snapshot, &bprev, self.epochs.snapshots.ss_fee);
            // Signed reserves adjustment — see issue #796.
            self.epochs.reserves.0 =
                super::rewards::apply_reserves_delta(self.epochs.reserves.0, rupd.delta_reserves);
            self.epochs.treasury.0 = self
                .epochs
                .treasury
                .0
                .checked_add(rupd.delta_treasury)
                .expect("RUPD delta_treasury overflows treasury u64");

            // Apply per-account rewards, matching Haskell's applyRUpdFiltered:
            // rewards for REGISTERED credentials go to their reward accounts;
            // rewards for UNREGISTERED credentials are forwarded to treasury.
            // A credential is "registered" if it has an entry in reward_accounts
            // (created by StakeRegistration certificate processing).
            let mut total_applied = 0u64;
            let mut unregistered_total = 0u64;
            for (cred_hash, reward) in &rupd.rewards {
                if reward.0 > 0 {
                    if self.certs.reward_accounts.contains_key(cred_hash) {
                        *self
                            .certs
                            .reward_accounts
                            .entry(*cred_hash)
                            .or_insert(Lovelace(0)) += *reward;
                        total_applied += reward.0;
                    } else {
                        // Unregistered credential: forward to treasury
                        // (matches Haskell's frTotalUnregistered in applyRUpd)
                        self.epochs.treasury.0 = self
                            .epochs
                            .treasury
                            .0
                            .checked_add(reward.0)
                            .expect("treasury overflow on undistributed reward");
                        unregistered_total += reward.0;
                    }
                }
            }
            if rupd.delta_treasury > 0 || total_applied > 0 || unregistered_total > 0 {
                debug!(
                    epoch = new_epoch.0,
                    accounts = rupd.rewards.len(),
                    total_applied,
                    unregistered_to_treasury = unregistered_total,
                    treasury_delta = rupd.delta_treasury,
                    reserves_delta = rupd.delta_reserves,
                    ss_fee = self.epochs.snapshots.ss_fee.0,
                    "RUPD applied using GO snapshot + ss_fee"
                );
            }
        }

        // MIR rule — Haskell NEWEPOCH applies MIR BEFORE the EPOCH rule (whose
        // first sub-rule is SNAP).  `Cardano.Ledger.Shelley.Rules.NewEpoch`:
        //   es''  <- trans @(EraRule "MIR")   es'    -- MIR first
        //   es''' <- trans @(EraRule "EPOCH") es''   -- then EPOCH (SNAP→POOLREAP→UPEC)
        // The MIR credit MUST land in reward_accounts/reserves/treasury and be
        // visible to the mark snapshot built by SNAP below — otherwise this
        // boundary's MIR is excluded from go.pool_stake (the sigmaA denominator)
        // and every reward under-scales.  Mirrors the live shelley.rs fix
        // 8c868271c9.  Conway has no MIR rule and leaves what is pending alone (#2233).
        if self.era < Era::Conway {
            super::certificates::apply_pending_mir(&mut self.certs, &mut self.epochs);
        }

        // Step 2b: SNAP — rotate snapshots, capture fees, update bprev.
        //
        // In Haskell NEWEPOCH ordering:
        //   1. applyRUpd (done above)
        //   2. SNAP: rotate mark→set→go, capture ssFee
        //   7. nesBprev = nesBcur, nesBcur = empty
        //
        // We capture bprev BEFORE resetting the counters (step 7 equivalent).
        // bprev = current epoch's block production (matching nesBcur → nesBprev).
        let captured_fees = self.utxo.epoch_fees;
        self.epochs.snapshots.go = self.epochs.snapshots.set.take();
        self.epochs.snapshots.set = self.epochs.snapshots.mark.take();
        self.epochs.snapshots.ss_fee = captured_fees;
        // bprev = blocks from the epoch that just ended (nesBprev = nesBcur).
        // The overlay check uses the d value from the epoch that just ended
        // (captured BEFORE PPUP updates the protocol params). This was saved
        // at the top of process_epoch_transition.
        self.epochs.snapshots.bprev_block_count = bprev_block_count;
        self.epochs.snapshots.bprev_blocks_by_pool = bprev_blocks_by_pool;
        // After the first rotation, bprev/ss_fee contain real epoch data.
        // Subsequent RUPD computations can fire (matching Haskell's nesRu = SJust).
        self.epochs.snapshots.rupd_ready = true;

        // Conway pointer address exclusion is now handled in apply_block BEFORE
        // the epoch transition, gated on block.era >= Conway (matching Haskell's
        // TranslateEra timing).  See apply_block for the full explanation.

        // Per Cardano spec, total stake = UTxO-delegated stake + reward account balance.
        let mut pool_stake: HashMap<dugite_primitives::hash::Hash28, Lovelace> =
            HashMap::with_capacity(self.certs.pool_params.len());
        for (cred_hash, pool_id) in self.certs.delegations.iter() {
            let utxo_stake = self
                .certs
                .stake_distribution
                .stake_map
                .get(cred_hash)
                .copied()
                .unwrap_or(Lovelace(0));
            let reward_balance = self
                .certs
                .reward_accounts
                .get(cred_hash)
                .copied()
                .unwrap_or(Lovelace(0));
            let total_stake = Lovelace(utxo_stake.0 + reward_balance.0);
            *pool_stake.entry(*pool_id).or_insert(Lovelace(0)) += total_stake;
        }

        // Resolve deferred pointer-addressed UTxO stake at SNAP time (Haskell's sisPtrStake).
        //
        // In Haskell's ShelleyInstantStake, pointer-addressed UTxO coins are stored in
        // `sisPtrStake` (pointer → coin) and resolved to credentials via the current `saPtrs`
        // map when the SNAP rule runs.  Credentials that have deregistered will have had their
        // pointer_map entries removed, so their pointer-addressed coins are excluded from
        // this snapshot.  In Conway, ptr_stake is always empty (cleared at the HFC boundary).
        if !self.epochs.ptr_stake.is_empty() {
            let mut ptr_resolved = 0u64;
            let mut ptr_excluded = 0u64;
            for (pointer, &coin) in &self.epochs.ptr_stake {
                if coin == 0 {
                    continue;
                }
                // Resolve the pointer to a credential via the CURRENT pointer_map.
                // If the pointer has no entry (credential deregistered), exclude the coins.
                if let Some(cred_hash) = self.certs.pointer_map.get(pointer) {
                    // Only count coins for registered, delegated credentials.
                    if self.certs.reward_accounts.contains_key(cred_hash) {
                        if let Some(pool_id) = self.certs.delegations.get(cred_hash) {
                            *pool_stake.entry(*pool_id).or_insert(Lovelace(0)) += Lovelace(coin);
                            ptr_resolved += coin;
                        }
                    }
                } else {
                    ptr_excluded += coin;
                }
            }
            if ptr_resolved > 0 || ptr_excluded > 0 {
                debug!(
                    epoch = new_epoch.0,
                    ptr_resolved_ada = ptr_resolved / 1_000_000,
                    ptr_excluded_ada = ptr_excluded / 1_000_000,
                    "SNAP: resolved pointer-addressed UTxO stake (sisPtrStake)"
                );
            }
        }

        // Build per-credential stake including reward balances for the snapshot.
        // Only include credentials that are in the delegation map, matching
        // Haskell's ssStake which is the intersection of staking credentials
        // and the delegation map.
        let mut snapshot_stake: HashMap<Hash32, Lovelace> =
            HashMap::with_capacity(self.certs.delegations.len());
        for cred_hash in self.certs.delegations.keys() {
            let utxo_stake = self
                .certs
                .stake_distribution
                .stake_map
                .get(cred_hash)
                .copied()
                .unwrap_or(Lovelace(0));
            let reward_balance = self
                .certs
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
        //
        // This mirrors the pool_stake resolution above.  snapshot_stake is used
        // for per-member reward calculation (individual sigma values).  Pointer
        // coins must be included here so that pool members with pointer addresses
        // receive the correct proportional rewards.
        if !self.epochs.ptr_stake.is_empty() {
            for (pointer, &coin) in &self.epochs.ptr_stake {
                if coin == 0 {
                    continue;
                }
                if let Some(cred_hash) = self.certs.pointer_map.get(pointer) {
                    if self.certs.reward_accounts.contains_key(cred_hash)
                        && self.certs.delegations.contains_key(cred_hash)
                    {
                        *snapshot_stake.entry(*cred_hash).or_insert(Lovelace(0)) += Lovelace(coin);
                    }
                }
            }
        }

        let total_utxo_stake: u64 = self
            .certs
            .stake_distribution
            .stake_map
            .values()
            .fold(0u64, |acc, l| acc.saturating_add(l.0));
        let total_pool_stake: u64 = pool_stake
            .values()
            .fold(0u64, |acc, l| acc.saturating_add(l.0));
        debug!(
            epoch = new_epoch.0,
            credentials = self.certs.stake_distribution.stake_map.len(),
            reward_accounts = self.certs.reward_accounts.len(),
            delegations = self.certs.delegations.len(),
            pool_params = self.certs.pool_params.len(),
            pools_with_stake = pool_stake.len(),
            total_utxo_stake_ada = total_utxo_stake / 1_000_000,
            total_pool_stake_ada = total_pool_stake / 1_000_000,
            "Epoch snapshot: stake distribution rebuilt from UTxO set"
        );

        // Convert imbl::HashMap delegations → Arc<std::HashMap> for StakeSnapshot.
        // Only credentials that carry stake belong in the mark snapshot (see
        // `delegations_with_stake`).
        let mark_delegations_epoch =
            crate::state::delegations_with_stake(&self.certs.delegations, &snapshot_stake);
        let (pool_num_delegators, pool_self_delegated_owners) = crate::state::pool_delegator_data(
            self.certs.delegations.values(),
            |k| self.certs.delegations.get(k),
            &self.certs.pool_params,
            &self.certs.unusual,
        );
        self.epochs.snapshots.mark = Some(StakeSnapshot {
            pool_num_delegators,
            pool_self_delegated_owners,
            epoch: new_epoch,
            delegations: mark_delegations_epoch,
            pool_stake,
            pool_params: Arc::clone(&self.certs.pool_params),
            stake_distribution: Arc::new(snapshot_stake),
            // Block production data in the mark is used for legacy calculate_rewards().
            // The primary RUPD path uses bprev (from EpochSnapshots) instead.
            epoch_fees: self.utxo.epoch_fees,
            epoch_block_count: self.consensus.epoch_block_count,
            epoch_blocks_by_pool: Arc::clone(&self.consensus.epoch_blocks_by_pool),
            leios_committee_size: 0,
            leios_max_key_age: 0,
            unusual: None,
            committee: Default::default(),
        });

        // NOTE: DRep distribution snapshot is NOT captured here.  It is captured
        // at the END of the epoch transition (alongside the ratification snapshot),
        // matching Haskell's `setFreshDRepPulsingState` which initialises the DRep
        // pulser from the post-EPOCH state.  The snapshot captured at the end of the
        // N-1→N transition is consumed by `build_drep_power_cache()` during RATIFY
        // at the N→N+1 boundary, giving it a one-epoch lag that matches the Haskell
        // pulser's lifecycle.

        // Apply future pool parameters (re-registrations deferred from previous epoch).
        //
        // In Haskell's POOLREAP, futurePoolParams are merged with psStakePools using
        // Map.merge with Map.dropMissing for future-only entries. This means:
        //   - Pools in BOTH future AND current: update params from future ✓
        //   - Pools ONLY in current: keep as-is ✓
        //   - Pools ONLY in future (e.g., pool retired between re-reg and boundary): DROPPED
        //
        // This prevents retired pools from being resurrected by stale futurePoolParams.
        if !self.certs.future_pool_params.is_empty() {
            let mut applied = 0u64;
            let mut dropped = 0u64;
            let pool_params = Arc::make_mut(&mut self.certs.pool_params);
            for (pool_id, pool_reg) in std::mem::take(&mut self.certs.future_pool_params) {
                #[allow(clippy::map_entry)] // intentional: different side-effects per branch
                if pool_params.contains_key(&pool_id) {
                    // Pool still registered: update with new params
                    pool_params.insert(pool_id, pool_reg);
                    applied += 1;
                } else {
                    // Pool no longer registered (retired): drop the future params
                    // Matches Haskell's Map.dropMissing behavior
                    debug!(
                        "Dropped future pool params for retired pool: {}",
                        pool_id.to_hex()
                    );
                    dropped += 1;
                }
            }
            if applied > 0 || dropped > 0 {
                debug!(
                    "Future pool params at epoch {}: {} applied, {} dropped (retired)",
                    new_epoch.0, applied, dropped
                );
            }
        }

        // Process pending pool retirements for this epoch.
        // Haskell: retired = {k | (k, v) <- psRetiring, v == e}
        let retiring_pools: Vec<Hash28> = self
            .certs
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
            // Remove retired entries from pending_retirements
            for pool_id in &retiring_pools {
                self.certs.pending_retirements.remove(pool_id);
            }
            for pool_id in &retiring_pools {
                // Refund pool deposit to operator's registered reward account.
                // Use the stored per-pool deposit (recorded at registration time) for
                // correct refunds when pool_deposit changes via governance.
                // Also remove all delegations pointing to this pool, matching
                // Haskell's POOLREAP which filters delegations to retired pools:
                //   adjustedDelegs = Map.filter (\pid -> pid `Set.notMember` retired) delegs
                if let Some(pool_reg) = Arc::make_mut(&mut self.certs.pool_params).remove(pool_id) {
                    let pool_deposit = Lovelace(self.certs.take_pool_deposit(pool_id));
                    let op_key = Self::reward_account_to_hash(&pool_reg.reward_account);
                    // Refund deposit: if the reward account is registered, refund to it.
                    // If unregistered, refund goes to treasury (matching Haskell's POOLREAP
                    // which filters unclaimed refunds to treasury).
                    if self.certs.reward_accounts.contains_key(&op_key) {
                        *self
                            .certs
                            .reward_accounts
                            .entry(op_key)
                            .or_insert(Lovelace(0)) += pool_deposit;
                    } else {
                        self.epochs.treasury.0 = self
                            .epochs
                            .treasury
                            .0
                            .checked_add(pool_deposit.0)
                            .expect("treasury overflow on pool deposit refund");
                        debug!(
                            "Pool {} deposit {} -> treasury (unregistered reward account)",
                            pool_id.to_hex(),
                            pool_deposit.0
                        );
                    }
                    // Remove delegations to the retired pool
                    self.certs
                        .delegations
                        .retain(|_, delegated_pool| delegated_pool != pool_id);
                    debug!(
                        "Pool retired at epoch {}: {} (deposit {} refunded)",
                        new_epoch.0,
                        pool_id.to_hex(),
                        pool_deposit.0
                    );
                } else {
                    debug!(
                        "Pool retired at epoch {}: {} (no params found)",
                        new_epoch.0,
                        pool_id.to_hex()
                    );
                }
            }
        }

        // Clean up retirements from past epochs (shouldn't happen but be safe).
        // Haskell: psRetiring = Map.filter (\e -> e > eNo) psRetiring
        self.certs
            .pending_retirements
            .retain(|_, epoch| *epoch > new_epoch);

        // (MIR rule moved EARLIER — applied after applyRUpd / before Step 2b SNAP,
        // matching Haskell NEWEPOCH ordering applyRUpd → MIR → EPOCH(SNAP→POOLREAP
        // →UPEC).  See the apply_pending_mir call above and the live shelley.rs
        // fix 8c868271c9; the old SNAP→POOLREAP→MIR placement here excluded a
        // boundary's MIR credit from the mark snapshot.)

        // Capture prevPParams BEFORE PPUP updates curPP, matching Haskell's
        // NEWPP rule: prevPParams = old curPParams (before this boundary's PPUP).
        // The RUPD at the NEXT boundary will use prev_protocol_params for ALL
        // parameter values (rho, tau, a0, n_opt, active_slots_coeff, d, proto).
        // Post-Babbage (PV >= 7) `d` is conceptually 0 (no overlay slots).
        // Pre-Babbage we keep the exact rational from PParams — never go
        // through f64 (issue #629).
        let old_d = if self.epochs.protocol_params.protocol_version_major >= 7 {
            dugite_primitives::transaction::Rational {
                numerator: 0,
                denominator: 1,
            }
        } else {
            self.epochs.protocol_params.d.clone()
        };
        let old_proto_major = self.epochs.protocol_params.protocol_version_major;
        let old_params = self.epochs.protocol_params.clone();

        // Apply pre-Conway protocol parameter update proposals (PPUP/UPEC rule).
        //
        // Haskell's PPUP uses a two-step promotion cycle:
        //   1. Proposals submitted during epoch E with ppupEpoch = E go to
        //      sgsCurProposals; with ppupEpoch = E+1 go to sgsFutureProposals
        //   2. At each NEWEPOCH boundary: UPEC evaluates sgsCurProposals (apply
        //      if quorum met), then updatePpup promotes sgsFuture → sgsCur
        //   3. Proposals targeting epoch N (ppupEpoch = N) are applied at the
        //      N→(N+1) boundary (new_epoch = N+1)
        //
        // Our simplified model: pending_pp_updates stores proposals under their
        // ppupEpoch as key. At boundary (new_epoch = N), we look up key = N-1
        // since proposals targeting epoch N-1 are applied at this boundary.
        //
        // This handles both Haskell cases:
        //   - ppupEpoch = E (= currentEpoch): sgsCur, applied at E→E+1 = N-1→N
        //   - ppupEpoch = E+1 (≠ currentEpoch): sgsFuture, promoted at E→E+1,
        //     applied at (E+1)→(E+2) = N-1→N when ppupEpoch = N-1
        let lookup_epoch = EpochNo(new_epoch.0.saturating_sub(1));
        debug!(
            new_epoch = new_epoch.0,
            lookup_epoch = lookup_epoch.0,
            pending = ?self.epochs.pending_pp_updates.keys().map(|e| e.0).collect::<Vec<_>>(),
            "PPUP: checking for proposals"
        );
        if let Some(proposals) = self.epochs.pending_pp_updates.remove(&lookup_epoch) {
            // Haskell's `votedFuturePParams` (Shelley.Rules.Ppup) enacts a
            // pre-Conway PPUP only when a quorum of genesis delegates voted
            // for the byte-identical `PParamsUpdate` value; it never counts
            // distinct proposers and field-merges their proposals together.
            // Ties or a value short of quorum enact nothing. Issue #784.
            let proposal_map = crate::validation::ppup::fold_pp_proposals(&proposals);
            match crate::validation::ppup::voted_future_pparams(
                &proposal_map,
                self.update_quorum,
                &self.epochs.protocol_params,
            ) {
                Some(winner) => {
                    // Log protocol version change if applicable
                    if winner.protocol_version_major.is_some()
                        || winner.protocol_version_minor.is_some()
                    {
                        info!(
                            "Protocol     version change {}.{} -> {}.{} (epoch {})",
                            self.epochs.protocol_params.protocol_version_major,
                            self.epochs.protocol_params.protocol_version_minor,
                            winner
                                .protocol_version_major
                                .unwrap_or(self.epochs.protocol_params.protocol_version_major),
                            winner
                                .protocol_version_minor
                                .unwrap_or(self.epochs.protocol_params.protocol_version_minor),
                            new_epoch.0,
                        );
                    }
                    if let Err(e) = self.apply_protocol_param_update(&winner) {
                        warn!(
                            epoch = new_epoch.0,
                            error = %e,
                            "Pre-Conway protocol parameter update rejected"
                        );
                    } else {
                        debug!(
                            epoch = new_epoch.0,
                            "Pre-Conway protocol parameter update applied (voted quorum)"
                        );
                    }
                }
                None => {
                    debug!(
                        epoch = new_epoch.0,
                        quorum = self.update_quorum,
                        "Pre-Conway protocol parameter update: no value reached quorum"
                    );
                }
            }
        }
        // Clean up current proposals targeting past epochs.
        self.epochs
            .pending_pp_updates
            .retain(|epoch, _| *epoch >= lookup_epoch);

        // Promote future proposals → current (Haskell's updatePpup: sgsCur = sgsFuture).
        // After evaluating sgsCur, future proposals become current for the next boundary.
        // This ensures proposals with ppupEpoch = E+1 (submitted during epoch E as future)
        // are promoted at E→E+1 and applied at E+1→E+2 — matching the two-step cycle.
        if !self.epochs.future_pp_updates.is_empty() {
            let promoted = std::mem::take(&mut self.epochs.future_pp_updates);
            for (epoch, proposals) in promoted {
                self.epochs
                    .pending_pp_updates
                    .entry(epoch)
                    .or_default()
                    .extend(proposals);
            }
        }

        // Ratify governance proposals that have met their voting thresholds.
        // Also handles proposal expiry (with descendant removal) and sibling
        // cleanup after enactment, per Haskell `proposalsApplyEnactment`.
        // The ratification skip uses self.epoch (the old epoch), matching
        // Haskell's reCurrentEpoch from the DRep pulser.
        // Ratify, and check the outcome against the plan the pulser froze at
        // the previous boundary. Shared with the production path so the check
        // cannot exist in only one of them (#988) — which is exactly what
        // happened when this detector was written inline here.
        ratify_at_boundary(
            self.epoch,
            new_epoch,
            &mut self.epochs,
            &mut self.certs,
            &mut self.gov,
        );

        // Update dormant epoch counter per Haskell Conway.Rules.Epoch `updateNumDormantEpochs`.
        update_dormant_epochs(new_epoch, &self.epochs, &mut self.gov);

        // Mark inactive DReps per CIP-1694.
        update_drep_activity(new_epoch, &self.epochs, &mut self.gov);

        // Expire committee members that have passed their expiration epoch.
        expire_committee_members(new_epoch, &mut self.gov);

        // Prune committee hot-key authorizations and resignations to the
        // POST-enactment committee membership (Haskell `updateCommitteeState`,
        // Conway/Rules/Epoch.hs — runs unconditionally every epoch boundary
        // after enactment; wipes all hot-key auths on an enacted NoConfidence).
        // This call was previously present ONLY in the production boundary
        // path (`eras/conway.rs`), so a unit test driving `process_epoch_transition`
        // could not observe committee hot-key/resignation pruning at all —
        // exactly the test-vs-production drift class #977/#985 called out.
        prune_committee_state(&mut self.gov);

        // The Conway EPOCH governance step: reset `futurePParams` (#977) then
        // freeze this boundary's DRep/ratification snapshots and pulser
        // (#988). Both live in ONE shared function precisely so this
        // test-only path cannot drift from the production one — see its
        // rustdoc.
        epoch_boundary_governance_step(new_epoch, &self.epochs, &self.certs, &mut self.gov);

        // Recalculate totalObligation (deposits) from scratch, matching Haskell's
        // EPOCH rule which replaces utxosDeposited with a fresh sum.  This serves
        // as both a correctness fix and a cross-check of incremental tracking.
        {
            let obl_stake: u64 = self.certs.stake_key_deposits.values().sum();
            let obl_pool: u64 = self.certs.pool_deposits.values().sum();
            let obl_drep: u64 = self
                .gov
                .governance
                .dreps
                .values()
                .map(|d| d.deposit.0)
                .sum();
            let obl_proposal: u64 = self
                .gov
                .governance
                .proposals
                .values()
                .map(|p| p.procedure.deposit.0)
                .sum();
            let recalculated = obl_stake + obl_pool + obl_drep + obl_proposal;
            let running = self.certs.total_stake_key_deposits + obl_pool + obl_drep + obl_proposal;
            if recalculated != running {
                debug!(
                    epoch = new_epoch.0,
                    recalculated,
                    running,
                    diff = recalculated as i64 - running as i64,
                    obl_stake,
                    total_stake_key_deposits = self.certs.total_stake_key_deposits,
                    "totalObligation recalculation: deposit drift detected"
                );
            }
            // Replace the running counter with the recalculated value,
            // matching Haskell's `utxosDepositedL .~ totalObligation`.
            self.certs.total_stake_key_deposits = obl_stake;
        }

        // Step 9 (Haskell EPOCH rule): Flush pending treasury donations.
        //
        // In Haskell, `utxosDonation` (collected from `txDonation` fields during
        // block application) is added to the treasury AFTER governance enactment
        // has subtracted enacted treasury withdrawals.  Moving this flush here
        // ensures treasury conservation invariants hold: withdrawal subtraction
        // sees only the pre-donation balance, then donations are credited.
        //
        // Reference: Conway.Rules.Epoch, step ordering in the EPOCH STS rule.
        if self.utxo.pending_donations.0 > 0 {
            let flushed = self.utxo.pending_donations;
            self.epochs.treasury = flushed
                .lovelace()
                .and_then(|donated| self.epochs.treasury.checked_add(donated))
                .expect("treasury overflow on pending-donations flush");
            self.utxo.pending_donations = dugite_primitives::value::Pot(0);
            debug!(
                epoch = new_epoch.0,
                donations_lovelace = flushed.0,
                "Flushed pending treasury donations to treasury (Step 9, after governance enactment)"
            );
        }

        // Compute new epoch nonce per Haskell TICKN rule:
        //
        //   TRC (TicknEnv extraEntropy ηc ηph, TicknState _ ηh, newEpoch)
        //   epochNonce'    = ηc ⭒ ηh ⭒ extraEntropy   (uses OLD prevHashNonce)
        //   prevHashNonce' = ηph                         (THEN updates to current labNonce)
        //
        // Critical: use the OLD last_epoch_block_nonce FIRST, then update it.
        // In Haskell ηh = previous ticknStatePrevHashNonce (NOT the just-captured lab).
        let prev_epoch_nonce = self.consensus.epoch_nonce;
        let candidate = self.consensus.candidate_nonce;
        let prev_hash_nonce = self.consensus.last_epoch_block_nonce; // ηh = OLD value

        debug!(
            epoch = new_epoch.0,
            candidate = %candidate.to_hex(),
            prev_hash_nonce = %prev_hash_nonce.to_hex(),
            block_count = self.consensus.epoch_block_count,
            "Epoch nonce inputs"
        );

        // Step 1: Compute new epoch nonce using OLD prevHashNonce (ηh).
        //
        // TPraos (Shelley..Alonzo): candidate ⭒ prevHashNonce ⭒ extraEntropy
        // Praos  (Babbage onward):  candidate ⭒ prevHashNonce
        //
        // Nonce combine (⭒) treats NeutralNonce (ZERO) as the identity.
        // extraEntropy is NeutralNonce on virtually every epoch, but mainnet
        // injected a non-neutral value effective epoch 259 — on a TPraos era it
        // MUST be folded in (see `ConsensusSubState::extra_entropy`); on a Praos
        // era the term does not exist at all (#1015).
        //
        // #1015/#977: this is the THIRD site that computed a boundary nonce, and
        // it is the `#[doc(hidden)]` test-only path that every unit test in this
        // crate drives — exactly the path #977's fix landed in while production
        // did nothing. It now shares the ONE
        // `common::compute_epoch_boundary_nonce` with the era-rules paths, so the
        // formula cannot drift between them. Only the mode SELECTION differs, and
        // it differs because this signature has no era in scope; see
        // `EpochNonceMode::for_protocol_version_major` for why that is the
        // narrower choice and why production must not copy it.
        self.consensus.epoch_nonce = crate::eras::common::compute_epoch_boundary_nonce(
            crate::eras::common::EpochNonceMode::for_protocol_version_major(
                self.epochs.protocol_params.protocol_version_major,
            ),
            candidate,
            prev_hash_nonce,
            self.consensus.extra_entropy,
        );

        // Step 1b: record the epoch nonce we just replaced.
        //
        // Haskell `tickChainDepState` (ouroboros-consensus-protocol 3.0.1.0,
        // Praos.hs) does this in the same `newEpoch` branch that rotates
        // `epochNonce`:
        //   praosStateEpochNonce         = candidateNonce ⭒ lastEpochBlockNonce
        //   praosStatePreviousEpochNonce = praosStateEpochNonce   -- the OLD one
        //   praosStateLastEpochBlockNonce = praosStateLabNonce
        // and carries it forward untouched on non-boundary ticks.
        //
        // It feeds no nonce derivation — it exists so Peras certificates can be
        // validated against the epoch they were produced in — but it is field
        // [5] of the 8-element PraosState that cardano-node 11.0.x requires on
        // the DebugChainDepState response (#902), so it must be real state.
        self.consensus.previous_epoch_nonce = prev_epoch_nonce;

        // Step 2: NOW update prevHashNonce to current labNonce for NEXT epoch
        self.consensus.last_epoch_block_nonce = self.consensus.lab_nonce;

        debug!(
            epoch = new_epoch.0,
            nonce = %self.consensus.epoch_nonce.to_hex(),
            "Epoch nonce"
        );

        // evolving_nonce and candidate_nonce carry forward unchanged
        // (they are NOT reset at epoch boundaries)

        // Set prevPParams from values captured BEFORE PPUP.
        // Haskell's NEWPP: prevPParams = old curPParams (before this PPUP).
        // The RUPD at the NEXT boundary uses prev_protocol_params for ALL
        // parameter values (rho, tau, a0, n_opt, active_slots_coeff, etc.).
        self.epochs.prev_d = old_d;
        self.epochs.prev_protocol_version_major = old_proto_major;
        self.epochs.prev_protocol_params = old_params;

        // Reset per-epoch accumulators
        self.utxo.epoch_fees = dugite_primitives::value::Pot(0);
        Arc::make_mut(&mut self.consensus.epoch_blocks_by_pool).clear();
        self.consensus.epoch_block_count = 0;

        self.epoch = new_epoch;
    }

    /// Rebuild stake_distribution.stake_map and ptr_stake from the full UTxO set.
    ///
    /// This recomputes per-credential UTxO stake by scanning all UTxOs,
    /// matching Haskell's behavior at epoch boundaries.  This corrects any
    /// drift from incremental tracking (e.g., after snapshot load or Mithril import).
    ///
    /// Pointer-addressed UTxOs are placed in `ptr_stake` (deferred resolution)
    /// rather than `stake_map` (eager resolution), matching Haskell's separation
    /// of `sisCredentialStake` from `sisPtrStake` in `ShelleyInstantStake`.
    pub fn rebuild_stake_distribution(&mut self) {
        let mut stake = StakeOfOutputs::new(self);
        // `scan_all` walks the set one entry at a time: collecting it first
        // needs several GB on a large set.
        self.utxo.utxo_set.scan_all(|_, output| stake.add(output));
        self.set_stake_of_outputs(stake);
    }

    /// [`Self::rebuild_stake_distribution`] and
    /// [`rebuild_address_index`](crate::utxo::UtxoSet::rebuild_address_index)
    /// in one pass over the UTxO set, with the result of the two.
    pub fn rebuild_address_index_and_stake(&mut self) {
        let mut stake = StakeOfOutputs::new(self);
        self.utxo
            .utxo_set
            .rebuild_address_index_with(|_, output| stake.add(output));
        self.set_stake_of_outputs(stake);
    }

    pub(super) fn set_stake_of_outputs(&mut self, stake: StakeOfOutputs) {
        self.certs.stake_distribution.stake_map = stake.credentials;
        self.epochs.ptr_stake = stake.pointers;
    }

    /// Discard deferred pointer-addressed UTxO stake at the Conway HFC boundary.
    ///
    /// In Haskell, `TranslateEra` converts `ShelleyInstantStake` →
    /// `ConwayInstantStake` at the ERA boundary, discarding `sisPtrStake`.
    /// This must fire when the era becomes Conway (not when PV reaches 9),
    /// because the era transition precedes the PPUpdate that bumps PV.
    ///
    /// With the deferred `ptr_stake` model, pointer coins were never placed in
    /// `stake_distribution.stake_map` — they were always in `ptr_stake`.  The
    /// Conway transition therefore only needs to clear `ptr_stake`; nothing needs
    /// to be subtracted from `stake_map`.
    ///
    /// Called once at the first Conway-era block, before the epoch transition.
    #[allow(dead_code)]
    pub(crate) fn exclude_pointer_address_stake(&mut self) {
        if self.epochs.ptr_stake.is_empty() {
            return;
        }

        let excluded_count = self.epochs.ptr_stake.len() as u64;
        let excluded_total: u64 = self.epochs.ptr_stake.values().sum();

        // Clear ptr_stake so the new mark (built right after this) has no pointer coins.
        // Historical SET and GO snapshots keep their pool_stake values — they were
        // computed correctly in Babbage with ShelleyInstantStake pointer resolution.
        // Haskell's TranslateEra preserves historical snapshot pool distributions;
        // only the InstantStake in UTxOState is converted (dropping sisPtrStake).
        self.epochs.ptr_stake.clear();
        info!(
            excluded_count,
            excluded_total,
            excluded_ada = excluded_total / 1_000_000,
            "Conway: discarded pointer-addressed UTxO stake and updated historical \
             snapshots — matching TranslateEra ConwayInstantStake semantics"
        );
    }

    /// Recompute pool_stake for all existing snapshots (mark/set/go).
    ///
    /// Rebuild each snapshot's `pool_stake` map from that snapshot's own
    /// historical per-credential stake.
    ///
    /// Each `StakeSnapshot.stake_distribution` holds the per-credential stake
    /// that was captured when the epoch boundary for that snapshot was crossed
    /// (for dugite-built snapshots this comes from `process_epoch_transition`;
    /// for Haskell-imported snapshots it comes from `convert_stake_snapshot`
    /// via `ssStake`, which already folds in reward balances and deposits).
    /// Recomputing `pool_stake` by re-aggregating that per-credential stake
    /// over `snap.delegations` is idempotent and preserves the mark/set/go
    /// independence required by Ouroboros Praos.
    ///
    /// Prior to #418 this function summed the **current live**
    /// `self.certs.stake_distribution.stake_map` over each snapshot's
    /// delegation map. Because mark/set/go share nearly-identical delegation
    /// sets in steady state, that made all three snapshots collapse to the
    /// same post-load live stake values on every call, which on preview broke
    /// 624/625 pools' stake-snapshot query responses.  See issue #418 and the
    /// parent diagnosis in #417.
    pub fn recompute_snapshot_pool_stakes(&mut self) {
        for (name, snapshot) in [
            ("mark", &mut self.epochs.snapshots.mark),
            ("set", &mut self.epochs.snapshots.set),
            ("go", &mut self.epochs.snapshots.go),
        ] {
            let Some(snap) = snapshot else { continue };
            // What the pools listed is not in the snapshot.
            if snap.unusual.is_some() {
                continue;
            }

            let old_total: u64 = snap
                .pool_stake
                .values()
                .fold(0u64, |acc, s| acc.saturating_add(s.0));

            let mut new_pool_stake: HashMap<dugite_primitives::hash::Hash28, Lovelace> =
                HashMap::with_capacity(snap.pool_stake.len());
            for (cred_hash, pool_id) in snap.delegations.iter() {
                let stake = snap
                    .stake_distribution
                    .get(cred_hash)
                    .copied()
                    .unwrap_or(Lovelace(0));
                if stake.0 == 0 {
                    continue;
                }
                let entry = new_pool_stake.entry(*pool_id).or_insert(Lovelace(0));
                entry.0 = entry.0.saturating_add(stake.0);
            }

            // A pool with delegators keeps its entry at stake 0 (it is in
            // PoolDistr), whichever path built `pool_stake`.
            for pool_id in snap.pool_num_delegators.keys() {
                new_pool_stake.entry(*pool_id).or_insert(Lovelace(0));
            }

            let new_total: u64 = new_pool_stake
                .values()
                .fold(0u64, |acc, s| acc.saturating_add(s.0));
            if old_total != new_total {
                debug!(
                    snapshot = name,
                    epoch = snap.epoch.0,
                    old_total_ada = old_total / 1_000_000,
                    new_total_ada = new_total / 1_000_000,
                    delta_ada = (new_total as i128 - old_total as i128) / 1_000_000,
                    "Snapshot pool_stake recomputed from snap.stake_distribution"
                );
            }
            snap.pool_stake = new_pool_stake;
        }
    }

    /// Update the evolving nonce with a pre-computed nonce VRF contribution (eta).
    ///
    /// evolving_nonce = blake2b_256(evolving_nonce || eta)
    ///
    /// The `nonce_eta` argument is the era-specific nonce contribution stored in
    /// `BlockHeader::nonce_vrf_output`:
    ///
    /// - Shelley/Allegra/Mary/Alonzo (TPraos): eta = blake2b_256(nonce_vrf_cert.0)
    /// - Babbage/Conway (Praos): eta = blake2b_256("N" || vrf_result.0)
    ///
    /// This function does NOT do any additional hashing of the input — the caller
    /// (serialization) is responsible for computing eta correctly per era.  This
    /// exactly matches Haskell's reupdateChainDepState:
    ///
    ///   eta = vrfNonceValue block
    ///   evolving_nonce' = updateNonce evolving_nonce eta
    ///   where updateNonce n e = hash (n <> e)
    #[allow(dead_code)]
    pub(crate) fn update_evolving_nonce(&mut self, nonce_eta: &[u8]) {
        // Combines evolving nonce with a pre-computed 32-byte eta:
        //   evolving' = blake2b_256(evolving || eta)
        //
        // The caller (serialization/multi_era.rs) always provides a pre-computed 32-byte eta:
        //   TPraos (Shelley-Alonzo): eta = blake2b_256(nonce_vrf.0)   — one hash of raw 64-byte VRF
        //   Praos  (Babbage/Conway): eta = blake2b_256("N"||vrf.0)    — one hash of tagged VRF
        //
        // This function does NOT add any extra hashing — the input IS the eta.
        // This matches Haskell's updateNonce: hash(evolving || eta)
        // where eta was already computed as vrfNonceValue in reupdateChainDepState.
        let prev = self.consensus.evolving_nonce;
        // ALWAYS hash the input — matching the legacy decoder's generate_rolling_nonce exactly.
        // DO NOT use a pass-through for 32-byte inputs — this was verified to produce
        // wrong nonces. The hash step is required for both TPraos and Praos:
        //   TPraos (64-byte raw nonce_vrf.0): eta = blake2b_256(raw) — 1 hash total
        //   Praos  (32-byte nonce_vrf_output): eta = blake2b_256(tagged_hash) — 2nd hash
        let eta_hash = dugite_primitives::hash::blake2b_256(nonce_eta);
        let mut data = Vec::with_capacity(64);
        data.extend_from_slice(self.consensus.evolving_nonce.as_bytes());
        data.extend_from_slice(eta_hash.as_bytes());
        self.consensus.evolving_nonce = dugite_primitives::hash::blake2b_256(&data);

        let _ = prev; // suppress unused warning in release
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        credential_to_hash, LedgerState, PoolRegistration, StakeSnapshot, MAX_LOVELACE_SUPPLY,
    };
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::EpochNo;
    use dugite_primitives::transaction::{Certificate, PoolParams, Rational};
    use dugite_primitives::value::Lovelace;
    use std::collections::HashMap;
    use std::sync::Arc;

    // ── Helpers ──────────────────────────────────────────────────────────────

    /// Build a fresh `LedgerState` using mainnet defaults.
    fn new_state() -> LedgerState {
        LedgerState::new(ProtocolParameters::mainnet_defaults())
    }

    /// Issue #902 — `previous_epoch_nonce` must capture the epoch nonce that
    /// was in effect *before* the rotation, and only move on a boundary.
    ///
    /// Haskell `tickChainDepState` (ouroboros-consensus-protocol 3.0.1.0,
    /// Praos.hs) in its `newEpoch` branch:
    ///   praosStateEpochNonce         = candidateNonce ⭒ lastEpochBlockNonce
    ///   praosStatePreviousEpochNonce = praosStateEpochNonce   -- the OLD one
    /// and leaves it untouched otherwise.
    #[test]
    fn previous_epoch_nonce_captures_the_replaced_epoch_nonce() {
        let mut st = new_state();
        let old_epoch_nonce = Hash32::from_bytes([0xAB; 32]);
        st.consensus.epoch_nonce = old_epoch_nonce;
        st.consensus.candidate_nonce = Hash32::from_bytes([0xCD; 32]);
        st.consensus.last_epoch_block_nonce = Hash32::from_bytes([0xEF; 32]);
        st.consensus.previous_epoch_nonce = Hash32::ZERO;

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        st.epochs.rupd_pulser_started = true;
        st.process_epoch_transition(EpochNo(st.epoch.0 + 1));

        assert_eq!(
            st.consensus.previous_epoch_nonce, old_epoch_nonce,
            "previous_epoch_nonce must be the epoch nonce the rotation replaced"
        );
        assert_ne!(
            st.consensus.epoch_nonce, old_epoch_nonce,
            "epoch_nonce must have rotated away from the old value"
        );

        // A second transition moves it again, to whatever epoch_nonce just was.
        let second_old = st.consensus.epoch_nonce;
        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        st.epochs.rupd_pulser_started = true;
        st.process_epoch_transition(EpochNo(st.epoch.0 + 1));
        assert_eq!(
            st.consensus.previous_epoch_nonce, second_old,
            "each boundary re-captures the nonce it replaced"
        );
    }

    /// Minimal `PoolParams` for test pool registration certificates.
    fn pool_params_for(pool_id: Hash28, reward_account: Vec<u8>) -> PoolParams {
        PoolParams {
            operator: pool_id,
            vrf_keyhash: Hash32::from_bytes([2u8; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin: Rational {
                numerator: 0,
                denominator: 1,
            },
            reward_account,
            pool_owners: vec![pool_id],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        }
    }

    // ── Test 1: Snapshot rotation direction ──────────────────────────────────

    /// After an epoch transition the snapshots rotate: go ← old set, set ← old
    /// mark, new mark is created. The epoch fields confirm direction.
    #[test]
    fn test_snapshot_rotation_direction() {
        let mut state = new_state();

        // Pre-populate mark/set/go with distinct epoch tags so we can track them.
        state.epochs.snapshots.mark = Some(StakeSnapshot::empty(EpochNo(10)));
        state.epochs.snapshots.set = Some(StakeSnapshot::empty(EpochNo(20)));
        state.epochs.snapshots.go = Some(StakeSnapshot::empty(EpochNo(30)));

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        // go ← old set (epoch 20), set ← old mark (epoch 10), new mark created.
        assert_eq!(
            state.epochs.snapshots.go.as_ref().unwrap().epoch,
            EpochNo(20),
            "go should hold the old set snapshot"
        );
        assert_eq!(
            state.epochs.snapshots.set.as_ref().unwrap().epoch,
            EpochNo(10),
            "set should hold the old mark snapshot"
        );
        // New mark is always Some — its epoch is the new epoch.
        assert!(
            state.epochs.snapshots.mark.is_some(),
            "new mark must be created"
        );
        assert_eq!(
            state.epochs.snapshots.mark.as_ref().unwrap().epoch,
            EpochNo(1),
            "new mark epoch should be new_epoch"
        );
    }

    // ── Test 2: Pending donations flushed at epoch boundary ──────────────────

    /// Treasury donations buffered during the epoch are flushed into the
    /// treasury at the epoch boundary (Step 9, after governance enactment).
    #[test]
    fn test_donations_flushed_before_rewards() {
        let mut state = new_state();

        let donation = Lovelace(1_000_000);
        state.utxo.pending_donations = donation.into();

        let treasury_before = state.epochs.treasury;
        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        // Treasury must have grown by at least the donation amount.
        assert!(
            state.epochs.treasury.0 >= treasury_before.0 + donation.0,
            "treasury should include the flushed donation (was {}, now {})",
            treasury_before.0,
            state.epochs.treasury.0
        );
        assert_eq!(
            state.utxo.pending_donations,
            Lovelace(0),
            "pending_donations must be zero after flush"
        );
    }

    // ── Test 3: Reward accounts credited at the epoch boundary ───────────────

    /// A registered credential's reward account must be credited when the RUPD
    /// produces rewards for it. We construct a GO snapshot with a pool that
    /// produced blocks in bprev so reward computation yields per-account rewards.
    #[test]
    fn test_rewards_applied_before_snap() {
        let mut state = new_state();

        // Use Conway protocol version so the pre-Babbage prefilter is disabled,
        // allowing pool rewards regardless of whether the reward account is
        // pre-registered in DState. The prefilter only fires when proto <= 6.
        state.epochs.prev_protocol_version_major = 9;
        state.epochs.prev_protocol_params.protocol_version_major = 9;

        // Give the state some circulation (non-zero total_stake): set reserves
        // below maxSupply so (maxSupply - reserves) > 0.
        state.epochs.reserves = Lovelace(MAX_LOVELACE_SUPPLY / 2);
        // prev_d >= 0.8 → eta = 1 (full monetary expansion fires).
        state.epochs.prev_d = dugite_primitives::transaction::Rational {
            numerator: 1,
            denominator: 1,
        };

        let pool_id = Hash28::from_bytes([0x01u8; 28]);
        let delegator_cred = Credential::VerificationKey(Hash28::from_bytes([0x42u8; 28]));
        let delegator_hash = credential_to_hash(&delegator_cred);

        // Pool reward account bytes (header + 28 bytes of 0x01).
        // The pool itself is not a delegator; only the member `delegator_hash` is.
        let pool_reward_account: Vec<u8> = {
            let mut ra = vec![0xe0u8]; // mainnet key credential header
            ra.extend_from_slice(&[0x01u8; 28]);
            ra
        };

        // Build a GO snapshot:
        // - pool has active stake and a registered pool_params entry
        // - delegator_hash is delegated to pool with its stake in stake_distribution
        let pool_active_stake = Lovelace(50_000_000_000_000u64); // 50M ADA

        let mut pool_stake_map: HashMap<Hash28, Lovelace> = HashMap::new();
        pool_stake_map.insert(pool_id, pool_active_stake);

        let mut delegations_map: HashMap<Hash32, Hash28> = HashMap::new();
        delegations_map.insert(delegator_hash, pool_id);

        let mut stake_dist: HashMap<Hash32, Lovelace> = HashMap::new();
        stake_dist.insert(delegator_hash, pool_active_stake);

        let mut pool_params_map: HashMap<Hash28, PoolRegistration> = HashMap::new();
        pool_params_map.insert(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::from_bytes([0u8; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(0),
                margin_numerator: 0,
                margin_denominator: 1,
                reward_account: pool_reward_account,
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );

        let go_snap = StakeSnapshot {
            epoch: EpochNo(0),
            delegations: Arc::new(delegations_map),
            pool_stake: pool_stake_map,
            pool_params: Arc::new(pool_params_map),
            stake_distribution: Arc::new(stake_dist),
            epoch_fees: dugite_primitives::value::Pot(0),
            epoch_block_count: 1,
            epoch_blocks_by_pool: Arc::new({
                let mut m = HashMap::new();
                m.insert(pool_id, 1u64);
                m
            }),
            pool_num_delegators: Default::default(),
            pool_self_delegated_owners: Default::default(),
            leios_committee_size: 0,
            leios_max_key_age: 0,
            unusual: None,
            committee: Default::default(),
        };

        // Wire up GO snapshot and bprev block data so the RUPD fires.
        state.epochs.snapshots.go = Some(go_snap);
        state.epochs.snapshots.bprev_block_count = 1;
        state.epochs.snapshots.bprev_blocks_by_pool = Arc::new({
            let mut m = HashMap::new();
            m.insert(pool_id, 1u64);
            m
        });
        state.epochs.snapshots.rupd_ready = true;

        // Register the delegator's reward account so rewards are credited (not
        // forwarded to treasury as unregistered).
        state
            .certs
            .reward_accounts
            .insert(delegator_hash, Lovelace(0));

        let before = *state.certs.reward_accounts.get(&delegator_hash).unwrap();

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        let after = state
            .certs
            .reward_accounts
            .get(&delegator_hash)
            .copied()
            .unwrap_or(Lovelace(0));
        assert!(
            after.0 > before.0,
            "delegator reward account must be credited when pool produced blocks \
             (before={}, after={})",
            before.0,
            after.0
        );
    }

    // ── Test 3b: committee-state pruning must run on this path too ──────────

    /// `process_epoch_transition` must prune committee hot-key authorizations
    /// for cold credentials that are no longer committee members, exactly as
    /// the production `EraRulesImpl::process_epoch_transition` path does via
    /// `prune_committee_state` (Haskell `updateCommitteeState`,
    /// Conway/Rules/Epoch.hs — runs unconditionally every epoch boundary).
    ///
    /// Before this fix, `prune_committee_state` was called ONLY from
    /// `eras/conway.rs`'s production boundary — this test-only helper skipped
    /// it entirely, so a unit test driving epoch transitions through this
    /// path could never observe (or catch a regression in) hot-key/resignation
    /// pruning. Exactly the test-vs-production drift class #977/#985 warn
    /// about: this test is RED without the `prune_committee_state` call in
    /// `process_epoch_transition` and GREEN with it.
    #[test]
    fn test_process_epoch_transition_prunes_stale_committee_hot_keys() {
        let mut state = new_state();

        let cold_a = Hash32::from_bytes([1u8; 32]);
        let cold_b = Hash32::from_bytes([2u8; 32]);
        let hot_a = Hash32::from_bytes([11u8; 32]);
        let hot_b = Hash32::from_bytes([12u8; 32]);

        let gov_state = Arc::make_mut(&mut state.gov.governance);
        // Only cold_a is still a committee member; cold_b was removed by an
        // (already-applied) UpdateCommittee action but its hot-key auth was
        // never pruned yet.
        gov_state.committee_expiration.insert(cold_a, EpochNo(900));
        gov_state.committee_hot_keys.insert(cold_a, hot_a);
        gov_state.committee_hot_keys.insert(cold_b, hot_b);

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        let g = &state.gov.governance;
        assert_eq!(
            g.committee_hot_keys.get(&cold_a),
            Some(&hot_a),
            "cold_a is still a member — its hot-key auth must be retained"
        );
        assert!(
            !g.committee_hot_keys.contains_key(&cold_b),
            "cold_b is no longer a member — its hot-key auth must be pruned \
             at the epoch boundary (Haskell updateCommitteeState)"
        );
    }

    // ── Test 4: Fee capture at SNAP time ─────────────────────────────────────

    /// After a transition, `snapshots.ss_fee` must hold the epoch_fees that were
    /// accumulated during the epoch, and `epoch_fees` must be reset to zero.
    #[test]
    fn test_fee_capture_at_snap() {
        let mut state = new_state();

        let captured_fees = Lovelace(5_000_000);
        state.utxo.epoch_fees = captured_fees.into();

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        assert_eq!(
            state.epochs.snapshots.ss_fee, captured_fees,
            "ss_fee must capture the epoch's fees"
        );
        assert_eq!(
            state.utxo.epoch_fees,
            Lovelace(0),
            "epoch_fees accumulator must be reset to zero"
        );
    }

    // ── Test 5: Reward distribution formula ──────────────────────────────────

    /// With `prev_d >= 0.8` (full federation) the monetary expansion fires and
    /// treasury and reserves change as expected.  We use the `total_stake == 0`
    /// path (reserves == maxSupply) to keep the arithmetic simple.
    #[test]
    fn test_reward_distribution_formula() {
        let mut state = new_state();
        // new() sets reserves = MAX_LOVELACE_SUPPLY, so total_stake = 0.
        // With prev_d = 1.0 (>= 0.8): eta = 1, expansion = floor(rho * reserves).
        // rho = 3/1000, so expansion = floor(3/1000 * 45_000_000_000_000_000) = 135_000_000_000_000.
        // With no pools: distributed=0, undistributed=reward_pot.
        // #615b — Haskell RewardUpdate:
        //   deltaT = treasury_cut = floor(tau * (expansion + fees))    (tau = 2/10)
        //   deltaR = -expansion + undistributed                        (signed; refunds reward_pot)
        //   |change to reserves| = expansion - undistributed
        //                        = expansion - reward_pot
        //                        = treasury_cut + fees                 (fees=0 here)
        // So both treasury and reserves move by treasury_cut alone.
        let _expansion = 135_000_000_000_000u64; // floor(0.003 * MAX)
        let treasury_cut = 27_000_000_000_000u64; // floor(0.2 * expansion)
        let expected_delta_treasury = treasury_cut;
        let expected_delta_reserves = treasury_cut;

        let treasury_before = state.epochs.treasury;
        let reserves_before = state.epochs.reserves;

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        assert_eq!(
            state.epochs.treasury.0,
            treasury_before.0 + expected_delta_treasury,
            "treasury should increase by treasury_cut only (#615b)"
        );
        assert_eq!(
            state.epochs.reserves.0,
            reserves_before.0 - expected_delta_reserves,
            "reserves should decrease by treasury_cut (expansion refunded back as undistributed) (#615b)"
        );
    }

    // ── Test 6: Unregistered reward credentials forwarded to treasury ─────────

    /// Rewards computed for a credential that is NOT in `reward_accounts` must
    /// be forwarded to the treasury (Haskell's `frTotalUnregistered`).
    #[test]
    fn test_unregistered_rewards_to_treasury() {
        let mut state = new_state();

        // Give the state some circulation so pool rewards fire.
        state.epochs.reserves = Lovelace(MAX_LOVELACE_SUPPLY / 2);
        state.epochs.prev_d = dugite_primitives::transaction::Rational {
            numerator: 1,
            denominator: 1,
        };

        let pool_id = Hash28::from_bytes([0xAAu8; 28]);
        // Use a specific credential for the pool reward account.
        let op_reward_cred_bytes = [0xBBu8; 28];
        let mut op_reward_account = vec![0xe0u8]; // mainnet key credential
        op_reward_account.extend_from_slice(&op_reward_cred_bytes);
        let op_key = LedgerState::reward_account_to_hash(&op_reward_account);

        let mut pool_stake_map: HashMap<Hash28, Lovelace> = HashMap::new();
        pool_stake_map.insert(pool_id, Lovelace(100_000_000_000)); // 100k ADA

        let mut pool_params_map: HashMap<Hash28, PoolRegistration> = HashMap::new();
        pool_params_map.insert(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::from_bytes([0u8; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(0),
                margin_numerator: 0,
                margin_denominator: 1,
                reward_account: op_reward_account.clone(),
                owners: vec![pool_id],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );

        let go_snap = StakeSnapshot {
            epoch: EpochNo(0),
            delegations: Arc::new(std::collections::HashMap::new()),
            pool_stake: pool_stake_map,
            pool_params: Arc::new(pool_params_map),
            stake_distribution: Arc::new(HashMap::new()),
            epoch_fees: dugite_primitives::value::Pot(0),
            epoch_block_count: 1,
            epoch_blocks_by_pool: Arc::new({
                let mut m = HashMap::new();
                m.insert(pool_id, 1u64);
                m
            }),
            pool_num_delegators: Default::default(),
            pool_self_delegated_owners: Default::default(),
            leios_committee_size: 0,
            leios_max_key_age: 0,
            unusual: None,
            committee: Default::default(),
        };

        state.epochs.snapshots.go = Some(go_snap);
        state.epochs.snapshots.bprev_blocks_by_pool = Arc::new({
            let mut m = HashMap::new();
            m.insert(pool_id, 1u64);
            m
        });
        state.epochs.snapshots.bprev_block_count = 1;
        state.epochs.snapshots.rupd_ready = true;

        // Critically: do NOT register the operator reward account in reward_accounts.
        // The unregistered reward should be forwarded to treasury.
        assert!(
            !state.certs.reward_accounts.contains_key(&op_key),
            "precondition: op reward account must NOT be registered"
        );

        let treasury_before = state.epochs.treasury;

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        // Treasury must have grown beyond just the monetary expansion (there should
        // also be the forwarded unregistered pool reward on top of delta_treasury).
        // The forwarded reward means the final treasury > treasury_before + delta_treasury_base.
        assert!(
            state.epochs.treasury.0 > treasury_before.0,
            "treasury should grow when unregistered rewards are forwarded"
        );
        // The credential must still not be in reward_accounts (never registered).
        assert!(
            !state.certs.reward_accounts.contains_key(&op_key),
            "unregistered credential should not appear in reward_accounts"
        );
    }

    // ── Test 7: Pool retirement removes pool from pool_params ─────────────────

    /// A pool scheduled for retirement at `new_epoch` is removed from
    /// `pool_params` when that epoch boundary is crossed.
    #[test]
    fn test_pool_retirement_processing() {
        let mut state = new_state();

        let pool_id = Hash28::from_bytes([0x77u8; 28]);
        // Build a reward account that IS registered so the deposit refund path
        // does not exercise the "unregistered → treasury" branch.
        let mut reward_account = vec![0xe0u8];
        reward_account.extend_from_slice(&[0x77u8; 28]);
        let op_key = LedgerState::reward_account_to_hash(&reward_account);
        state.certs.reward_accounts.insert(op_key, Lovelace(0));

        state.process_certificate(&Certificate::PoolRegistration(pool_params_for(
            pool_id,
            reward_account,
        )));
        assert!(
            state.certs.pool_params.contains_key(&pool_id),
            "pool must be registered before test"
        );

        // Schedule retirement at epoch 3.
        state.process_certificate(&Certificate::PoolRetirement {
            pool_hash: pool_id,
            epoch: 3,
        });
        assert!(state.certs.pending_retirements.contains_key(&pool_id));

        // Transition to epoch 3: pool should be retired.
        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(3));

        assert!(
            !state.certs.pool_params.contains_key(&pool_id),
            "pool must be removed from pool_params after retirement epoch"
        );
        assert!(
            !state.certs.pending_retirements.contains_key(&pool_id),
            "pending_retirements must not contain the retired pool"
        );
    }

    // ── Test 8: Pool retirement with missing reward account → treasury ────────

    /// When a retiring pool's reward account is NOT registered, the pool's
    /// deposit is forwarded to the treasury instead of the operator.
    #[test]
    fn test_pool_retirement_missing_reward_account() {
        let mut state = new_state();

        let pool_id = Hash28::from_bytes([0x88u8; 28]);
        // Reward account NOT registered in reward_accounts.
        let mut reward_account = vec![0xe0u8];
        reward_account.extend_from_slice(&[0x88u8; 28]);
        let op_key = LedgerState::reward_account_to_hash(&reward_account);
        assert!(
            !state.certs.reward_accounts.contains_key(&op_key),
            "precondition: op reward account must be unregistered"
        );

        state.process_certificate(&Certificate::PoolRegistration(pool_params_for(
            pool_id,
            reward_account,
        )));

        // Schedule retirement at epoch 5.
        state.process_certificate(&Certificate::PoolRetirement {
            pool_hash: pool_id,
            epoch: 5,
        });

        let treasury_before = state.epochs.treasury;
        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(5));

        // Pool must be gone.
        assert!(!state.certs.pool_params.contains_key(&pool_id));
        // Treasury must have increased by at least the pool deposit refund amount.
        // The pool_deposit from mainnet defaults is 500 ADA.
        let pool_deposit = state.epochs.protocol_params.pool_deposit.0;
        assert!(
            state.epochs.treasury.0 >= treasury_before.0 + pool_deposit,
            "treasury should receive unregistered pool operator's deposit \
             (treasury_before={}, treasury_after={}, deposit={})",
            treasury_before.0,
            state.epochs.treasury.0,
            pool_deposit
        );
    }

    // ── Test 9: Governance ratification runs after SNAP rotation ─────────────

    /// When there are no active proposals, `ratify_proposals()` must run without
    /// error and leave the governance state intact (num_dormant_epochs increments).
    #[test]
    fn test_governance_ratification_after_snap() {
        let mut state = new_state();

        // Ensure we are in Conway (protocol_version_major >= 9) so ratify path runs.
        assert!(
            state.epochs.protocol_params.protocol_version_major >= 9,
            "test requires Conway era (PV >= 9)"
        );
        // No proposals → governance is trivially stable.
        assert!(state.gov.governance.proposals.is_empty());

        let dormant_before = state.gov.governance.num_dormant_epochs;

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        // With no proposals the epoch is dormant — counter increments by 1.
        assert_eq!(
            state.gov.governance.num_dormant_epochs,
            dormant_before + 1,
            "dormant epoch counter must increment when there are no active proposals"
        );
        // State is consistent after ratification (no panic, no removed proposals).
        assert!(state.gov.governance.proposals.is_empty());
    }

    // ── Test 10: Genesis epoch transition (0→1) ───────────────────────────────

    /// At the very first epoch boundary (0→1), the epoch advances, mark is
    /// populated, and set/go remain None (only one rotation has occurred).
    #[test]
    fn test_genesis_epoch_transition() {
        let mut state = new_state();

        assert_eq!(state.epoch, EpochNo(0));
        assert!(state.epochs.snapshots.mark.is_none());
        assert!(state.epochs.snapshots.set.is_none());
        assert!(state.epochs.snapshots.go.is_none());

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        assert_eq!(state.epoch, EpochNo(1), "epoch must advance to 1");
        assert!(
            state.epochs.snapshots.mark.is_some(),
            "mark must exist after first transition"
        );
        assert!(
            state.epochs.snapshots.set.is_none(),
            "set must be None after first transition"
        );
        assert!(
            state.epochs.snapshots.go.is_none(),
            "go must be None after first transition"
        );
    }

    // ── Test 11: bprev block count rotation ──────────────────────────────────

    /// `snapshots.bprev_block_count` is set to the current epoch's block count
    /// at each boundary, and `epoch_block_count` is reset to zero.
    #[test]
    fn test_bprev_block_count_rotation() {
        let mut state = new_state();

        let blocks_this_epoch = 42u64;
        state.consensus.epoch_block_count = blocks_this_epoch;
        let pool_id = Hash28::from_bytes([0x10u8; 28]);
        Arc::make_mut(&mut state.consensus.epoch_blocks_by_pool).insert(pool_id, blocks_this_epoch);

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        assert_eq!(
            state.epochs.snapshots.bprev_block_count, blocks_this_epoch,
            "bprev_block_count must capture this epoch's block count"
        );
        assert_eq!(
            state.consensus.epoch_block_count, 0,
            "epoch_block_count must be reset to 0 after transition"
        );
        assert!(
            state.consensus.epoch_blocks_by_pool.is_empty(),
            "epoch_blocks_by_pool must be cleared after transition"
        );
    }

    // ── Test 12: Nonce evolution ──────────────────────────────────────────────

    /// When `candidate_nonce` and `last_epoch_block_nonce` are both non-zero,
    /// the epoch nonce is updated to `blake2b_256(candidate || prev_hash_nonce)`.
    #[test]
    fn test_nonce_evolution() {
        let mut state = new_state();

        let candidate = Hash32::from_bytes([0xCAu8; 32]);
        let prev_hash = Hash32::from_bytes([0xBBu8; 32]);

        state.consensus.candidate_nonce = candidate;
        state.consensus.last_epoch_block_nonce = prev_hash;
        let epoch_nonce_before = state.consensus.epoch_nonce;

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        // epoch_nonce' = blake2b_256(candidate || prev_hash_nonce)
        let mut input = Vec::with_capacity(64);
        input.extend_from_slice(candidate.as_bytes());
        input.extend_from_slice(prev_hash.as_bytes());
        let expected = dugite_primitives::hash::blake2b_256(&input);

        assert_eq!(
            state.consensus.epoch_nonce, expected,
            "epoch_nonce must be blake2b_256(candidate || prev_hash_nonce)"
        );
        assert_ne!(
            state.consensus.epoch_nonce, epoch_nonce_before,
            "epoch_nonce must change when inputs are non-zero"
        );
        // prev_hash_nonce is updated to lab_nonce at the boundary.
        // lab_nonce starts as ZERO in new(); verify last_epoch_block_nonce = ZERO.
        assert_eq!(
            state.consensus.last_epoch_block_nonce, state.consensus.lab_nonce,
            "last_epoch_block_nonce must be updated to lab_nonce"
        );
    }

    // ── Test 13: RUPD uses ss_fee from EpochSnapshots ─────────────────────────

    /// The RUPD computation uses `snapshots.ss_fee` as the fee pot.  When
    /// `ss_fee` is non-zero, it increases the total rewards available and
    /// therefore increases the treasury cut proportionally.
    #[test]
    fn test_ss_fee_from_go_snapshot() {
        // Run two transitions: one with ss_fee=0, one with ss_fee=X, and verify
        // the treasury outcome is larger in the second case.
        let mut state_no_fee = new_state();
        let mut state_with_fee = new_state();

        // Set a known non-zero fee on the second state's ss_fee.
        let fee = Lovelace(10_000_000); // 10 ADA
        state_with_fee.epochs.snapshots.ss_fee = fee.into();

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state_no_fee.epochs.rupd_pulser_started = true;
        state_no_fee.process_epoch_transition(EpochNo(1));
        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state_with_fee.epochs.rupd_pulser_started = true;
        state_with_fee.process_epoch_transition(EpochNo(1));

        // With a positive ss_fee, the reward pot = expansion + fee, and treasury
        // cut = tau * (expansion + fee) > tau * expansion alone.
        assert!(
            state_with_fee.epochs.treasury.0 > state_no_fee.epochs.treasury.0,
            "treasury must be larger when ss_fee > 0 (was {}, with fee {})",
            state_no_fee.epochs.treasury.0,
            state_with_fee.epochs.treasury.0,
        );
    }

    // ── Test 14: Stake rebuild via full UTxO walk ─────────────────────────────

    /// `rebuild_stake_distribution()` populates `stake_map` from the UTxO set, and
    /// the epoch boundary after it keeps that.
    #[test]
    fn test_stake_rebuild_full_utxo_walk() {
        use dugite_primitives::address::{Address, BaseAddress};
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        use dugite_primitives::value::Value;

        let mut state = new_state();

        let payment_cred = Credential::VerificationKey(Hash28::from_bytes([0xFFu8; 28]));
        let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0xCCu8; 28]));
        let stake_key = credential_to_hash(&stake_cred);
        let amount = 5_000_000_000u64; // 5k ADA

        // Add a Base-address UTxO so rebuild_stake_distribution picks up the stake.
        let addr = Address::Base(BaseAddress {
            network: NetworkId::Mainnet,
            payment: payment_cred,
            stake: stake_cred.clone(),
        });
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xAAu8; 32]),
            index: 0,
        };
        let output = TransactionOutput {
            address: addr,
            value: Value {
                coin: Lovelace(amount),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        state.utxo.utxo_set.insert(input, output);

        // Register the stake credential so it has an entry in delegations and
        // reward_accounts (required for rebuild_stake_distribution to include it).
        let pool_id = Hash28::from_bytes([0xDDu8; 28]);
        state.process_certificate(&Certificate::StakeRegistration(stake_cred.clone()));
        state.process_certificate(&Certificate::StakeDelegation {
            credential: stake_cred,
            pool_hash: pool_id,
        });

        state.rebuild_stake_distribution();

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        // After the rebuild, stake_map must contain the UTxO's lovelace for the cred.
        let stake = state
            .certs
            .stake_distribution
            .stake_map
            .get(&stake_key)
            .copied()
            .unwrap_or(Lovelace(0));
        assert_eq!(
            stake.0, amount,
            "stake_map must reflect the UTxO amount after rebuild (got {})",
            stake.0
        );
    }

    // ── Test 15: Donations flushed after governance enactment (Step 9) ───────

    /// `pending_donations` must be zero after the epoch transition and the full
    /// donation amount must appear in the treasury.  The flush happens at Step 9
    /// (Haskell EPOCH rule) — AFTER `ratify_proposals()` and AFTER the
    /// `totalObligation` recalculation, not at Step 0 before SNAP.
    ///
    /// This guards against a regression where donations were flushed before
    /// governance enactment, inflating the treasury balance that enacted treasury
    /// withdrawals would be subtracted from.
    #[test]
    fn test_donations_flushed_after_governance_enactment() {
        let mut state = new_state();

        let donation = Lovelace(5_000_000); // 5 ADA
        state.utxo.pending_donations = donation.into();
        let treasury_before = state.epochs.treasury;

        // #1072: these tests assert a reward update IS applied, so they must
        // declare the precondition — a block landed past `epoch_first + 4k/f`.
        // Haskell's SNothing arm would otherwise correctly apply nothing.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));

        // After the transition the donation must have landed in the treasury.
        assert!(
            state.epochs.treasury.0 >= treasury_before.0 + donation.0,
            "treasury must include the donation (treasury_before={}, treasury_after={}, donation={})",
            treasury_before.0,
            state.epochs.treasury.0,
            donation.0
        );

        // pending_donations must be cleared — no leftover.
        assert_eq!(
            state.utxo.pending_donations,
            Lovelace(0),
            "pending_donations must be zero after epoch transition"
        );
    }
}
