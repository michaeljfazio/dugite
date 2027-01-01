//! Component sub-states for LedgerState.
//!
//! These structs group related fields from the monolithic LedgerState into
//! independently borrowable components, enabling granular `&mut` access
//! for era-specific rule dispatch.
//!
//! Haskell equivalents:
//! - UtxoSubState  ≈ UTxOState
//! - CertSubState  ≈ CertState (DState + PState)
//! - GovSubState   ≈ ConwayGovState / GovState era
//! - ConsensusSubState ≈ ChainDepState + NewEpochState nonce fields
//! - EpochSubState ≈ EpochState + SnapShots + protocol parameters

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{ProtocolParamUpdate, Rational};
use dugite_primitives::value::Lovelace;
use imbl::HashMap as ImblHashMap;
use imbl::HashSet as ImblHashSet;
use serde::{Deserialize, Serialize};

use crate::utxo::UtxoSet;
use crate::utxo_diff::DiffSeq;

use super::{
    EpochSnapshots, GovernanceState, PendingRewardUpdate, PoolRegistration, StakeDistributionState,
};
use dugite_primitives::protocol_params::ProtocolParameters;

/// UTxO state: the unspent transaction output set and per-epoch fee accumulator.
#[derive(Debug, Clone)]
pub struct UtxoSubState {
    pub utxo_set: UtxoSet,
    pub diff_seq: DiffSeq,
    pub epoch_fees: dugite_primitives::value::Pot,
    pub pending_donations: dugite_primitives::value::Pot,
}

/// Delegation and pool state: stake credentials, pool registrations, reward accounts.
#[derive(Debug, Clone)]
pub struct CertSubState {
    /// Stake credential → pool ID delegation map.
    ///
    /// Uses `imbl::HashMap` (persistent HAMT) so that per-block validation
    /// snapshots (cloned at block start) are O(1) structural shares instead
    /// of O(N) deep clones of ~784K entries.  Mutations (`insert`/`remove`)
    /// are O(log N) ≈ 20 hash-table ops for mainnet delegation counts.
    /// The net effect is eliminating a ~31 MB memcpy per cert-block — the
    /// #1 apply hotspot at Alonzo/Mary era scales (see perf issue #698).
    pub delegations: ImblHashMap<Hash32, Hash28>,
    pub pool_params: Arc<HashMap<Hash28, PoolRegistration>>,
    /// Persistent, so that the context each transaction is judged in can hold it.
    pub future_pool_params: ImblHashMap<Hash28, PoolRegistration>,
    pub pending_retirements: HashMap<Hash28, EpochNo>,
    /// `psVRFKeyHashes` — how many pools hold each VRF key hash (#1085).
    ///
    /// From protocol version 11 a pool may not register with a VRF key another
    /// pool already holds (`hardforkConwayDisallowDuplicatedVRFKeys`,
    /// `Shelley.Rules.Pool`):
    ///
    /// ```haskell
    /// Map.notMember ppVrf psVRFKeyHashes ?! VRFKeyHashAlreadyRegistered ppId ppVrf
    /// ```
    ///
    /// # Why this is stored rather than derived from `pool_params`
    ///
    /// dugite derived the registry from the live pool set at validation time,
    /// which is narrower than upstream's in three ways, each of them
    /// accept-where-Haskell-rejects (#1085):
    ///
    /// * upstream seeds it from `psStakePools` **and `psFutureStakePools`**, so
    ///   a re-registration's new key is claimed the moment the certificate
    ///   applies — while dugite's `future_pool_params` kept it invisible until
    ///   the boundary;
    /// * a retiring pool keeps its key until POOLREAP, not until it leaves the
    ///   pool set;
    /// * it is an occurrence COUNT, not a single holder. Counts above one exist
    ///   because duplicates were LEGAL before PV11, and `populateVRFKeyHashes`
    ///   preserves them at the fork rather than collapsing them — so a
    ///   pre-existing duplicate must survive one retirement and only stop
    ///   blocking new registrations when the last holder reaps.
    ///
    /// Maintained at exactly four sites, mirroring upstream: seeded by the
    /// pvMajor-11 arm of the intra-era HARDFORK rule, inserted on pool
    /// registration, insert-and-supersede on re-registration, and at POOLREAP
    /// where superseded ("dangling") keys are DELETED outright while retiring
    /// pools' keys are DECREMENTED. That asymmetry is upstream's and is only
    /// observable when a count exceeds one.
    ///
    /// Empty below PV11, where the rule does not exist and nothing reads it.
    ///
    /// # It is genuinely NOT derivable, and the counter-example is subtle
    ///
    /// Counting occurrences over `pool_params ∪ future_pool_params` at load
    /// reproduces this map in every ordinary case, which is exactly what makes
    /// the shortcut tempting. It breaks on the dangling/retired asymmetry:
    /// take a key shared by pools A and B since before the fork (count 2), and
    /// let A re-register with a fresh key. At POOLREAP the shared key is A's
    /// "dangling" old key, so upstream removes it with `Map.withoutKeys` —
    /// which deletes it OUTRIGHT, even though B still holds it. Upstream's map
    /// then has no entry and a new pool C may claim that key; a derived count
    /// would say 1 and reject C. Same input, opposite verdicts, on a consensus
    /// path.
    pub vrf_key_hashes: ImblHashMap<Hash32, u64>,
    /// `psBlsKeyHashes`: the hash of every BLS public key that a pool holds, through its active
    /// or its future parameters (cardano-ledger 12.0.1 `Dijkstra/Rules/Pool.hs` L180-198).
    ///
    /// Empty before Dijkstra. From there on this and `vrf_key_hashes` are what
    /// `dijkstra_pool::PoolKeys::recount` finds in the pools; both are stored because the rules
    /// read them for every registration.
    pub bls_key_hashes: ImblHashSet<Hash32>,
    /// Reward account balances: stake credential hash → accumulated rewards.
    ///
    /// Uses `imbl::HashMap` for O(1) clone semantics — see `delegations`
    /// comment.  ~784K entries on mainnet; each entry ~40 bytes.  The
    /// per-block `block_reward_accounts` snapshot held in `apply_block`'s
    /// validation path is now a structural-share clone (O(1)) that sees the
    /// pre-block state, while mid-block mutations build a new version
    /// independently.  No `Arc::make_mut` CoW needed.
    pub reward_accounts: ImblHashMap<Hash32, Lovelace>,
    /// Per-credential stake-key deposit balances.
    ///
    /// Uses `imbl::HashMap` for O(1) clone semantics — see `delegations`
    /// comment.  ~90K entries on mainnet at Conway.
    pub stake_key_deposits: ImblHashMap<Hash32, u64>,
    pub pool_deposits: HashMap<Hash28, u64>,
    pub total_stake_key_deposits: u64,
    pub pointer_map: HashMap<dugite_primitives::credentials::Pointer, Hash32>,
    pub stake_distribution: StakeDistributionState,
    pub script_stake_credentials: HashSet<Hash32>,
    /// Pending MIR per-credential reward deltas sourced from the reserves
    /// pot (Haskell `dsIRewards . irwdSrcReserves` — half of
    /// `InstantaneousRewards`).  Accumulated by MIR-cert apply during
    /// LEDGER STS and drained at the next epoch boundary by `applyMIR`;
    /// never credited directly to `reward_accounts` while a tx is
    /// processing.  Conway has no MIR certs and no rule that pays or clears
    /// this: what the last Babbage epoch left stays here (#2233).
    pub pending_mir_reserves: HashMap<Hash32, i128>,
    /// Pending MIR per-credential reward deltas sourced from the treasury
    /// pot (Haskell `dsIRewards . irwdSrcTreasury`).
    pub pending_mir_treasury: HashMap<Hash32, i128>,
    /// Pending pot-to-pot transfer accumulator (Haskell
    /// `dsIRewards . deltaReserves`): reserves drained at the next epoch
    /// boundary and routed to treasury.
    pub pending_mir_delta_reserves: i128,
    /// Pending pot-to-pot transfer accumulator (Haskell
    /// `dsIRewards . deltaTreasury`): treasury drained at the next epoch
    /// boundary and routed to reserves.
    pub pending_mir_delta_treasury: i128,
    /// Empty but on a chain that has certified an invalid endorser block.
    pub unusual: UnusualCerts,
}

/// What the other fields of [`CertSubState`] do not say after an endorser block with invalid
/// transactions was applied (`crate::eras::certified`).
///
/// cardano-ledger keeps the delegators of a pool twice, in the account of each and in a set with
/// the pool (`spsDelegators`), and the stake of the outputs beside the outputs (`InstantStake`).
/// After valid transactions the one follows from the other, and here only one is kept. An invalid
/// one may set them apart, and both are read: the stake of a pool is that of its set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnusualCerts {
    /// `(pool, account)`: the pool lists the account, which delegates elsewhere or not at all.
    pub listed: imbl::OrdSet<(Hash28, Hash32)>,
    /// `(pool, account)`: the account delegates to the pool, which does not list it. The pool may
    /// be one that is not registered.
    pub not_listed: imbl::OrdSet<(Hash28, Hash32)>,
    /// How much more than its outputs the instant stake of a credential is, as a `Word64`. Never
    /// 0.
    pub stake_beside_outputs: imbl::OrdMap<Hash32, u64>,
    /// How much more `utxosDeposited` is than the deposits of what there is. The next epoch sets it
    /// to those (`Shelley/Rules/Epoch.hs` L173-178), and no rule reads it before.
    pub deposits: i128,
}

impl UnusualCerts {
    pub fn is_empty(&self) -> bool {
        !self.has_other_delegators() && self.stake_beside_outputs.is_empty() && self.deposits == 0
    }

    /// Whether the pools list other accounts than those that delegate to them.
    pub fn has_other_delegators(&self) -> bool {
        !(self.listed.is_empty() && self.not_listed.is_empty())
    }

    /// Of `(account, pool)` in the delegations, those that the pool lists, and the others that it
    /// lists.
    pub fn listed_by_pools<'a>(
        &'a self,
        delegations: impl Iterator<Item = (&'a Hash32, &'a Hash28)> + 'a,
    ) -> impl Iterator<Item = (Hash28, Hash32)> + 'a {
        let usual = delegations.map(|(account, pool)| (*pool, *account));
        usual
            .filter(|of| !self.not_listed.contains(of))
            .chain(self.listed.iter().copied())
    }

    pub(crate) fn add_stake_beside_outputs(&mut self, credential: Hash32, coin: u64) {
        if coin == 0 {
            return;
        }
        let held = self.stake_beside_outputs.get(&credential);
        match held.copied().unwrap_or(0).wrapping_add(coin) {
            0 => self.stake_beside_outputs.remove(&credential),
            sum => self.stake_beside_outputs.insert(credential, sum),
        };
    }
}

impl CertSubState {
    /// The instant stake of `credential` after an output of `coin` is spent
    /// (`applyUTxOConwayInstantStake`, `Conway/State/Stake.hs` L94-120). A credential without an
    /// entry gets one of `coin`: `keepOrDeleteCompact` subtracts only from what is there.
    ///
    /// That happens after the stake has passed the end of `Word64`. The order then counts: what a
    /// transaction makes comes first, and what it spends follows by the names of the outputs.
    pub(crate) fn spend_stake(&mut self, credential: &Hash32, coin: u64) {
        let stakes = &mut self.stake_distribution.stake_map;
        if let Some(stake) = stakes.get_mut(credential) {
            stake.0 = stake.0.wrapping_sub(coin);
            if stake.0 == 0 {
                stakes.remove(credential);
            }
        } else if coin > 0 {
            stakes.insert(*credential, Lovelace(coin));
            // The outputs have lost it.
            self.unusual
                .add_stake_beside_outputs(*credential, coin.wrapping_mul(2));
        }
    }

    /// `unDelegReDelegStakePool` and the new delegation of the account (`State/CertState.hs`
    /// L302-321): to `pool`, which is registered, or to none for an account that goes.
    pub(crate) fn set_pool_delegation(&mut self, account: Hash32, pool: Option<Hash28>) {
        let before = match pool {
            Some(pool) => self.delegations.insert(account, pool),
            None => self.delegations.remove(&account),
        };
        // To the pool that it delegates to already: nothing changes, not even where that pool
        // does not list it.
        if !self.unusual.has_other_delegators() || before == pool {
            return;
        }
        if let Some(before) = before {
            self.unusual.not_listed.remove(&(before, account));
        }
        if let Some(pool) = pool {
            self.unusual.listed.remove(&(pool, account));
        }
    }

    /// The same for a `pool` that may not be registered. Then no pool lists the account, and if
    /// the pool registers later, it starts without delegators.
    pub(crate) fn delegate_to_pool_unjudged(&mut self, account: Hash32, pool: Hash28) {
        if self.delegations.get(&account) == Some(&pool) {
            return;
        }
        self.set_pool_delegation(account, Some(pool));
        if !self.pool_params.contains_key(&pool) {
            self.unusual.not_listed.insert((pool, account));
        }
    }

    /// The account no longer delegates, and its pool still lists it.
    pub(crate) fn forget_pool_delegation(&mut self, account: &Hash32) {
        if let Some(pool) = self.delegations.remove(account) {
            if self.unusual.not_listed.remove(&(pool, *account)).is_none() {
                self.unusual.listed.insert((pool, *account));
            }
        }
    }

    /// What POOLREAP does to the accounts (`Shelley/Rules/PoolReap.hs` L205-217): each that one of
    /// the `retired` pools lists delegates no more, wherever it did. The pools are no longer
    /// registered, and what they list goes with them.
    pub(crate) fn end_delegations_to(&mut self, retired: &[Hash28]) {
        if !self.unusual.has_other_delegators() {
            self.delegations.retain(|_, pool| !retired.contains(pool));
            return;
        }
        let unusual = &self.unusual;
        let mut ends: Vec<Hash32> = Vec::new();
        for (account, pool) in self.delegations.iter() {
            if retired.contains(pool) && !unusual.not_listed.contains(&(*pool, *account)) {
                ends.push(*account);
            }
        }
        let listed = unusual.listed.iter();
        ends.extend(
            listed
                .filter(|(pool, _)| retired.contains(pool))
                .map(|(_, account)| *account),
        );
        for account in ends {
            self.forget_pool_delegation(&account);
        }
        let listed = std::mem::take(&mut self.unusual.listed);
        self.unusual.listed = listed
            .into_iter()
            .filter(|(pool, _)| !retired.contains(pool))
            .collect();
    }

    /// `(deltaReserves, deltaTreasury)` as cardano-ledger holds them: what each pot gains, so
    /// they add up to zero (`Shelley/Rules/Deleg.hs` L407-417, 8af7a3a915). The two fields
    /// here are the amounts by direction instead.
    pub fn mir_pot_deltas(&self) -> (i128, i128) {
        let to_treasury = self.pending_mir_delta_reserves - self.pending_mir_delta_treasury;
        (-to_treasury, to_treasury)
    }

    /// Registered stake credentials that hold no `stake_key_deposits` entry.
    ///
    /// Haskell keeps the deposit INSIDE the account entry
    /// (`ConwayAccountState`: every constructor carries "Deposit amount that
    /// was left when staking credential was registered",
    /// `Cardano/Ledger/Conway/State/Account.hs`, cardano-ledger 95b369053fd3),
    /// so a registered account without one cannot be represented. dugite
    /// splits the two into `reward_accounts` and `stake_key_deposits`, and
    /// every refund check reads the deposit from the second; an account
    /// missing from it would let a declared refund go unchecked. Every
    /// registration path writes both, so a non-empty result means the state is
    /// corrupt.
    pub fn accounts_without_deposit(&self) -> Vec<Hash32> {
        let mut missing: Vec<Hash32> = self
            .reward_accounts
            .keys()
            .filter(|k| !self.stake_key_deposits.contains_key(*k))
            .copied()
            .collect();
        missing.sort();
        missing
    }

    /// Registered pools that hold no `pool_deposits` entry.
    ///
    /// Haskell keeps the deposit INSIDE the pool's state (`StakePoolState`
    /// field `spsDeposit`, `Cardano/Ledger/State/StakePool.hs`, cardano-ledger
    /// 95b369053fd3), and POOLREAP refunds that stored amount
    /// (`accountRefunds = ... spsDeposit sps | sps <- retiringPools`,
    /// `Shelley/Rules/PoolReap.hs`), never the current `ppPoolDeposit`. A
    /// registered pool without a deposit therefore cannot be represented there.
    /// dugite splits the two into `pool_params` and `pool_deposits`; every
    /// registration path (certificate, genesis injection, Haskell-snapshot
    /// import) writes both, so a non-empty result means the state is corrupt.
    pub fn pools_without_deposit(&self) -> Vec<Hash28> {
        let mut missing: Vec<Hash28> = self
            .pool_params
            .keys()
            .filter(|k| !self.pool_deposits.contains_key(*k))
            .copied()
            .collect();
        missing.sort();
        missing
    }

    /// Give every registered pool that holds no deposit entry its true value.
    ///
    /// Only two things have ever left an entry missing: the Haskell-snapshot
    /// importer skipped a pool whose `spsDeposit` is 0 (true value 0), and
    /// genesis seeding recorded none for a genesis pool (true value: the
    /// genesis `ppPoolDeposit`, `injectStakePools`, `Shelley/Transition.hs`
    /// L534-545, cardano-ledger 95b369053fd3). A pool in `genesis_pools` gets
    /// `genesis_pool_deposit`; any other gets 0. Returns
    /// `(genesis_pools_repaired, zero_deposits_repaired)`.
    pub fn repair_missing_pool_deposits(
        &mut self,
        genesis_pools: &HashSet<Hash28>,
        genesis_pool_deposit: u64,
    ) -> (usize, usize) {
        let (mut from_genesis, mut zero) = (0, 0);
        for pool_id in self.pools_without_deposit() {
            if genesis_pools.contains(&pool_id) {
                self.pool_deposits.insert(pool_id, genesis_pool_deposit);
                from_genesis += 1;
            } else {
                self.pool_deposits.insert(pool_id, 0);
                zero += 1;
            }
        }
        (from_genesis, zero)
    }

    /// Remove and return the deposit a retiring pool paid at registration.
    ///
    /// POOLREAP refunds exactly this stored amount. A missing entry is state
    /// corruption, not a pool with deposit 0 (a zero deposit is stored as a
    /// zero entry), so this fails closed: crediting `ppPoolDeposit` instead
    /// would put a different amount in the operator's reward account (or the
    /// treasury) than Haskell does and fork the ledger silently.
    pub fn take_pool_deposit(&mut self, pool_id: &Hash28) -> u64 {
        match self.pool_deposits.remove(pool_id) {
            Some(deposit) => deposit,
            None => panic!(
                "pool {} is retiring but holds no stored deposit; the ledger state is corrupt \
                 (POOLREAP refunds the deposit stored at registration)",
                pool_id.to_hex()
            ),
        }
    }
}

/// Governance state: proposals, votes, DReps, committee.
#[derive(Debug, Clone)]
pub struct GovSubState {
    pub governance: Arc<GovernanceState>,
}

/// Consensus-layer state: nonces, block production counters, opcert tracking.
#[derive(Debug, Clone)]
pub struct ConsensusSubState {
    pub evolving_nonce: Hash32,
    pub candidate_nonce: Hash32,
    pub epoch_nonce: Hash32,
    /// The epoch nonce as it stood *before* the most recent epoch rotation
    /// (`praosStatePreviousEpochNonce`). Haskell's `tickChainDepState` sets
    /// this to the old `epochNonce` at the same tick where `epochNonce` is
    /// rotated to `candidateNonce ⭒ lastEpochBlockNonce`, and carries it
    /// forward unchanged on non-boundary ticks.
    ///
    /// It is not an input to any nonce derivation — it exists so that Peras
    /// certificates appearing in blocks can be validated against the epoch
    /// they were produced in. dugite tracks it because it is field [5] of the
    /// 8-field `PraosState` that cardano-node 11.0.x expects on the
    /// `DebugChainDepState` (LSQ tag 13) response (#902); a 7-field response
    /// is rejected outright with an `enforceSize` mismatch.
    pub previous_epoch_nonce: Hash32,
    pub lab_nonce: Hash32,
    pub last_epoch_block_nonce: Hash32,
    /// Active extra entropy (Shelley `ppExtraEntropy`). Neutral on
    /// virtually every epoch. Set via a pre-Conway
    /// PP update (key 13) and folded into the epoch nonce at the TICKN rule:
    /// `η0 = candidate ⭒ prevHashNonce ⭒ extraEntropy`. Sticky across epochs
    /// until changed by another update. Lives here (rather than in
    /// `ProtocolParameters`) because it is consumed only by the nonce
    /// computation and must persist alongside the other consensus nonces.
    pub extra_entropy: dugite_primitives::nonce::Nonce,
    pub rolling_nonce: Hash32,
    pub first_block_hash_of_epoch: Option<Hash32>,
    pub prev_epoch_first_block_hash: Option<Hash32>,
    pub epoch_blocks_by_pool: Arc<HashMap<Hash28, u64>>,
    pub epoch_block_count: u64,
    pub opcert_counters: HashMap<Hash28, u64>,
}

/// Epoch-level state: snapshots, treasury/reserves, protocol parameters.
///
/// Protocol parameters live here because they change at epoch boundaries
/// (via governance enactment or pre-Conway PP update proposals). This allows
/// `process_epoch_transition` to mutate them via `&mut EpochSubState`.
#[derive(Debug, Clone)]
pub struct EpochSubState {
    pub snapshots: EpochSnapshots,
    pub treasury: Lovelace,
    pub reserves: Lovelace,
    pub pending_reward_update: Option<PendingRewardUpdate>,
    /// Haskell `EpochState.esNonMyopic` — per-pool `Likelihood` history plus the
    /// reward pot frozen at the boundary that produced it.
    ///
    /// A sibling of `snapshots` here for the same reason it is a sibling of
    /// `esSnapshots` upstream: it is epoch-boundary state, but it is NOT part of
    /// `SnapShots` and does not rotate mark/set/go. It is replaced wholesale at
    /// each boundary by `updateNonMyopic`, whose output is carried in
    /// [`PendingRewardUpdate::non_myopic`].
    ///
    /// Cannot be reconstructed from current state — the likelihoods are a
    /// 0.9-decayed accumulator over every past epoch — which is why adding it
    /// forces a `SNAPSHOT_VERSION` bump rather than a lazy backfill.
    pub non_myopic: super::non_myopic::NonMyopic,
    /// Reward update that was consumed by the most recent epoch-boundary
    /// handler.  Populated by the boundary handler immediately AFTER it
    /// `take()`s `pending_reward_update`, so debug dumpers (run AFTER
    /// `process_epoch_transition`) can still report the just-applied
    /// rupd.  Never read by ledger logic — feature-gate consumers only.
    pub last_applied_rupd: Option<PendingRewardUpdate>,
    pub pending_pp_updates: BTreeMap<EpochNo, Vec<(Hash32, ProtocolParamUpdate)>>,
    pub future_pp_updates: BTreeMap<EpochNo, Vec<(Hash32, ProtocolParamUpdate)>>,
    pub ptr_stake: HashMap<dugite_primitives::credentials::Pointer, u64>,
    pub ptr_stake_excluded: bool,
    pub protocol_params: ProtocolParameters,
    pub prev_protocol_params: ProtocolParameters,
    pub prev_protocol_version_major: u64,
    /// Decentralisation parameter captured at the previous epoch boundary
    /// (Haskell's `prevPParams ^. ppDG`).  Stored as an exact `Rational` so
    /// that `d >= 4/5` (overlay gate) and `(1 - d) * f * slotsPerEpoch`
    /// (expected-blocks calc) are byte-exact with Haskell — see issue #629.
    pub prev_d: Rational,
    /// #11 — pre-Babbage (pv≤6) reward prefilter: the registered reward-account
    /// credential set frozen at `startStep`. Haskell's RUPD pulser FreeVars sets
    /// `fvAddrsRew = Map.keysSet (accounts)` during TICK at the first block whose
    /// slot is `> epoch_first_slot + randomness_stabilisation_window` (4k/f), and
    /// that capture happens BEFORE the triggering block's certs are applied
    /// (TICK precedes the block body). Both the per-member prefilter
    /// (`rewardOnePoolMember`) and the leader/operator prefilter (`collectLRs`
    /// `isAccountRegistered`) test membership of THIS frozen set, NOT the
    /// boundary-time accounts. Captured during epoch N, consumed by
    /// `compute_reward_update` at the N→N+1 boundary, then cleared. `None` ⇒ not
    /// captured this epoch ⇒ fall back to boundary-time `reward_accounts`
    /// (matches Haskell's `RewardsTooLate` forced-startStep-at-boundary path).
    /// Serialized in snapshots (v22+, commit `40db083021`, issue #736) — a
    /// mid-epoch restart past the 4k/f mark that drops this field falls back to
    /// LATE boundary-time accounts, mis-routing treasury (observed at mainnet
    /// 337→338: ~2998 ADA shortfall). pv≥7 never reads it (prefilter bypassed);
    /// its snapshot value is always None for Conway epochs.
    pub rupd_addrs_rew: Option<Arc<HashSet<Hash32>>>,

    /// Whether a RUPD pulser exists for the epoch currently being closed —
    /// Haskell's `nesRu :: StrictMaybe PulsingRewUpdate` reduced to the one bit
    /// the boundary's CONSENSUS decision needs (#1072).
    ///
    /// ```haskell
    /// -- NewEpoch.hs:161, identically ConwayNewEpoch.hs:172
    /// es' <- case ru of
    ///   SNothing -> pure es          -- NO reward update: no deltaR, no deltaT,
    ///                                --  no rewards, no fee drain
    ///   SJust p@(Pulsing _ _) -> ... completeRupd p ... updateRewards
    ///   SJust (Complete ru')  -> updateRewards es eNo ru'
    /// ```
    ///
    /// `ShelleyRUPD` only ever leaves `SNothing` when a block arrives with
    /// `determineRewardTiming /= RewardsTooEarly`, i.e. strictly after
    /// `epoch_first + 4k/f`. If no block lands in that window the pulser is
    /// never started and the boundary applies NOTHING. dugite applied a full
    /// reward update at every boundary regardless, which diverges permanently:
    /// pots move on one side only, and a later withdrawal against a reward only
    /// dugite credited is a block-validity split.
    ///
    /// Reachability is not theoretical. The window is `4k/f` wide — 80 slots on
    /// the devnet — and both the chaos suite's SIGKILL and Round 3's 90 s
    /// outage exceed it.
    ///
    /// Set by the per-block capture in `apply.rs`, consumed and cleared by the
    /// boundary, exactly like [`Self::rupd_addrs_rew`].
    ///
    /// # Why this stays a bool rather than folding into [`Self::rupd_snapshot`]
    ///
    /// The obvious design is one `Option<PulsingRewUpdate>` doing both jobs —
    /// gating consensus AND carrying the wire's `RewardSnapShot`. It was tried
    /// and reverted: `state/epoch.rs` alone has 20+ hand-rolled unit tests that
    /// set this flag directly (bypassing `apply.rs`'s freeze entirely) and rely
    /// on `rupd_monetary == None` falling back to a boundary-time recompute in
    /// `compute_reward_update`. Forcing every one of those tests to also
    /// construct an internally-consistent `RewardSnapShot` — matching
    /// whatever reserves/pparams THAT test happens to set up, so the frozen
    /// `delta_r1` agrees with the recomputed one under `compute_reward_update`'s
    /// `debug_assert_eq!` — is real surgery on ~40 call sites that validate a
    /// CONSENSUS fix (#1072), for a query-only feature (#1071). The two fields
    /// already "move together" in the one production call site that sets
    /// either (`apply.rs`); a hand-built test that sets only the bool is
    /// exercising the SNothing/non-SNothing gate in isolation, which is a
    /// legitimate and narrower thing to test than the wire shape.
    ///
    /// # KNOWN GAP a bool cannot express (deferred to the pulser-alignment
    /// design doc's Phase 2 "F5")
    ///
    /// `Tick.hs`'s `bheadTransition` builds `RupdEnv bprev es` from **nes0** —
    /// the PRE-boundary state — while passing `nesRu nes1`, post-NEWEPOCH. So a
    /// single tick that both crosses a boundary AND lands past the NEW epoch's
    /// `start_after` makes Haskell start a pulser frozen over PRE-rotation
    /// `bprev`/`ssStakeGo`/`ssFee`, and apply it at the following boundary.
    ///
    /// dugite freezes that pulser from POST-rotation state (`apply.rs`, after the
    /// boundary) — different inputs, different pots at the following boundary. Only
    /// a freeze taken from the state before the boundary would match.
    ///
    /// Such a block's parent lies more than 4k/f slots back. The ledger rules allow
    /// it, and cardano-node's chain selection does too: it ticks the parent's state
    /// to the block's slot, however far that is (`applyChainTickLedgerResult`,
    /// ouroboros-consensus 5.5.0.0 `Ledger/Extended.hs` L226-262). What keeps one off
    /// a network of unmodified nodes is the forecast range of 3k/f, in two other
    /// places: the forge makes no block (`getLedgerView`, `NodeKernel/Forge.hs`
    /// L327-353), and ChainSync does not hand over the header
    /// (`projectLedgerView`, `ChainSync/Client.hs` L1867-1885). An outage alone does
    /// not make one. A block that gets into the store another way is applied by
    /// both nodes, and the pots then differ. NOT fixed by this field.
    pub rupd_pulser_started: bool,

    /// The monetary half of `startStep`, FROZEN at the 4k/f mark (Phase 1a).
    ///
    /// `deltaR1`, `deltaT1` and `_R` are computed from `casReserves`,
    /// `prevPParams`, `ssFee` and `nesBprev` as they stood at the freeze
    /// instant — which is what Haskell does (`PulsingReward.hs:117-141`),
    /// rather than re-reading them at the boundary.
    ///
    /// The VALUES are the same either way: reserves cannot move mid-epoch (MIR
    /// queues into `dsIRewards` and drains at the boundary; `applyRUpd` IS the
    /// boundary), and the other three are written only by SNAP/EPOCH/NEWEPOCH.
    /// dugite was therefore right by accident; this makes it right by
    /// construction, and removes the unstated invariant that
    /// `pending_avvm_return` exists to patch around.
    ///
    /// `None` when the epoch has not reached its mark — which is exactly when
    /// [`Self::rupd_pulser_started`] is false, so the two move together.
    pub rupd_monetary: Option<super::reward_pulser::MonetaryStep>,

    /// The full `nesRu :: StrictMaybe PulsingRewUpdate` (#1071). Queries report it, and the
    /// boundary reads its likelihoods; what is paid does not depend on it.
    /// `None` = `SNothing`; `Some(Pulsing(snap))` / `Some(Complete(snap))`
    /// mirror [`Self::rupd_pulser_started`]/[`Self::rupd_monetary`] but also
    /// carry `rewLikelihoods`/`rewLeaders`, which neither of those track, and
    /// the `Pulsing`-vs-`Complete` distinction the boundary's consensus
    /// decision does not need (`PulsingRewUpdate::applies_at_boundary` is
    /// `true` for either — only `None` skips the update).
    ///
    /// A DELIBERATE second copy of "does a pulser exist", not the N-copies
    /// trap this repo is scarred by (#932/#938/#985): [`Self::rupd_pulser_started`]
    /// gates CONSENSUS and is read by every existing #1072 test; this field
    /// feeds the N2C encoder and the pools' likelihoods at the boundary
    /// ([`Self::frozen_non_myopic`]), and is written/consumed at exactly the same
    /// two call sites as the pair above (`apply.rs`'s freeze, and the
    /// boundary's clear) — see the doc on `rupd_pulser_started` for why they
    /// were not collapsed into one `Option`.
    ///
    /// `likelihoods`/`leaders` start empty at the freeze (the per-pool table
    /// they need does not exist yet) and are filled in by
    /// [`crate::state::rewards::pulse_rupd_member_fold`] on the first pulse;
    /// `Pulsing -> Complete` is promoted by the same function once
    /// [`Self::rupd_fold`] finishes.
    pub rupd_snapshot: Option<super::reward_pulser::PulsingRewUpdate>,

    /// The RUPD member fold in flight (Phase 3). TRANSIENT — see
    /// [`super::reward_pulser::InFlightFold`]; it is deliberately absent from
    /// `LedgerStateSnapshot`. A state restored by a rollback, a failed-apply
    /// undo or a snapshot load rebuilds it from the frozen inputs and
    /// [`Self::rupd_pulses`] (`crate::state::rewards::restored_rupd_fold`).
    pub rupd_fold: super::reward_pulser::InFlightFold,

    /// How many times the pulser has been pulsed since `startStep` built it:
    /// the number of ticks that took Haskell's `pulseStep` advancing clause
    /// (`Pulsing rewsnap pulser -> pulseM pulser`, `PulsingReward.hs` L222-225).
    ///
    /// This is the pulser's position, the one thing about `nesRu`'s `Pulsing`
    /// arm that is not frozen at the mark. `balance`, `accumRewardAns` and
    /// `recentRewardAns` are all functions of it and the frozen inputs, so
    /// with it a restored state rebuilds the fold where cardano-node holds it
    /// (Haskell restores `nesRu` with the rest of the ledger state on a
    /// rollback or a restart). Without it the fold restarted at its first
    /// credential and the arm had to be withheld until the next boundary.
    ///
    /// 0 with no pulser: reset where the boundary consumes the pulser, which
    /// every pulser's creation follows. Persisted, and restored per block on
    /// rollback (`LedgerDelta::rupd_pulses_snapshot`).
    pub rupd_pulses: u64,

    /// AVVM coin returned to reserves by `returnRedeemAddrsToReserves` at the
    /// Shelley→Allegra era boundary, captured so the SAME-boundary reward update
    /// is computed from PRE-AVVM reserves. In Haskell the reward update applied
    /// entering the Allegra epoch (`nesRu`) was computed mid-previous-epoch via
    /// `startStep` BEFORE the AVVM return (which happens at the era translation,
    /// `TranslateEra AllegraEra NewEpochState`), so its `deltaR1 = rho*reserves`
    /// and `totalStake = maxSupply - reserves` use pre-AVVM reserves; the reward
    /// is then APPLIED to post-AVVM reserves. dugite's `on_era_transition` adds
    /// the AVVM to `reserves` BEFORE `process_epoch_transition` computes the
    /// reward, so without this the reward calc would see post-AVVM reserves
    /// (mainnet ep236: +318.2M ADA inflated reserves → deltaR1 over by ~954K ADA
    /// → -561K ADA reserves / +184K ADA treasury divergence). Set in
    /// `return_redeem_addrs_to_reserves`, consumed (and reset) by the first
    /// `compute_reward_update` of the boundary. Serialized in snapshots (v22+,
    /// commit `40db083021`, issue #736); zero for all Conway epochs.
    pub pending_avvm_return: u64,
}

impl EpochSubState {
    /// The `nonMyopic` record of this epoch's reward update from its frozen likelihoods, or
    /// `None` if none are frozen.
    ///
    /// The boundary and the queries take this one instead of computing the likelihoods again:
    /// they are 32-bit floats from the C library's `pow` and `log`, which differ in the last
    /// bit between platforms. cardano-node stores them with the ledger state, so after an
    /// import, or a restart with a snapshot from another machine, it goes on with those.
    ///
    /// The record of this epoch, `Self::non_myopic`, only changes at the boundary, which also
    /// removes the update. So a finished update that still holds that same record was written by
    /// an earlier build, whose `complete` left it as it was.
    pub fn frozen_non_myopic(&self) -> Option<super::non_myopic::NonMyopic> {
        let update = self.rupd_snapshot.as_ref()?;
        let snap = update.snapshot();
        if snap.likelihoods.is_empty() {
            return None;
        }
        if update.is_json_visible() && snap.non_myopic != self.non_myopic {
            return Some(snap.non_myopic.clone());
        }
        Some(snap.updated_non_myopic())
    }

    /// This state without the maps over all accounts that no local query reads as they are:
    /// a copy of either takes long, and this one is made under the ledger's lock.
    ///
    /// * `last_applied_rupd` is for the debug dumps alone.
    /// * `rupd_fold` is transient. Without it `nesRu` is computed from the frozen inputs and
    ///   the pulser's position, `rupd_pulses`, as it is after a restart
    ///   (`crate::state::rewards::restored_rupd_fold`, and `compute_reward_update` without a
    ///   fold), which gives the same answer.
    pub(crate) fn clone_for_queries(&self) -> Self {
        EpochSubState {
            snapshots: self.snapshots.clone(),
            treasury: self.treasury,
            reserves: self.reserves,
            pending_reward_update: self.pending_reward_update.clone(),
            non_myopic: self.non_myopic.clone(),
            last_applied_rupd: None,
            pending_pp_updates: self.pending_pp_updates.clone(),
            future_pp_updates: self.future_pp_updates.clone(),
            ptr_stake: self.ptr_stake.clone(),
            ptr_stake_excluded: self.ptr_stake_excluded,
            protocol_params: self.protocol_params.clone(),
            prev_protocol_params: self.prev_protocol_params.clone(),
            prev_protocol_version_major: self.prev_protocol_version_major,
            prev_d: self.prev_d.clone(),
            rupd_addrs_rew: self.rupd_addrs_rew.clone(),
            rupd_pulser_started: self.rupd_pulser_started,
            rupd_monetary: self.rupd_monetary,
            rupd_snapshot: self.rupd_snapshot.clone(),
            rupd_fold: Default::default(),
            rupd_pulses: self.rupd_pulses,
            pending_avvm_return: self.pending_avvm_return,
        }
    }

    /// The part of this state that `nesRu` is computed from, without the rest.
    ///
    /// The maps over all accounts in it (the go snapshot's, `rupd_addrs_rew`) are frozen from
    /// the mark to the boundary and shared here, so the ledger never copies one because of
    /// this. What is copied has an entry per pool: the go snapshot's `pool_stake`,
    /// `pool_num_delegators` and `pool_self_delegated_owners`, and the likelihoods of the
    /// non-myopic estimate and of the pulser. A fold is copied too, if there is one; the copy
    /// for queries ([`Self::clone_for_queries`]) has none.
    pub(crate) fn for_reward_update(&self) -> Self {
        EpochSubState {
            snapshots: super::EpochSnapshots {
                mark: None,
                set: None,
                go: self.snapshots.go.clone(),
                ss_fee: self.snapshots.ss_fee,
                bprev_block_count: self.snapshots.bprev_block_count,
                bprev_blocks_by_pool: self.snapshots.bprev_blocks_by_pool.clone(),
                rupd_ready: self.snapshots.rupd_ready,
            },
            treasury: self.treasury,
            reserves: self.reserves,
            pending_reward_update: None,
            non_myopic: self.non_myopic.clone(),
            last_applied_rupd: None,
            pending_pp_updates: Default::default(),
            future_pp_updates: Default::default(),
            ptr_stake: Default::default(),
            ptr_stake_excluded: self.ptr_stake_excluded,
            protocol_params: self.protocol_params.clone(),
            prev_protocol_params: self.prev_protocol_params.clone(),
            prev_protocol_version_major: self.prev_protocol_version_major,
            prev_d: self.prev_d.clone(),
            rupd_addrs_rew: self.rupd_addrs_rew.clone(),
            rupd_pulser_started: self.rupd_pulser_started,
            rupd_monetary: self.rupd_monetary,
            rupd_snapshot: self.rupd_snapshot.clone(),
            rupd_fold: self.rupd_fold.clone(),
            rupd_pulses: self.rupd_pulses,
            pending_avvm_return: self.pending_avvm_return,
        }
    }

    /// Add a UTxO output's coin to a pointer's deferred instant stake.
    ///
    /// cardano-ledger `Shelley/State/Stake.hs` `applyUTxOShelleyInstantStake`
    /// (rev 95b369053fd3, lines 134-140): the pointer arm is
    /// `Map.alter (keepOrDeleteCompact cc) stakingPtr sisPtrStake`, so a zero
    /// `new` on an absent key creates no entry. The invariant (line 147) is
    /// "stake is never zero"; `resolveShelleyInstantStake` (lines 168-170) relies
    /// on it with `unsafeNonZero ptrStake`.
    pub(crate) fn add_ptr_stake(
        &mut self,
        ptr: dugite_primitives::credentials::Pointer,
        coin: u64,
    ) {
        if coin == 0 {
            return;
        }
        *self.ptr_stake.entry(ptr).or_insert(0) += coin;
    }

    /// Subtract a spent UTxO output's coin from a pointer's deferred instant
    /// stake, deleting the entry when the result is zero (the `Just old` arm of
    /// `keepOrDeleteCompact`, `Stake.hs` lines 130-132).
    ///
    /// Two cases deliberately differ from Haskell: on an absent key Haskell's
    /// `Map.alter` takes the `Nothing` arm and INSERTS the (wrapped) difference,
    /// and on underflow it wraps (`Word64` subtraction). Here an absent key is
    /// left alone and underflow saturates. Neither is reachable: the map equals
    /// the per-pointer sum of the UTxO set's coin, and a spent output is in that
    /// set, so a spent non-zero output always has an entry holding at least its
    /// coin. A zero-coin output never has an entry, which is the one legitimate
    /// absent-key case. The `debug_assert!` pins this in test builds.
    pub(crate) fn sub_ptr_stake(
        &mut self,
        ptr: &dugite_primitives::credentials::Pointer,
        coin: u64,
    ) {
        debug_assert!(
            coin == 0 || self.ptr_stake.get(ptr).is_some_and(|s| *s >= coin),
            "ptr_stake out of step with the UTxO set: spending {coin} from {ptr:?}, \
             map holds {:?}",
            self.ptr_stake.get(ptr)
        );
        if let Some(stake) = self.ptr_stake.get_mut(ptr) {
            *stake = stake.saturating_sub(coin);
            if *stake == 0 {
                self.ptr_stake.remove(ptr);
            }
        }
    }
}
