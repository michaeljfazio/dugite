mod apply;
pub mod block_sequence;
pub(crate) mod bounded_decode;
pub(crate) mod certificates;
mod epoch;
#[cfg(feature = "epoch-state-debug")]
pub mod epoch_state_debug;
pub(crate) mod genesis_config;
pub(crate) mod governance;
mod haskell_gov_import;
mod haskell_reward_import;
pub mod header_state;
#[cfg(test)]
mod header_state_tests;
#[cfg(test)]
mod instant_stake_tests;
pub mod ledger_view;
pub mod non_myopic;
mod protocol_params;
#[cfg(feature = "reward-debug-dump")]
pub mod reward_debug;
pub mod reward_pulser;
mod rewards;
/// Phase 0 measurement of the boundary reward fold (see the module docs).
#[cfg(test)]
mod rupd_work_measurement;
mod snapshot;
pub use snapshot::{
    migrate_legacy_utxo_store_snapshots, parse_utxo_snapshot_label, parse_utxo_store_snapshot_name,
    utxo_snapshot_label, utxo_store_has_labelled_snapshot, utxo_store_pair_tips,
    utxo_store_snapshot_label, utxo_store_snapshot_name, utxo_store_snapshot_tip,
    LegacySnapshotError, UnreadableStoreSnapshot, UtxoStoreRestore, LEGACY_UTXO_SNAPSHOT,
    LEGACY_UTXO_SNAPSHOT_PREV, UTXO_SNAPSHOT_REPLACED_SUFFIX, UTXO_SNAPSHOT_STAGING_SUFFIX,
};
pub mod snapshot_format;
pub mod substates;
/// Shared, fully-populated fixtures for the snapshot-layout guards (#967).
pub mod test_fixtures;
mod tx_context;

// Re-export the deferred Phase-2 fatality applier for the bulk-sync pooling
// path (apply_bench / node). Gated identically to its definition.
#[cfg(feature = "parallel-verification")]
pub use apply::apply_phase2_outcomes;
pub use apply::{
    parse_count_and_continue_switch, phase1_count_and_continue_enabled,
    phase2_collect_fatal_enabled, set_phase1_survey_database, PHASE1_DIVERGENCES_COUNTED,
    PHASE1_SURVEY_TAINT_FILE, PHASE2_TAG_MISMATCHES_COUNTED,
};

// Re-export governance free functions and types for use by tests
pub use epoch::StakeOfOutputs;
pub use genesis_config::{GenesisConfig, ShelleyGenesisTerms};
#[cfg(test)]
pub(crate) use governance::{
    check_cc_approval, check_threshold, gov_action_priority, is_delaying_action,
    modified_pp_groups, pp_change_drep_all_groups_met, pp_change_drep_threshold,
    pp_change_spo_threshold, prev_action_as_expected, DRepPPGroup, StakePoolPPGroup,
};
pub use non_myopic::{
    leader_probability, performance_estimate, pool_desirability, Likelihood, NonMyopic,
    DECAY_FACTOR, SAMPLE_SIZE,
};
pub use rewards::{
    compute_reward_update, effective_cost_and_margin, forced_reward_update, pulsing_wire_view,
    ForcedRewardUpdate, PulsingWireView, WirePoolRewardInfo,
};
// Re-export for the RUPD-apply sites in `eras::shelley` / `eras::conway`,
// which are not descendants of `state` and cannot otherwise reach the
// private `rewards` submodule. See issue #796.
#[doc(hidden)]
pub use rewards::Rat;
pub(crate) use rewards::{apply_negative_rewards, apply_reserves_delta};
pub use snapshot::{
    check_snapshot_backend_match, infer_backend_from_snapshot, save_progress, BackendCheckResult,
    Sidecar, SnapshotBackend, SnapshotMeta,
};
pub use snapshot_format::LedgerStateSnapshot;
pub use substates::{CertSubState, ConsensusSubState, EpochSubState, GovSubState, UtxoSubState};

use crate::plutus::SlotConfig;
use crate::utxo::UtxoSet;
use crate::utxo_diff::DiffSeq;
#[cfg(test)]
use dugite_primitives::block::Block;
use dugite_primitives::block::{Point, Tip};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::leios::LeiosPoint;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::{
    Anchor, Constitution, DRep, GovActionId, ProposalProcedure, Rational, Relay, Voter,
    VotingProcedure,
};
use dugite_primitives::value::Lovelace;
use imbl::HashMap as ImblHashMap;
use imbl::HashSet as ImblHashSet;
use imbl::OrdMap as ImblOrdMap;
use imbl::OrdSet as ImblOrdSet;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tracing::{debug, info, trace, warn};

/// Total ADA supply (45 billion ADA = 45 * 10^15 lovelace)
pub const MAX_LOVELACE_SUPPLY: u64 = 45_000_000_000_000_000;

/// Maximum allowed snapshot file size (10 GiB).
/// Prevents OOM from loading maliciously crafted or corrupted snapshot files.
pub const MAX_SNAPSHOT_SIZE: usize = 10 * 1024 * 1024 * 1024;

/// Controls whether `apply_block()` re-evaluates Plutus scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockValidationMode {
    /// Full Phase-1 + Phase-2 Plutus evaluation for new network blocks.
    /// Rejects the block if the `is_valid` flag doesn't match the actual
    /// script evaluation result (`ValidationTagMismatch`).
    ValidateAll,
    /// Trust the block producer's `is_valid` flag without re-evaluating scripts.
    /// Used for ImmutableDB replay, Mithril import, rollback replay, and self-forged blocks.
    ApplyOnly,
}

fn default_update_quorum() -> u64 {
    5 // Mainnet default: 5 out of 7 genesis delegates
}

/// The complete ledger state, decomposed into component sub-states for granular borrowing.
///
/// Serialization goes through `LedgerStateSnapshot` (see `snapshot_format.rs`).
/// Do NOT derive Serialize/Deserialize on this struct directly.
///
/// Large collections (`delegations`, `pool_params`, `reward_accounts`,
/// `governance`, `epoch_blocks_by_pool`) are wrapped in `Arc` for
/// copy-on-write semantics.  Cloning a `LedgerState` is therefore cheap:
/// it only bumps reference counts instead of deep-copying megabytes of
/// data.  Mutations go through `Arc::make_mut()`, which clones the inner
/// collection only when there are other outstanding references.
#[derive(Debug, Clone)]
pub struct LedgerState {
    // ── Component sub-states (independently borrowable) ──────────────
    /// UTxO state: the unspent transaction output set, per-epoch fees, and UTxO diffs.
    pub utxo: UtxoSubState,
    /// Delegation and pool state: credentials, pool registrations, reward accounts.
    pub certs: CertSubState,
    /// Conway governance state: proposals, votes, DReps, constitutional committee.
    pub gov: GovSubState,
    /// Consensus-layer state: nonces, block production counters, opcert tracking.
    pub consensus: ConsensusSubState,
    /// Epoch-level state: snapshots, treasury/reserves, protocol parameters.
    pub epochs: EpochSubState,
    /// The header states of the last k blocks, see [`Self::header_history`]. Built
    /// by block apply; never in a snapshot, a comparison or a delta.
    pub(crate) header_history: Option<header_state::HeaderHistory>,

    // ── Coordination (immutable config or cross-cutting bookkeeping) ──
    /// Current tip of the chain
    pub tip: Tip,
    /// Current era
    pub era: Era,
    /// Pending era transition detected from the block stream.
    /// Set when `block.era > self.era` during `apply_block`.
    /// Consumed by the node layer to update the consensus-level `EraHistory`.
    /// `(previous_era, new_era, transition_epoch)`.
    pub pending_era_transition: Option<(Era, Era, EpochNo)>,
    /// The epoch each era the ledger has crossed INTO started in, ascending:
    /// `(era, first_epoch)`. Recorded when a block moves the ledger to a later
    /// era, never for the era the chain began in (a genesis ledger has no
    /// transition into it), and kept in the snapshot. Haskell persists the
    /// bound of every past era in the `HardForkState` telescope (`Past`
    /// carries `pastStart`/`pastEnd`), so they survive restart and rollback
    /// with the ledger state; this is that record for dugite's HFC era
    /// history (#1323). An import takes the bounds of the snapshot's telescope
    /// (#2142), those of epoch 0 apart, which follow from the configuration as on
    /// a chain synced from genesis. Unlike [`Self::pending_era_transition`], which a later
    /// transition overwrites, nothing is lost when many blocks apply between
    /// two looks (startup replay, rollback re-apply).
    pub era_starts: Vec<(Era, EpochNo)>,
    /// How many blocks of the tip's epoch lie at or after its voting deadline
    /// (Haskell `shelleyAfterVoting`, `Shelley/Ledger/Ledger.hs` L299-310). A hard
    /// fork by protocol version is known once there are k of them.
    ///
    /// `None` is not 0: the number is unknown. A 0 there would refuse the first block
    /// of the next hard fork. It is known again from the next epoch on. This is only a
    /// safeguard: genesis sets the count, an import takes it from Haskell's state, and a
    /// snapshot of a version without it is refused.
    pub blocks_after_voting: Option<u32>,
    /// The endorser block that the last block announces (`lsLastEbAnnouncement`, cardano-ledger
    /// 12.0.1). `None` before Dijkstra.
    pub last_eb_announcement: Option<EbAnnouncement>,
    /// Current epoch
    pub epoch: EpochNo,
    /// Shelley epoch length in slots
    pub epoch_length: u64,
    /// Number of Byron epochs before the Shelley hard fork.
    /// Total Byron slots = byron_epoch_length * shelley_transition_epoch.
    pub shelley_transition_epoch: u64,
    /// Byron epoch length in slots (10 * k). 0 = mainnet default (21600).
    pub byron_epoch_length: u64,
    /// Slot configuration for Plutus time conversion
    pub slot_config: SlotConfig,
    /// Shelley genesis hash (used for initial nonce state)
    pub genesis_hash: Hash32,
    /// Genesis delegates: genesis_key_hash (28 bytes) -> (delegate_key_hash (28 bytes), vrf_key_hash (32 bytes)).
    ///
    /// Loaded from the Shelley genesis file and mutated by `Certificate::GenesisKeyDelegation`
    /// (Shelley-era only; Conway removed the cert type). Used for BFT overlay
    /// schedule validation during early Shelley era (when d > 0).
    pub genesis_delegates: HashMap<Hash28, (Hash28, Hash32)>,
    /// Pending (not-yet-matured) genesis-delegate changes: `(maturity_slot,
    /// genesis_key_hash)` -> `(delegate_key_hash, vrf_key_hash)`.
    ///
    /// Haskell's `dsFutureGenDelegs`: a `Certificate::GenesisKeyDelegation`
    /// does NOT update `genesis_delegates` immediately — it enqueues here
    /// with `maturity_slot = cert_slot + stability_window_3kf`
    /// (`stabilityWindow = ceil(3k/f)`, NOT doubled — see
    /// `eras::common::enqueue_genesis_key_delegations`). Entries are moved
    /// into `genesis_delegates` by `eras::common::adopt_matured_genesis_delegs`
    /// once `maturity_slot <= current_slot`, called every block (Haskell's
    /// `adoptGenesisDelegs` runs at TICK, not just epoch boundaries).
    /// See issue #804.
    pub future_gen_delegs: HashMap<(u64, Hash28), (Hash28, Hash32)>,
    /// Byron's `UPI.State` (update-proposal system) + `DI.State` (heavyweight
    /// delegation) — the two `ChainValidationState` fields Byron carries
    /// beyond the UTxO set (issue #1084). Always present; default-empty on a
    /// Shelley-from-genesis network (no Byron era to seed it), seeded from
    /// Byron genesis otherwise, and inert (never mutated) after the Byron
    /// era ends. See `crate::eras::byron::ByronSubState`.
    pub byron: crate::eras::byron::ByronSubState,
    /// Quorum for pre-Conway protocol parameter updates (from Shelley genesis)
    pub update_quorum: u64,
    /// `TestXHardForkAtEpoch` triggers (cardano-node `TriggerHardForkAtEpoch`):
    /// era -> the epoch it starts in. An era with no entry follows the
    /// protocol-version rule. Config, not chain state: never persisted, and
    /// re-applied from the node config on every start.
    pub hard_fork_triggers: std::collections::BTreeMap<Era, u64>,
    /// The network this node is running on (mainnet, testnet, etc.).
    ///
    /// Used for unconditional output/withdrawal address network checks during
    /// Phase-1 validation (Haskell's `Globals.networkId`).  Not persisted in
    /// snapshots — set from genesis/config at node startup.
    pub node_network: Option<dugite_primitives::network::NetworkId>,
    /// The network's `ProtocolMagicId` (Byron genesis `protocolConsts.protocolMagic`,
    /// == Shelley genesis `networkMagic` — one value for the whole chain).
    ///
    /// Used ONLY to build the domain-separation "sign tag" for Byron
    /// signature verification (issue #1092, design doc §1.2/§1.3) — Byron's
    /// `Cardano.Crypto.Signing.Tag::signTag` always uses the CONFIG's magic,
    /// canonically re-serialized, never any header-carried bytes. This is
    /// deliberately NOT `node_network` above: that field is the coarse
    /// address-header `NetworkId` (Mainnet=1/Testnet=0), which cannot
    /// distinguish preprod (magic 1) from preview (magic 2). Not persisted
    /// in snapshots — set from genesis/config at node startup, same as
    /// `node_network`.
    pub network_magic: u64,
    /// Randomness stabilisation window: ceiling(4k/f) for Conway+.
    pub randomness_stabilisation_window: u64,
    /// Stability window: ceiling(3k/f) for Alonzo/Babbage (per Haskell erratum 17.3).
    pub stability_window_3kf: u64,
    /// Security parameter k — maximum rollback depth.
    /// Not persisted in snapshots; set from genesis config at startup.
    pub security_param: u64,
    /// For how many slots a KES key lasts, from the genesis; not in snapshots. See
    /// [`Self::leios_max_key_age`].
    pub kes_key_lifetime: u64,
    /// Conway genesis initialization data (needed by era-transition rules).
    /// Populated from conway-genesis.json at node startup; not persisted in snapshots.
    pub conway_genesis_init: Option<crate::eras::ConwayGenesisInit>,
    /// The Dijkstra genesis, applied by the translation into that era. From the node's
    /// configuration at startup; not persisted in snapshots.
    pub dijkstra_genesis: Option<Arc<dugite_primitives::genesis::DijkstraGenesis>>,
    /// Maximum total lovelace supply for the network (Haskell `Globals.maxLovelaceSupply`,
    /// from `ShelleyGenesis.sgMaxLovelaceSupply`). Mainnet/preview/preprod all use
    /// 45_000_000_000_000_000; custom devnets may differ. Used to (a) initialize
    /// reserves at genesis and (b) derive `total_stake = max_lovelace_supply − reserves`
    /// in the reward calculation.
    pub max_lovelace_supply: u64,
    /// The genesis configuration last applied by [`Self::apply_genesis_config`].
    /// Not persisted and not part of the fingerprint: it is what
    /// [`Self::adopt_snapshot_state`] re-applies to the snapshot it adopts, so a
    /// rollback gets exactly the configuration the node started with.
    pub genesis_config: Option<Arc<genesis_config::GenesisConfig>>,
    /// One-shot phase-2 time-translation horizon for the NEXT `apply_block`
    /// call (#733 corrections 5/6): the horizon
    /// (`EraHistory::forecast_horizon`) computed by the async
    /// caller at the PRE-block ledger tip, set under the same write lock as
    /// the apply (deterministic — never resolved via `try_read` inside
    /// apply). Consumed (`take()`) by `apply_block`. `None` ⇒ the
    /// apply-time horizon check is skipped (warn-only) — never a false
    /// fatality. Not persisted in snapshots (per-block transient).
    pub phase2_apply_horizon: Option<u64>,
    /// The endorser blocks that blocks certify, see [`Self::set_endorser_blocks`].
    pub(crate) endorser_blocks: Option<Arc<dyn crate::eras::endorser_block::EndorserBlockSource>>,
}

/// Pending reward update matching Haskell's RUPD structure.
///
/// Computed at one epoch boundary and applied at the next. Contains:
/// - Per-account rewards to credit
/// - Treasury increase (tau cut + undistributed)
/// - Reserves decrease (monetary expansion)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PendingRewardUpdate {
    /// Rewards to add to each registered stake credential's reward account.
    pub rewards: HashMap<Hash32, Lovelace>,
    /// Credentials whose aggregated reward is NEGATIVE, as magnitudes.
    ///
    /// Haskell's `Reward` amount is a `Coin` (an `Integer`). A pool's leader
    /// reward goes negative when `totalStake = maxSupply <-> casReserves` does
    /// (reserves above the supply — a state no conserved ledger reaches, but
    /// the ImpSpec corpus does). `applyRUpdFiltered` then either
    ///
    /// * hits `compactCoinOrError` on a REGISTERED credential's negative
    ///   aggregate (`aggregateCompactRewards`) — an `error`, i.e. a fatal
    ///   exception; or
    /// * adds an UNREGISTERED credential's negative aggregate to the treasury
    ///   through `frTotalUnregistered`.
    ///
    /// Not persisted (`#[serde(skip)]`): the update is computed and applied
    /// within one epoch boundary, so a persisted snapshot never carries one
    /// (the persisted `pending_reward_update` path exists only for snapshots
    /// older than that change), and leaving it out keeps the snapshot format
    /// byte-identical.
    #[serde(skip)]
    pub negative_rewards: HashMap<Hash32, u64>,
    /// Credentials with any NEGATIVE delivered reward entry (magnitude of the
    /// most negative), even when their sum is not negative: Haskell's
    /// `aggregateCompactRewards` runs `compactCoinOrError` per entry, so a
    /// registered one is fatal. Not persisted, for the same reason as above.
    #[serde(skip)]
    pub negative_entries: HashMap<Hash32, u64>,
    /// Total treasury increase (tau cut + undistributed rewards).
    pub delta_treasury: u64,
    /// Signed reserves adjustment (Haskell `RewardUpdate.deltaR`, a signed
    /// `DeltaCoin`/`Integer`). Positive means reserves DECREASE (the normal
    /// monetary-expansion case); negative means reserves INCREASE — this
    /// happens in a degraded/low-block epoch where `epoch_fees` exceeds
    /// `treasury_cut + total_distributed`, and Haskell's `applyRUpdFiltered`
    /// credits the difference back to reserves via `addDeltaCoin`. See
    /// issue #796. `i128` (not `u64`) so the sign can be represented; the
    /// magnitude never exceeds the max lovelace supply, well within range.
    pub delta_reserves: i128,
    /// Haskell `RewardUpdate.nonMyopic` — the `NonMyopic` record this boundary
    /// produces, already folded through `updateNonMyopic` (decay the previous
    /// epoch's history, combine with this epoch's likelihoods, re-key to this
    /// epoch's pool set, and stamp the frozen reward pot).
    ///
    /// ```haskell
    /// data RewardUpdate = RewardUpdate
    ///   { deltaT :: !DeltaCoin, deltaR :: !DeltaCoin
    ///   , rs :: !(Map (Credential 'Staking) (Set Reward))
    ///   , deltaF :: !DeltaCoin, nonMyopic :: !NonMyopic }
    /// ```
    ///
    /// Carried on the reward update rather than written directly to the epoch
    /// state because upstream does the same: `startStep` computes
    /// `newLikelihoods` and stashes the OLD `nonMyopic` in the `RewardSnapShot`,
    /// and `completeRupd` produces the merged record. Both halves travel
    /// together to the point of application.
    pub non_myopic: non_myopic::NonMyopic,
    /// `rs` — Haskell `RewardUpdate.rs :: Map (Credential Staking) (Set
    /// Reward)`, the UNAGGREGATED per-source reward entries. WIRE-ONLY
    /// (#1071): `Self::rewards` above is what `apply_pending_reward_update`
    /// actually credits (the aggregated per-credential total, which is the
    /// only form consensus needs), so this is `#[serde(skip)]` — it is never
    /// persisted and costs nothing on the path that matters. Populated by
    /// `compute_reward_update`'s one true implementation so the N2C
    /// `Complete` arm's `rs` field is never a second, independently
    /// maintained copy of the aggregation logic.
    #[serde(skip)]
    pub raw_rewards: HashMap<Hash32, Vec<crate::state::reward_pulser::RewardEntry>>,
}

// ── Governance proposal priority forest types ─────────────────────────
//
// Per Haskell `Cardano.Ledger.Conway.Governance.Proposals`:
//   Proposals { pProps, pRoots :: GovRelation PRoot, pGraph :: GovRelation PGraph }
//
// Each governance purpose (PParam, HardFork, Committee, Constitution) maintains
// a tree of proposals rooted at the last enacted action.  This enables O(k)
// descendant removal for both expiry and sibling cleanup after enactment.

/// Parent-child edges for a proposal node within a governance purpose tree.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PEdges {
    /// Parent proposal ID (None if this proposal is a direct child of the root).
    pub parent: Option<GovActionId>,
    /// Direct children — proposals whose `prev_action_id` points to this one.
    pub children: ImblOrdSet<GovActionId>,
}

/// Root of a governance purpose tree — tracks the last enacted action and its
/// direct children (proposals whose `prev_action_id` matches the root).
///
/// Matches Haskell's `PRoot { prRoot, prChildren }`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PRoot {
    /// Last enacted GovActionId for this purpose (None = genesis / no enactment yet).
    pub root: Option<GovActionId>,
    /// Direct children of the root (proposals whose `prev_action_id == root`).
    pub children: ImblOrdSet<GovActionId>,
}

/// Per-purpose DAG of proposal parent-child relationships for non-root proposals.
///
/// Matches Haskell's `PGraph { unPGraph :: Map (GovPurposeId p) PEdges }`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PGraph {
    /// Map from proposal ID to its edges (parent + children).
    pub nodes: ImblHashMap<GovActionId, PEdges>,
}

/// One value per governance purpose (4 purposes).
///
/// Mirrors Haskell's `GovRelation f` which holds one `f` per `GovActionPurpose`:
///   0 = PParamUpdate, 1 = HardForkInitiation, 2 = Committee (shared by
///   NoConfidence + UpdateCommittee), 3 = Constitution.
///
/// `TreasuryWithdrawals` and `InfoAction` have no purpose tree.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GovRelation<T: Default> {
    /// ParameterChange proposals.
    pub pparam: T,
    /// HardForkInitiation proposals.
    pub hard_fork: T,
    /// Committee-purpose proposals (NoConfidence + UpdateCommittee share this).
    pub committee: T,
    /// NewConstitution proposals.
    pub constitution: T,
}

impl<T: Default> GovRelation<T> {
    /// Access the value for a governance purpose by tag.
    ///
    /// Tags match `gov_action_purpose_tag()`: 0=PParam, 1=HardFork, 2=Committee, 3=Constitution.
    ///
    /// # Panics
    /// Panics if `purpose > 3`.
    pub fn get(&self, purpose: u8) -> &T {
        match purpose {
            0 => &self.pparam,
            1 => &self.hard_fork,
            2 => &self.committee,
            3 => &self.constitution,
            _ => panic!("invalid governance purpose tag: {purpose}"),
        }
    }

    /// Mutable access to the value for a governance purpose by tag.
    ///
    /// # Panics
    /// Panics if `purpose > 3`.
    pub fn get_mut(&mut self, purpose: u8) -> &mut T {
        match purpose {
            0 => &mut self.pparam,
            1 => &mut self.hard_fork,
            2 => &mut self.committee,
            3 => &mut self.constitution,
            _ => panic!("invalid governance purpose tag: {purpose}"),
        }
    }
}

/// Conway-era governance state (CIP-1694)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GovernanceState {
    /// Registered DReps: credential -> DRepState.
    ///
    /// This map contains ALL currently-registered DReps — entries are added by
    /// `RegDRep` certificates and removed by `UnregDRep` certificates.  It does
    /// NOT shrink when a DRep becomes inactive due to `drep_activity` expiry;
    /// inactive DReps are merely flagged `active = false` at each epoch boundary
    /// (matching Haskell's `vsDReps` map semantics).
    ///
    /// Use [`GovernanceState::active_drep_count`] to obtain the count of DReps
    /// whose activity flag is still `true` (i.e. those that contribute voting
    /// power and that external tools like Koios report as "registered").
    pub dreps: ImblHashMap<Hash32, DRepRegistration>,
    /// Vote delegations: stake credential hash -> DRep
    pub vote_delegations: ImblHashMap<Hash32, DRep>,
    /// Constitutional committee: cold credential -> hot credential
    pub committee_hot_keys: ImblHashMap<Hash32, Hash32>,
    /// Committee member expiration epochs (cold credential -> expiration epoch)
    pub committee_expiration: ImblHashMap<Hash32, EpochNo>,
    /// Resigned committee members
    pub committee_resigned: ImblHashMap<Hash32, Option<Anchor>>,
    /// Script-type cold committee credentials (credential_type = 1 for N2C queries).
    /// Populated from CommitteeHotAuth and CommitteeColdResign certificates when the cold
    /// credential is a Credential::Script variant.  Used to correctly set cold_credential_type
    /// in GetCommitteeState responses without changing the Hash32-keyed committee maps.
    pub script_committee_credentials: ImblHashSet<Hash32>,
    /// Script-type hot committee credentials (hot_credential_type = 1 for N2C queries).
    /// Populated from CommitteeHotAuth certificates when the hot credential is a
    /// Credential::Script variant.  Maps cold_credential_hash -> hot_credential_hash for
    /// script hot keys, so a re-authorization with a key hot key correctly removes the entry.
    /// Used to correctly set hot_credential_type in GetCommitteeState responses.
    pub script_committee_hot_credentials: ImblHashSet<Hash32>,
    /// Active governance proposals indexed by GovActionId
    pub proposals: ImblOrdMap<GovActionId, ProposalState>,
    /// Votes cast, indexed by action ID for efficient ratification lookup.
    ///
    /// Inner map is keyed by `Voter` (O(log n) insert, inherently last-vote-wins),
    /// matching Haskell's `Map voter Vote`. See #782-class perf note: this used to
    /// be a `Vec<(Voter, VotingProcedure)>` with a linear `find` for last-wins,
    /// which collapsed to O(n^2) on actions with hundreds of thousands of votes.
    pub votes_by_action: ImblOrdMap<GovActionId, ImblOrdMap<Voter, VotingProcedure>>,
    /// Proposal forest roots: last enacted action per governance purpose + direct children.
    ///
    /// Per Haskell `pRoots :: GovRelation PRoot`.  Each of the 4 purposes tracks the
    /// last enacted `GovActionId` (the root) and proposals whose `prev_action_id`
    /// matches that root.  Used for O(1) sibling lookups during enactment.
    pub proposal_roots: GovRelation<PRoot>,
    /// Proposal forest graph: parent-child edges per governance purpose for non-root proposals.
    ///
    /// Per Haskell `pGraph :: GovRelation PGraph`.  Proposals deeper than one level
    /// (i.e. their `prev_action_id` points to another proposal rather than the enacted
    /// root) are tracked here.  Used for O(k) descendant collection during removal.
    pub proposal_graph: GovRelation<PGraph>,
    /// Total DRep registrations count (including deregistered)
    pub drep_registration_count: u64,
    /// Total proposals submitted
    pub proposal_count: u64,
    /// Current constitution (set by NewConstitution governance action)
    pub constitution: Option<Constitution>,
    /// Whether the committee is in a no-confidence state (dissolved by NoConfidence action)
    pub no_confidence: bool,
    /// Committee quorum threshold (from genesis or UpdateCommittee action)
    /// This is the fraction of active CC members that must vote Yes to approve.
    pub committee_threshold: Option<Rational>,
    /// Last enacted governance action IDs per purpose (for prev_action_id chain validation).
    /// Matches Haskell's `GovRelation StrictMaybe` / `ensPrevGovActionIds`.
    pub enacted_pparam_update: Option<GovActionId>,
    pub enacted_hard_fork: Option<GovActionId>,
    pub enacted_committee: Option<GovActionId>,
    pub enacted_constitution: Option<GovActionId>,
    /// Last ratification results (from most recent epoch transition).
    /// Used by GetRatifyState (N2C query tag 32).
    pub last_ratified: Vec<(GovActionId, ProposalState)>,
    pub last_expired: Vec<GovActionId>,
    pub last_ratify_delayed: bool,
    /// Number of "dormant epochs" accumulated since the start of the Conway era.
    ///
    /// Per Haskell `vsNumDormantEpochs` (Conway.Rules.Epoch, `updateNumDormantEpochs`):
    /// an epoch is "dormant" if there were no active governance proposals at the epoch
    /// boundary (i.e. `proposals` was empty during that epoch).  The dormant count is
    /// baked into `DRepRegistration::drep_expiry` at registration/vote time via
    /// `compute_drep_expiry()`, so it is NOT subtracted again at activity-check time.
    ///
    pub num_dormant_epochs: u64,
    /// DRep voting power snapshot captured at each epoch boundary (the "mark" snapshot).
    ///
    /// Maps DRep credential hash → total delegated stake (lovelace).  Only active DReps
    /// (those whose `active` flag is `true`) appear in this map.
    ///
    /// Per Haskell `reDRepDistr` in `Conway.Rules.Epoch`, DRep voting power used during
    /// ratification is measured against the snapshot taken at the *start* of the current
    /// epoch, not the live state.  This prevents mid-epoch stake movements from
    /// affecting in-flight governance ratification.
    ///
    /// Haskell `cgsDRepPulsingState` — the frozen DRep pulser (#988).
    ///
    /// Captured at epoch boundary E and consumed at boundary E+1, so proposals
    /// and votes submitted during epoch E are not considered for ratification
    /// until E+1→E+2. It carries BOTH halves of `DRComplete`: the frozen inputs
    /// RATIFY ran over, and the decision it reached.
    ///
    /// `None` before the first Conway boundary of a chain. Since #988 step 2
    /// that means nothing ratifies, matching Haskell's `Default` of
    /// `DRComplete def def` — never a fall back to live state, which is #903's
    /// bug with an extra step.
    ///
    /// Replaced five separately-`Option`al fields; see [`DRepPulsingState`].
    pub drep_pulsing_state: Option<DRepPulsingState>,
    /// Haskell `cgsFuturePParams` (#977). See [`FuturePParams`] — this feeds
    /// the ledger-view FORECAST, not only the `GetGovState` query.
    pub future_pparams: FuturePParams,
}

/// Haskell `FuturePParams` — the protocol parameters that will be in force at
/// the next epoch boundary, insofar as they are yet known (#977).
///
/// Not a convenience cache, and not only a query field. Its two readers
/// upstream are `nextEpochPParams` at the boundary and — the reason this
/// matters — `Conway.Rules.Tickf`, ouroboros-consensus's ledger-view FORECAST
/// path used to validate headers AHEAD of the ledger tip:
///
/// ```haskell
/// pure $! nes {nesPd = pd'}
///   & newEpochStateGovStateL . curPParamsGovStateL  .~ nextEpochPParams govState
///   & newEpochStateGovStateL . prevPParamsGovStateL .~ (govState ^. curPParamsGovStateL)
///   & newEpochStateGovStateL . futurePParamsGovStateL .~ NoPParamsUpdate
/// ```
///
/// Praos's `LedgerView` is `{lvPoolDistr, lvMaxHeaderSize, lvMaxBodySize,
/// lvProtocolVersion}` and the last three come from those `curPParams`, so a
/// node that does not model this validates next-epoch headers against THIS
/// epoch's size limits and protocol version — divergent the moment a
/// `ParameterChange` or `HardForkInitiation` enacts.
///
/// # Lifecycle — three writers
///
/// * `EPOCH` sets `PotentialPParamsUpdate Nothing` **unconditionally** at every
///   boundary, whatever enacted.
/// * `predictFuturePParams` runs on every non-boundary tick and upgrades
///   `Nothing` to `Just pp` when the pulser's `rsEnacted` contains a
///   `ParameterChange` or `HardForkInitiation`.
/// * `solidifyFuturePParams` runs on every block from
///   `firstSlotNextEpoch - 2 * stabilityWindow` onward, collapsing
///   `Potential Nothing -> No` and `Potential (Just pp) -> Definite pp`. That
///   is deliberately early so, per upstream's comment, "HFC has the new
///   EnactState available 6k/f slots before the end of the epoch".
///
/// # Wire format
///
/// Verified against real preview epoch-1259 bytes by `dugite-serialization`'s
/// `decode_future_pparams`:
///
/// ```text
/// NoPParamsUpdate            -> array(1) [0]
/// DefinitePParamsUpdate pp   -> array(2) [1, pp]
/// PotentialPParamsUpdate m   -> array(2) [2, <array(0) | array(1) [pp]>]
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub enum FuturePParams {
    /// Nothing will change at the next boundary.
    #[default]
    NoPParamsUpdate,
    /// A change is GUARANTEED to be adopted. Only reachable after `solidify`,
    /// i.e. within `2 * stabilityWindow` of the epoch end.
    DefinitePParamsUpdate(Box<ProtocolParameters>),
    /// A change may still be adopted; `None` means "nothing proposed so far".
    /// This is the state for the early part of every epoch.
    PotentialPParamsUpdate(Option<Box<ProtocolParameters>>),
}

impl FuturePParams {
    /// Haskell `solidifyFuturePParams` — collapse a potential update into a
    /// definite one, or into nothing.
    ///
    /// ```haskell
    /// solidifyFuturePParams = \case
    ///   PotentialPParamsUpdate Nothing   -> NoPParamsUpdate
    ///   PotentialPParamsUpdate (Just pp) -> DefinitePParamsUpdate pp
    ///   fpp                              -> fpp
    /// ```
    pub fn solidify(&mut self) {
        *self = match std::mem::take(self) {
            FuturePParams::PotentialPParamsUpdate(None) => FuturePParams::NoPParamsUpdate,
            FuturePParams::PotentialPParamsUpdate(Some(pp)) => {
                FuturePParams::DefinitePParamsUpdate(pp)
            }
            other => other,
        };
    }

    /// Haskell `knownFuturePParams` — parameters only when their adoption is
    /// already guaranteed.
    pub fn known(&self) -> Option<&ProtocolParameters> {
        match self {
            FuturePParams::DefinitePParamsUpdate(pp) => Some(pp),
            _ => None,
        }
    }

    /// Haskell `nextEpochPParams govState` — the parameters that will be in
    /// force after the next boundary, falling back to the current ones.
    ///
    /// Only a DEFINITE update counts (cardano-ledger
    /// `95b369053fd32422695a81fb7d5289d6dd35eee2`, `State/Governance.hs`
    /// L121-134: `nextEpochPParams = fromSMaybe cur . nextEpochUpdatedPParams`,
    /// `nextEpochUpdatedPParams = maybeToStrictMaybe . knownFuturePParams`,
    /// and `knownFuturePParams` is `Just` for `DefinitePParamsUpdate` alone).
    /// A `PotentialPParamsUpdate`, `Just` or not, yields the current ones.
    ///
    /// This is the term the ledger-view FORECAST reads.
    pub fn next_epoch_pparams<'a>(
        &'a self,
        current: &'a ProtocolParameters,
    ) -> &'a ProtocolParameters {
        match self {
            FuturePParams::DefinitePParamsUpdate(pp) => pp,
            _ => current,
        }
    }
}

/// The **completed DRep pulser result** — Haskell `DRComplete (PulsingSnapshot,
/// RatifyState)` (#988).
///
/// # Why this exists
///
/// Haskell's `DRepPulsingState` is created fresh at each epoch boundary by
/// `setFreshDRepPulsingState`, computes incrementally through the epoch, and is
/// consumed by RATIFY at the NEXT boundary. dugite had the frozen *inputs*
/// (`PulsingSnapshot`, #903) but never the frozen *result*, which cost two
/// separate divergences:
///
/// * `GetRatifyState` (LSQ tag 32) is `queryRatifyState = snd .
///   finishedPulserState` upstream — the CURRENT epoch's pulser result, i.e.
///   what **will** enact at the next boundary. dugite answered with what
///   **did** enact at the last one: one boundary stale, the same shape and
///   direction as #922 / #950 / #966.
/// * `predictFuturePParams` (#977) reads `rsEnacted` and
///   `ensCurPParams (rsEnactState …)` from the pulser mid-epoch, which is
///   simply unavailable without it.
///
/// # dugite does NOT need incremental pulsing
///
/// Both `DRepPulsingState` constructors encode as `DRComplete`, and the
/// `DRPulsing` arm **forces `finishDRepPulser` before encoding**:
///
/// ```haskell
/// encCBOR (DRComplete x y) = encode (Rec DRComplete !> To x !> To y)
/// encCBOR x@(DRPulsing (DRepPulser {})) = encode (Rec DRComplete !> To snap !> To ratstate)
///   where (snap, ratstate) = finishDRepPulser x
/// ```
///
/// Every reader — `queryProposals`, `queryDRepStakeDistr`, `queryRatifyState`,
/// `predictFuturePParams` — goes through the same forcing, and `Default` is
/// `DRComplete def def`. A partially-pulsed state is therefore never
/// observable: the pulsing is a performance device that spreads an
/// O(accounts) computation across the epoch, carrying no semantics. What must
/// be modelled is the completed result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PulsedRatifyState {
    /// The boundary this was computed at — it describes the ratification that
    /// will be APPLIED at the following boundary.
    pub computed_at_epoch: EpochNo,
    /// `rsEnacted` — the actions that will enact, in enactment order.
    pub enacted: Vec<GovActionId>,
    /// `rsExpired`.
    pub expired: Vec<GovActionId>,
    /// `rsDelayed` — whether a delaying action is among them.
    pub delayed: bool,
    /// `ensCurPParams (rsEnactState …)` — the protocol parameters that result
    /// once `enacted` has been applied. This is the term `predictFuturePParams`
    /// needs (#977), and the reason the whole ratification is run rather than
    /// only its accept/reject verdicts.
    pub cur_pparams: ProtocolParameters,
    /// Whether any enacted action is a `ParameterChange` or
    /// `HardForkInitiation` — Haskell `hasChangesToPParams`, the guard that
    /// decides whether `futurePParams` becomes `Just` or stays `Nothing`.
    pub has_pparams_changes: bool,
    /// The remaining `rsEnactState` terms, AFTER this plan's enactments.
    ///
    /// See [`EnactedGovTerms`] — these are the same self-inclusive projection
    /// [`Self::cur_pparams`] already is, for the governance fields rather than
    /// the protocol parameters.
    pub enact_state: EnactedGovTerms,
}

/// `rsEnactState`'s governance terms as they stand AFTER the plan's own
/// enactments have been applied.
///
/// # Why these cannot be read from live state
///
/// RATIFY threads ONE `EnactState` through the ENACT rule and returns it inside
/// the `RatifyState` it produces (`Conway/Rules/Ratify.hs`, `ratifyTransition`):
///
/// ```haskell
/// newEnactState <- trans @(EraRule "ENACT" era) $
///                    TRC ((), rsEnactState, EnactSignal gasId govAction)
/// let st' = st & rsEnactStateL .~ newEnactState
///              & rsEnactedL %~ (Seq.:|> gas)
/// trans @(ConwayRATIFY era) $ TRC (env, st', RatifySignal sigs)
/// ```
///
/// so the returned `rsEnactState` is the pulser's seed PLUS the cumulative
/// effect of every action in its own `rsEnacted`. `ensCommittee`,
/// `ensConstitution` and `ensPrevGovActionIds` are therefore ONE BOUNDARY AHEAD
/// of the governance state they were seeded from: an action that enacts at the
/// E→E+1 boundary is already visible here during epoch E.
///
/// Measured on preprod, which is the reason this is a stored field and not a
/// live read at the point of use. `cardano-streamer` prints this record at the
/// first block of each epoch; its `prevGovActionIds` carries the `PParamUpdate`
/// root from epoch **179** and the `HardFork` root from epoch **180**, while the
/// live governance state only gains them at 180 and 181 respectively — the
/// hard fork's protocol version does not reach `cgsCurPParams` until 181.
/// Reading live state here would be correct in every epoch that enacts nothing
/// and wrong in every epoch that enacts something, which is the failure shape
/// of #977 and #1071: the interesting value occupies a phase, so a reader that
/// samples the boring one agrees almost always.
///
/// # Why it is captured rather than recomputed
///
/// It is filled in by `compute_pulsed_ratify_state`, from the state its own dry
/// run produced — the clone that `ratify_proposals_impl` has already applied
/// every enactment to. Nothing is re-derived and there is no second copy of
/// `enactGovAction` to drift (#985's N-copies trap). Recomputing at the point of
/// use would additionally be wrong: the dump point is one block past the
/// boundary, and the DRep and SPO terms that decide ratification have moved by
/// then.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EnactedGovTerms {
    /// `ensCommittee`'s membership — cold credential → expiry epoch.
    ///
    /// Keyed by `Credential::to_typed_hash32`, so the credential's KIND is
    /// recoverable from the key itself: bytes `[..28]` are the hash and byte
    /// `[28]` is `0x01` for a script and `0x00` for a key. Consumers that
    /// render the credential (`keyHash-…` / `scriptHash-…`) must read that byte
    /// rather than consult a second set — which is the defect the `drepDistr`
    /// key carried until it was corrected against real oracle output.
    pub committee_expiration: ImblHashMap<Hash32, EpochNo>,
    /// `ensCommittee`'s quorum threshold. `None` is `SNothing` — no committee.
    pub committee_threshold: Option<Rational>,
    /// `ensConstitution`.
    pub constitution: Option<Constitution>,
    /// `ensPrevGovActionIds` — the four governance-purpose roots.
    pub prev_gov_action_ids: GovRelation<Option<GovActionId>>,
}

/// Haskell `VotingStakePoolDistr` (`Conway/Governance/Internal.hs` L705-713):
/// the SPO voting stake, "unlike the Stake pool distribution used for leader
/// election, this one also includes proposals deposits".
///
/// A separate type so that it cannot be mistaken for the mark/set/go pool
/// stake: nothing outside the DRep pulser and the queries that report the
/// pulser may read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VotingStakePoolDistr {
    /// `vspdIndividualStake`: every pool with at least one delegator at SNAP.
    pub individual: ImblOrdMap<Hash28, u64>,
    /// `vspdTotalVotingStake`, the denominator before abstentions. A
    /// `NonZero Coin` upstream, so never 0. Not always the sum of
    /// `individual`: a distribution without active stake is seeded with 1 and
    /// the deposits are added on top.
    pub total: u128,
}

impl Default for VotingStakePoolDistr {
    fn default() -> Self {
        Self {
            individual: ImblOrdMap::new(),
            total: 1,
        }
    }
}

/// Frozen ratification inputs captured at epoch boundary E.
///
/// Consumed by `ratify_proposals()` at boundary E+1 so that proposals/votes
/// submitted during epoch E are not considered until the following boundary.
/// Analogous to Haskell's `DRepPulsingState` snapshot fields (`dpProposals`,
/// `dpCommitteeState`, `dpEnactState`, etc.).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PulsingSnapshot {
    /// Proposals active at snapshot time.
    pub proposals: ImblOrdMap<GovActionId, ProposalState>,
    /// Votes indexed by action ID at snapshot time.
    pub votes_by_action: ImblOrdMap<GovActionId, ImblOrdMap<Voter, VotingProcedure>>,
    /// Committee hot key authorizations (cold → hot) at snapshot time.
    pub committee_hot_keys: ImblHashMap<Hash32, Hash32>,
    /// Committee member expiration epochs at snapshot time.
    pub committee_expiration: ImblHashMap<Hash32, EpochNo>,
    /// Resigned committee members at snapshot time.
    pub committee_resigned: ImblHashMap<Hash32, Option<Anchor>>,
    /// Committee quorum threshold at snapshot time.
    pub committee_threshold: Option<Rational>,
    /// Whether the committee was in a no-confidence state at snapshot time.
    pub no_confidence: bool,
    /// Enacted governance action roots at snapshot time (starting point for
    /// `prev_action_id` chain validation during ratification).
    pub enacted_pparam_update: Option<GovActionId>,
    pub enacted_hard_fork: Option<GovActionId>,
    pub enacted_committee: Option<GovActionId>,
    pub enacted_constitution: Option<GovActionId>,
    /// The epoch when this snapshot was captured.
    pub snapshot_epoch: EpochNo,
    /// Treasury pot at snapshot time — Haskell `ensTreasury` (#966).
    ///
    /// `withdrawalCanWithdraw` gates a `TreasuryWithdrawals` action on this
    /// value, and Haskell reads it from the frozen pulser, NOT from live
    /// state. `setFreshDRepPulsingState` seals it at the end of
    /// `epochTransition`:
    ///
    /// ```haskell
    /// dpEnactState = mkEnactState govState & ensTreasuryL .~ epochState ^. treasuryL
    /// ```
    ///
    /// The pulser sealed at boundary N->N+1 is consumed at boundary
    /// N+1->N+2, so RATIFY is structurally blind to the `applyRUpd` credit
    /// landing at the boundary it is running on — it sees the treasury as of
    /// ONE BOUNDARY EARLIER.
    ///
    /// Before this field existed, ratification seeded its cap basis from the
    /// live `epochs.treasury`, which at that point already included the
    /// current boundary's RUPD. A withdrawal that only became affordable at
    /// boundary B would therefore enact at B on dugite and at B+1 on
    /// cardano-node — a chain split, in the accept-early direction.
    pub treasury: u64,
    /// Vote delegations (credential → DRep) at snapshot time.
    ///
    /// Used by `default_spo_vote()` during ratification to determine the
    /// implicit vote for non-voting SPOs, matching Haskell's
    /// `dpDefaultDRepVoteDelegs` captured in the DRep pulser.
    pub vote_delegations: ImblHashMap<Hash32, DRep>,
    /// `psDRepDistr` — DRep voting power, credential → stake.
    ///
    /// Haskell's `finishDRepPulser` computes this with `computeDRepDistr` over
    /// the pulser's own frozen `dpInstantStake` / `dpDRepState` /
    /// `dpProposalDeposits`, and RATIFY consumes it as `reDRepDistr`.
    ///
    /// EVERY REGISTERED DRep with delegated stake appears — `computeDRepDistr`
    /// applies exactly four predicates (`Conway/Governance/DRepPulser.hs`), and
    /// for a `DRepCredential` the only one is `Map.member cred regDReps`. There
    /// is no expiry, no vote and no `drepDelegs` condition. This doc previously
    /// said "only active DReps appear", and the code matched the doc: expiry was
    /// applied HERE instead of at the ratio, so dugite shed entries over time.
    /// Measured on preprod — exact through epoch 186, then 150 of 182 entries
    /// missing by 306, with a dropped DRep reappearing later carrying a LARGER
    /// value, i.e. filtered out rather than destroyed.
    pub drep_distr: ImblHashMap<Hash32, u64>,
    /// `psDRepState` (`dpDRepState`): every registered DRep as it stood at the
    /// freeze, with its expiry, anchor, deposit and delegators.
    ///
    /// RATIFY reads the expiry, at exactly one point: `dRepAcceptedRatio`
    /// (`Conway/Rules/Ratify.hs`) tests it against `reCurrentEpoch`. A boolean
    /// decided at capture would hide which epoch that comparison uses. The
    /// other fields are reported: the pulser goes out whole in `GetGovState`,
    /// so a DRep registered, updated or retired mid-epoch must not show there.
    ///
    /// The stored expiry is `drepExpiry` itself, without the dormant-epoch
    /// refund that `queryDRepState` adds for `GetDRepState`.
    ///
    /// An ORDERED map: the snapshot serialiser writes map fields in iteration
    /// order, and `imbl::HashMap` iterates in hash order.
    pub drep_state: ImblOrdMap<Hash32, DRepRegistration>,
    /// Total stake delegated to `AlwaysNoConfidence` at freeze time.
    pub drep_no_confidence: u64,
    /// Total stake delegated to `AlwaysAbstain` at freeze time.
    pub drep_abstain: u64,
    /// Whether ANY account delegates to `AlwaysNoConfidence` / `AlwaysAbstain`.
    ///
    /// Upstream `psDRepDistr` is a single `Map DRep (CompactForm Coin)` in
    /// which the two predefined DReps are ordinary keys, created by
    /// `Map.insertWith` only when an account actually delegates to one — so an
    /// undelegated predefined DRep is ABSENT, not present-with-zero. dugite
    /// splits the map into a credential-keyed part plus two scalars, and a
    /// scalar cannot distinguish "absent" from "zero"; these two flags carry
    /// that bit so `GetDRepStakeDistr` can reproduce the key set exactly.
    ///
    /// Without them dugite padded every reply with `drep-alwaysAbstain: 0` and
    /// `drep-alwaysNoConfidence: 0` where cardano-node returned `{}` (#994).
    /// Gating on `stake > 0` instead would be wrong in the other direction: a
    /// zero-balance account that delegates its vote creates the key upstream
    /// with a value of zero.
    pub drep_no_confidence_delegated: bool,
    pub drep_abstain_delegated: bool,
    /// `psPoolDistr`, with the total RATIFY divides by: SPO voting stake frozen
    /// at this boundary (new mark plus proposal deposits).
    ///
    /// Persisted because `GetSPOStakeDistr` reports it all epoch, and because it
    /// cannot be rebuilt mid-epoch: the proposals, accounts and pool delegations
    /// it was computed from have moved by then.
    pub pool_distr: VotingStakePoolDistr,
}

impl PulsingSnapshot {
    /// Is this DRep expired, as `dRepAcceptedRatio` judges it?
    ///
    /// Haskell (`Conway/Rules/Ratify.hs`) skips a DRep when
    /// `reCurrentEpoch > drepExpiry`. **BOTH sides of that comparison are
    /// FROZEN.** `reCurrentEpoch` is the pulser's own `dpCurrentEpoch`, set by
    /// `setFreshDRepPulsingState eNo` at capture — it is NOT the epoch RATIFY
    /// runs in. The pulser frozen entering epoch N is consumed at the boundary
    /// entering N+1, and it still compares against N.
    ///
    /// So the comparison epoch is `snapshot_epoch`, with no adjustment. An
    /// earlier version of this method added 1, reasoning that RATIFY runs one
    /// boundary later. That excluded every DRep whose expiry equals the capture
    /// epoch. A non-voting registered DRep counts as **No**, so dropping one
    /// shrinks `dRepAcceptedRatio`'s DENOMINATOR and RAISES the accepted ratio —
    /// the accept-early direction. It enacted a mainnet `TreasuryWithdrawals`
    /// action one boundary before cardano-node (#1089), which then halted the
    /// replay at epoch 577 when a later transaction withdrew the account's true
    /// balance.
    ///
    /// A credential absent from `drep_state` is treated as NOT expired: absence
    /// means the frozen registry had no entry, and a DRep with no registration
    /// never reaches the distribution in the first place.
    pub fn drep_is_expired(&self, cred: &Hash32) -> bool {
        match self.drep_state.get(cred) {
            Some(drep) => self.snapshot_epoch.0 > drep.drep_expiry.0,
            None => false,
        }
    }
}

/// Haskell `DRepPulsingState`, always in its `DRComplete` form (#988).
///
/// ```haskell
/// data DRepPulsingState era
///   = DRPulsing !(DRepPulser era Identity (RatifyState era))
///   | DRComplete !(PulsingSnapshot era) !(RatifyState era)
/// ```
///
/// dugite has no incremental pulsing and does not need it: both constructors
/// encode as `DRComplete`, the `DRPulsing` arm forcing `finishDRepPulser`
/// first, and every reader goes through the same forcing. The pulsing is a
/// performance device that spreads an O(accounts) computation across the epoch
/// and carries no semantics.
///
/// # Why one struct rather than five fields
///
/// dugite reached this shape by accretion — a separate frozen field added each
/// time a divergence was traced to reading live state: the proposal/vote set
/// (#903), the DRep distribution (#949/#950), `ensTreasury` (#966), and finally
/// the ratification result itself (#988). Five independently-`Option`al fields
/// admit two failure modes that upstream's single sum type does not:
///
/// * a **torn** pulser — inputs frozen at one boundary, result at another, or
///   one captured and the other not, which is only prevented by every write
///   path remembering to do all of them; and
/// * a reader picking the live equivalent of one term while its neighbours read
///   the frozen one, which is exactly how #949's proposal-deposit term came to
///   be fixed in the query path and left broken in the consensus path.
///
/// Neither is expressible now: there is one `Option`, written in one place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DRepPulsingState {
    /// `PulsingSnapshot` — the frozen INPUTS.
    pub snapshot: PulsingSnapshot,
    /// `RatifyState` — the frozen RESULT, decided over `snapshot`.
    pub ratify_state: PulsedRatifyState,
}

/// Registration state for a DRep
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DRepRegistration {
    pub credential: Credential,
    pub deposit: Lovelace,
    pub anchor: Option<Anchor>,
    pub registered_epoch: EpochNo,
    /// Absolute expiry epoch for this DRep, matching Haskell's `drepExpiry`.
    ///
    /// Computed at registration/vote/update time as
    /// `(current_epoch + drep_activity) - num_dormant_epochs`, with ONE
    /// exception: registration at protocol version major 9 (the Conway
    /// bootstrap phase) skips the subtraction (Haskell
    /// `computeDRepExpiryVersioned`). UpdateDRep and the vote-driven refresh
    /// always subtract (`computeDRepExpiry`), at every protocol version.
    ///
    /// A DRep is expired (inactive) when `current_epoch > drep_expiry`.
    pub drep_expiry: EpochNo,
    /// Whether this DRep is currently active (per CIP-1694 activity tracking).
    /// Inactive DReps remain registered but are excluded from voting power calculations.
    pub active: bool,
    /// `drepDelegs` — the staking credentials delegating their VOTE to this
    /// DRep. Haskell's `DRepState` carries it as a `Set (Credential 'Staking)`
    /// and it is the 4th field of its CBOR encoding.
    ///
    /// # It is not derivable from the forward map, and that is the whole point
    ///
    /// `ConwayUnRegDRep` has TWO state mutations, not one (`GovCert.hs`):
    ///
    /// ```haskell
    /// certState' = certState & certVStateL . vsDRepsL %~ Map.delete cred
    /// clearDRepDelegations delegs accountsMap =
    ///   foldr (Map.adjust (dRepDelegationAccountStateL .~ Nothing)) accountsMap delegs
    /// ```
    ///
    /// so deregistering a DRep ORPHANS its delegators — and since
    /// `ConwayRegDRep` starts `drepDelegs = mempty`, a dereg/re-reg cycle
    /// leaves the re-registered DRep with none of them. dugite tracked only the
    /// forward map and so kept counting them forever (#1084).
    ///
    /// At protocol version 10 and above this set happens to equal
    /// `{a : vote_delegations[a] == this}`, so a `retain` over the forward map
    /// would give the same answer. **Below 10 it does not**, and that is why
    /// the set is stored rather than derived: `processDelegationInternal`
    /// preserves ledger #4772 at PV9, leaving delegators who have already moved
    /// to another DRep in this set, whereupon this DRep's dereg collaterally
    /// clears a delegation that no longer points at it. Reproducing the number
    /// with a `retain` would be right on today's networks and wrong on the
    /// replay of their history.
    #[serde(default)]
    pub delegs: ImblHashSet<Hash32>,
}

impl GovernanceState {
    /// Cold -> hot authorisations of members that have NOT resigned.
    ///
    /// Haskell keeps one `CommitteeState` entry per cold credential, either
    /// `CommitteeHotCredential hot` or `CommitteeMemberResigned anchor`, and a
    /// resignation REPLACES the hot credential (cardano-ledger
    /// 95b369053fd32422695a81fb7d5289d6dd35eee2, Rules/GovCert.hs L273-276).
    /// dugite keeps the hot key and the resignation in two maps, and the
    /// block-apply resignation handler leaves the hot key behind, so every
    /// reader that asks "which hot credentials are authorised" must skip a cold
    /// credential that is in `committee_resigned`. Haskell's
    /// `authorizedHotCommitteeCredentials` does exactly that
    /// (cardano-ledger-core State/CertState.hs L344-349: `CommitteeMemberResigned {} -> acc`).
    pub fn committee_unresigned_hot_keys(&self) -> HashMap<Hash32, Hash32> {
        self.committee_hot_keys
            .iter()
            .filter(|(cold, _)| !self.committee_resigned.contains_key(*cold))
            .map(|(cold, hot)| (*cold, *hot))
            .collect()
    }

    /// `authorizedHotCommitteeCredentials`: the hot credentials the GOV rule's
    /// `VotersDoNotExist` predicate accepts (Rules/Gov.hs L474 `knownCommitteeMembers`,
    /// L594 `internVoter`, L604 `VotersDoNotExist`).
    pub fn committee_authorized_hot_keys(&self) -> std::collections::HashSet<Hash32> {
        self.committee_unresigned_hot_keys().into_values().collect()
    }

    /// `authorizedElectedHotCommitteeCredentials`: the authorised hot
    /// credentials whose cold credential is in the ENACTED committee (drives
    /// the PV >= 11 `UnelectedCommitteeVoters` predicate). Haskell builds it
    /// with `authorizedHotCommitteeCredentials`, so resigned members are
    /// skipped here too (Governance.hs L585-595).
    pub fn committee_authorized_elected_hot_keys(&self) -> std::collections::HashSet<Hash32> {
        self.committee_unresigned_hot_keys()
            .into_iter()
            .filter(|(cold, _)| self.committee_expiration.contains_key(cold))
            .map(|(_, hot)| hot)
            .collect()
    }

    /// The frozen pulser's INPUTS, if a pulser exists.
    ///
    /// Every reader of frozen ratification inputs goes through this, so a
    /// caller cannot read one term from the pulser and its neighbour from live
    /// state — the mistake behind #949.
    pub fn pulsing_snapshot(&self) -> Option<&PulsingSnapshot> {
        self.drep_pulsing_state.as_ref().map(|p| &p.snapshot)
    }

    /// The frozen pulser's RESULT — Haskell `queryRatifyState = snd .
    /// finishedPulserState`. This is what WILL enact at the next boundary, and
    /// since #988 step 2 it is also what the boundary applies.
    pub fn ratify_plan(&self) -> Option<&PulsedRatifyState> {
        self.drep_pulsing_state.as_ref().map(|p| &p.ratify_state)
    }

    /// `reDRepDistr` — DRep voting power for ratification.
    ///
    /// Empty with no pulser, matching Haskell's `DRComplete def def`. It
    /// deliberately does NOT fall back to live delegations: `dRepAcceptedRatio`
    /// folds `reDRepDistr`, never the voter set, so an empty distribution makes
    /// every DRep-gated action unratifiable and that is the correct answer, not
    /// a reason to substitute a newer one.
    pub fn drep_distr(&self) -> Option<&ImblHashMap<Hash32, u64>> {
        self.drep_pulsing_state
            .as_ref()
            .map(|p| &p.snapshot.drep_distr)
    }

    /// Count of DReps whose `active` flag is currently `true`.
    ///
    /// This is the number that external tools (Koios, cardano-cli) report as
    /// "registered" DReps: all DReps that have registered and whose activity
    /// window has not yet expired.  It excludes:
    ///
    /// * DReps that became inactive due to `drep_activity` epoch inactivity
    ///   (they remain in `self.dreps` with `active = false` until explicitly
    ///   deregistered via `UnregDRep`).
    ///
    /// Per CIP-1694, inactive DReps still hold their deposit and can
    /// reactivate by voting or submitting an `UpdateDRep` certificate; they
    /// are simply excluded from voting power calculations.
    pub fn active_drep_count(&self) -> usize {
        self.dreps.values().filter(|d| d.active).count()
    }

    /// Cold credentials eligible to authorize a committee hot key: the
    /// CURRENT committee members plus every cold credential named in
    /// `members_to_add` of any LIVE (not yet enacted/expired)
    /// `UpdateCommittee` proposal.
    ///
    /// Mirrors the Haskell GOVCERT rule (Conway/Rules/GovCert.hs,
    /// `checkAndOverwriteCommitteeMemberState`):
    ///
    /// ```haskell
    /// let isCurrentMember =
    ///       strictMaybe False (Map.member coldCred . committeeMembers) cgceCurrentCommittee
    ///     committeeUpdateContainsColdCred GovActionState {gasProposalProcedure} =
    ///       case pProcGovAction gasProposalProcedure of
    ///         UpdateCommittee _ _ newMembers _ -> Map.member coldCred newMembers
    ///         _ -> False
    ///     isPotentialFutureMember =
    ///       any committeeUpdateContainsColdCred cgceCommitteeProposals
    /// isCurrentMember || isPotentialFutureMember
    ///   ?! (injectFailure . ConwayCommitteeIsUnknown) coldCred
    /// ```
    ///
    /// A `CommitteeHotAuth` is therefore valid not only for current members
    /// but also for incoming members of a pending committee-update proposal
    /// (they may pre-authorize their hot key before enactment).
    pub fn committee_auth_eligible_members(&self) -> std::collections::HashSet<Hash32> {
        let mut eligible: std::collections::HashSet<Hash32> =
            self.committee_expiration.keys().copied().collect();
        for proposal in self.proposals.values() {
            if let dugite_primitives::transaction::GovAction::UpdateCommittee {
                members_to_add,
                ..
            } = &proposal.procedure.gov_action
            {
                eligible.extend(members_to_add.keys().map(credential_to_hash));
            }
        }
        eligible
    }
}

/// State of a governance proposal
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalState {
    pub procedure: ProposalProcedure,
    pub proposed_epoch: EpochNo,
    pub expires_epoch: EpochNo,
    pub yes_votes: u64,
    pub no_votes: u64,
    pub abstain_votes: u64,
    /// Monotonic on-chain submission order (issue #799).
    ///
    /// Haskell's `reorderActions` (`Governance/Internal.hs:534-544`) stable-sorts
    /// active proposals by `actionPriority` only; ties preserve the proposals
    /// `OMap`'s insertion (on-chain submission) order — NEVER `GovActionId`
    /// (hash) order. `proposals` here is an `ImblOrdMap<GovActionId, _>`, whose
    /// natural iteration order is by key (hash), so this field is required to
    /// recover submission order for the ratification tie-break sort.
    ///
    /// Assigned from the monotonic `GovernanceState::proposal_count` counter
    /// (read BEFORE it is incremented) at every ingest site: `eras/conway.rs`
    /// (live block-apply GOV rule), `state/governance.rs` `process_proposal` (test-only path), and reconstructed by
    /// enumeration order when loading a Haskell ledger-state dump
    /// (`state/mod.rs::from_haskell_snapshot`, which decodes proposals from an
    /// on-wire `StrictSeq` that preserves the OMap's insertion order).
    pub submission_index: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StakeDistributionState {
    pub stake_map: HashMap<Hash32, Lovelace>,
}

impl StakeDistributionState {
    /// Add a UTxO output's coin to a credential's instant stake.
    ///
    /// cardano-ledger `Conway/State/Stake.hs` `applyUTxOConwayInstantStake`
    /// (rev 95b369053fd3, lines 101-120): the update is `Map.alter` with
    /// `keepOrDeleteCompact`, whose `Nothing` arm maps a zero `new` to `Nothing`
    /// (no entry is created). The documented invariant (line 122) is "stake is
    /// never zero". A zero-coin output therefore creates no entry.
    pub(crate) fn add_stake(&mut self, cred: Hash32, coin: u64) {
        if coin == 0 {
            return;
        }
        // `Word64` arithmetic. Only outputs that came from nothing reach its end.
        let stake = self.stake_map.entry(cred).or_insert(Lovelace(0));
        stake.0 = stake.0.wrapping_add(coin);
        if stake.0 == 0 {
            self.stake_map.remove(&cred);
        }
    }

    /// Subtract `coin` from the instant stake of a credential, as a `Word64` where no entry is
    /// 0. This moves a stake to one that is known; the rule for a spent output is
    /// [`substates::CertSubState::spend_stake`].
    pub(crate) fn sub_stake(&mut self, cred: &Hash32, coin: u64) {
        self.add_stake(*cred, coin.wrapping_neg());
    }
}

/// The delegation half of a mark snapshot: only credentials that carry stake.
///
/// cardano-ledger rev 95b369053fd3 builds the snapshot's `ActiveStake` as a
/// `VMap Credential StakeWithDelegation` whose `swdStake` is
/// `NonZero (CompactForm Coin)` (`libs/cardano-ledger-core/.../State/Stake.hs`
/// L105): stake and delegation live in ONE record, so a credential whose
/// instant stake plus reward balance is zero has no entry at all
/// (`resolveActiveInstantStakeCredentials`, same file L220-246: the
/// account-only arm is `nonZero $ balance`). dugite stores the two halves in
/// separate maps, so the delegation map must be restricted to the credentials
/// present in `snapshot_stake`.
pub(crate) fn delegations_with_stake(
    delegations: &imbl::HashMap<Hash32, Hash28>,
    snapshot_stake: &HashMap<Hash32, Lovelace>,
) -> Arc<HashMap<Hash32, Hash28>> {
    Arc::new(
        delegations
            .iter()
            .filter(|(cred, _)| snapshot_stake.contains_key(*cred))
            .map(|(k, v)| (*k, *v))
            .collect(),
    )
}

/// The per-pool delegator facts a snapshot keeps from the UNFILTERED
/// delegation map: `(pool -> numDelegators, pool -> selfDelegatedOwners)`.
///
/// Only registered pools get an entry, as `StakePoolSnapShot` exists only for
/// `psStakePools`. Owners are keyed like `rewards.rs` does
/// (`to_hash32_padded`, key-hash credentials).
pub(crate) fn pool_delegator_data<'a>(
    delegated_pools: impl Iterator<Item = &'a Hash28>,
    delegation_of: impl Fn(&Hash32) -> Option<&'a Hash28>,
    pool_params: &HashMap<Hash28, PoolRegistration>,
    unusual: &substates::UnusualCerts,
) -> (HashMap<Hash28, u64>, HashMap<Hash28, Vec<Hash28>>) {
    let mut counts: HashMap<Hash28, u64> = HashMap::new();
    for pool_id in delegated_pools {
        if pool_params.contains_key(pool_id) {
            *counts.entry(*pool_id).or_insert(0) += 1;
        }
    }
    for (pool_id, _) in &unusual.not_listed {
        match counts.get_mut(pool_id) {
            Some(count) if *count > 1 => *count -= 1,
            _ => {
                counts.remove(pool_id);
            }
        }
    }
    for (pool_id, _) in &unusual.listed {
        *counts.entry(*pool_id).or_insert(0) += 1;
    }
    let lists = |pool_id: &Hash28, owner: &Hash28| {
        let account = owner.to_hash32_padded();
        let delegates = delegation_of(&account) == Some(pool_id);
        if !unusual.has_other_delegators() {
            return delegates;
        }
        let entry = (*pool_id, account);
        unusual.listed.contains(&entry) || (delegates && !unusual.not_listed.contains(&entry))
    };
    let mut owners: HashMap<Hash28, Vec<Hash28>> = HashMap::new();
    for (pool_id, reg) in pool_params {
        let mut here: Vec<Hash28> = reg
            .owners
            .iter()
            .filter(|owner| lists(pool_id, owner))
            .copied()
            .collect();
        if !here.is_empty() {
            here.sort_unstable();
            here.dedup();
            owners.insert(*pool_id, here);
        }
    }
    (counts, owners)
}

/// Cardano uses a "mark / set / go" snapshot model:
/// - "mark" is the snapshot taken at the current epoch boundary
/// - "set" is the snapshot from the previous epoch (used for leader election)
/// - "go" is the snapshot from two epochs ago (used for reward calculation)
///
/// Matches Haskell's `SnapShots` data type. All snapshots start as empty
/// (not None) — Haskell uses `emptySnapShots` at genesis. The `ss_fee`
/// field is separate from individual snapshots, matching Haskell's `ssFee`
/// which is set by the SNAP rule at each epoch boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpochSnapshots {
    /// Snapshot from the most recent epoch boundary ("mark")
    pub mark: Option<StakeSnapshot>,
    /// Snapshot from one epoch ago ("set") — used for leader election
    pub set: Option<StakeSnapshot>,
    /// Snapshot from two epochs ago ("go") — used for reward distribution
    pub go: Option<StakeSnapshot>,
    /// Fee pot for the next RUPD (Haskell's `ssFee`).
    pub ss_fee: dugite_primitives::value::Pot,
    /// Block production from the previous epoch (Haskell's `nesBprev`).
    ///
    /// At each NEWEPOCH boundary: `bprev = current epoch blocks`, then
    /// counters are reset. The RUPD uses bprev for pool reward allocation.
    /// Separate from the snapshot rotation (bprev is from 1 epoch ago,
    /// while GO stake data is from 2 epochs ago).
    pub bprev_block_count: u64,
    pub bprev_blocks_by_pool: Arc<HashMap<Hash28, u64>>,
    /// Legacy field — RUPD now fires unconditionally at every epoch
    /// boundary (Issue #438: Haskell's `applyRUpd` runs at boundary 0→1
    /// with `ssFee = 0` from `emptySnapShots`, draining the genesis
    /// monetary-expansion tau cut from reserves to treasury).  Kept for
    /// snapshot wire-format compatibility.
    pub rupd_ready: bool,
}

/// What `nesRu` is computed from, taken out of a [`LedgerState`] so that it can be computed
/// later, or never ([`LedgerState::reward_update_inputs`]).
///
/// Cheap to make and to keep: every map over all accounts in it is shared with the ledger,
/// and is one the ledger does not change (the frozen ones) or changes without copying it
/// whole (`reward_accounts`, a persistent map).
#[derive(Clone)]
pub struct RewardUpdateInputs {
    /// Only the fields that the reward update is computed from.
    pub epochs: EpochSubState,
    pub reward_accounts: ImblHashMap<Hash32, Lovelace>,
    pub epoch_length: u64,
    pub shelley_transition_epoch: u64,
    pub max_lovelace_supply: u64,
}

impl Default for EpochSnapshots {
    fn default() -> Self {
        EpochSnapshots {
            mark: None,
            set: None,
            go: None,
            ss_fee: dugite_primitives::value::Pot(0),
            bprev_block_count: 0,
            bprev_blocks_by_pool: Arc::new(HashMap::new()),
            rupd_ready: false,
        }
    }
}

/// What header validation (and forging) needs to know about a block issuer:
/// the pool's relative stake (`pool_stake / total_active_stake`) and the VRF
/// key hash it is registered with. Both come from ONE pool distribution, as in
/// Haskell, where a single `Map.lookup hk pd` yields an `IndividualPoolStake`
/// carrying both `individualPoolStake` and `individualPoolStakeVrf`
/// (ouroboros-consensus `Protocol/Praos.hs` L584-587, release-5.4.0.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IssuerView {
    pub vrf_keyhash: Hash32,
    pub pool_stake: u64,
    pub total_active_stake: u128,
}

impl EpochSnapshots {
    /// The snapshot that supplies the pool distribution for a header in
    /// `block_epoch`, validated against a ledger whose epoch is `ledger_epoch`.
    ///
    /// Haskell `Tickf.hs` L48 (`let pd' = ssStakeMarkPoolDistr ss`) and L62-63
    /// (`nes {nesPd = pd'}`) forecast the first epoch after the ledger's by
    /// reading the PRE-rotation `mark` (cardano-ledger 95b369053f, Conway
    /// `Rules/Tickf.hs`; Shelley `Rules/Tick.hs` L214/L240). A header in the
    /// ledger's own epoch reads `nesPd`, which is the post-rotation `set`.
    /// `SupportsProtocol.hs` L86-123 (release-ouroboros-consensus-5.4.0.1) wires
    /// `plvPoolDistr = nesPd` and forecasts through `futureForecast`.
    ///
    /// Before the first SNAP rotation `set` is `None` on a chain that boots in
    /// Conway: genesis keeps the genesis distribution in `mark` and clears
    /// `set`. Haskell's `nesPd` there IS that genesis distribution, built by
    /// `resetStakeDistribution` (`Transition.hs` L600-608) from the same fake
    /// snapshot that `seedInitialStakeSnapshots` (consensus `Cardano/Node.hs`
    /// L403-411) installs as `mark`, so a header in the ledger's own epoch reads
    /// `mark` when `set` is absent. `None` only when neither exists.
    ///
    /// Further than one epoch ahead is not forecastable; `set` is returned as
    /// the fallback, which the forecast-horizon gate normally catches first.
    pub fn issuer_snapshot(&self, ledger_epoch: u64, block_epoch: u64) -> Option<&StakeSnapshot> {
        if block_epoch == ledger_epoch.saturating_add(1) {
            self.mark.as_ref()
        } else {
            self.set.as_ref().or(self.mark.as_ref())
        }
    }
}

impl StakeSnapshot {
    /// The issuer's view from this snapshot, or `None` when the pool is absent
    /// from the distribution.
    ///
    /// Haskell `doValidateVRFSignature` (`Protocol/Praos.hs` L584-587) answers an
    /// absent pool with `VRFKeyUnknown`; there is no fallback to live
    /// registration (neither it nor TPraos `praosVrfChecks` receives a
    /// `PState`). Membership requires a stake entry: `calculatePoolDistr'`
    /// (`State/SnapShots.hs` L654) guards on `spssNumDelegators > 0`.
    pub fn issuer_view(&self, pool_id: &Hash28) -> Option<IssuerView> {
        let pool_stake = self.pool_stake.get(pool_id)?.0;
        let reg = self.pool_params.get(pool_id)?;
        Some(IssuerView {
            vrf_keyhash: reg.vrf_keyhash,
            pool_stake,
            total_active_stake: self.total_active_stake(),
        })
    }

    /// `ssTotalActiveStake`: the stake of all accounts that delegate to a pool.
    pub fn total_active_stake(&self) -> u128 {
        match &self.unusual {
            Some(unusual) => unusual.total_active_stake,
            None => self.pool_stake.values().map(|s| u128::from(s.0)).sum(),
        }
    }

    /// The pools of this snapshot's `PoolDistr`: those registered when it was taken.
    ///
    /// Haskell builds `ssStakePoolsSnapShot` by mapping over `psStakePools`
    /// (cardano-ledger 8af7a3a915a2, `State/SnapShots.hs` L615, L626-628), so stake
    /// delegated to an unregistered pool gives no entry. It still counts in
    /// `ssTotalActiveStake`, the denominator: sum `pool_stake` for that, not this.
    ///
    /// No valid chain has such a delegation (DELEG refuses it, POOLREAP clears it).
    pub fn pool_distr(&self) -> impl Iterator<Item = (&Hash28, Lovelace, &PoolRegistration)> {
        self.pool_stake
            .iter()
            .filter_map(|(id, stake)| Some((id, *stake, self.pool_params.get(id)?)))
    }

    /// The Leios committee of the epoch after the one that began with this snapshot, in which it
    /// is the `set` (CIP-0164; cardano-ledger-core 12.0.1 `State/Leios.hs` L92-124,
    /// `State/SnapShots.hs` L464-470): the pools with the most stake, equal stakes in ascending
    /// order of pool id. Empty before Dijkstra.
    ///
    /// Computed when it is first asked for and kept with the snapshot, as cardano-node keeps it
    /// beside its `set`: the mempool asks for it at every submission, and it sorts all pools.
    /// It is a function of the snapshot, so it is not stored on disk.
    pub fn leios_committee(&self) -> Arc<Vec<LeiosSeat>> {
        let kept = self.committee.0.get_or_init(|| CommitteeOf {
            pool_params: Arc::clone(&self.pool_params),
            size: self.leios_committee_size,
            max_key_age: self.leios_max_key_age,
            seats: Arc::new(self.elect_committee()),
        });
        // Nothing changes a snapshot after it was taken. If something did, the committee is that
        // of the snapshot as it is.
        if Arc::ptr_eq(&kept.pool_params, &self.pool_params)
            && (kept.size, kept.max_key_age) == (self.leios_committee_size, self.leios_max_key_age)
        {
            Arc::clone(&kept.seats)
        } else {
            Arc::new(self.elect_committee())
        }
    }

    /// Whether [`Self::leios_committee`] can reach the quorum: its seats with a voting key hold
    /// at least the share `threshold` of the active stake (`leiosQuorumPossible`,
    /// ouroboros-consensus 12.0.1 `Shelley/Ledger/Mempool.hs` L897-908).
    pub fn leios_quorum_possible(&self, threshold: &Rational) -> bool {
        let committee = self.leios_committee();
        let voting = committee.iter().filter(|seat| seat.public_key.is_some());
        let stake: u128 = voting.map(|seat| u128::from(seat.stake.0)).sum();
        // The weight of a seat is its share of the total, which counts as 1 if it is 0.
        let total = committee.first().map_or(0, |seat| seat.total_active_stake);
        stake.saturating_mul(u128::from(threshold.denominator))
            >= total.max(1).saturating_mul(u128::from(threshold.numerator))
    }

    /// The pools with a seat, the largest first, and what each seat has.
    fn elect_committee(&self) -> Vec<LeiosSeat> {
        if self.leios_committee_size == 0 {
            return Vec::new();
        }
        let mut candidates: Vec<_> = self.pool_distr().collect();
        candidates.sort_unstable_by_key(|(id, stake, _)| (std::cmp::Reverse(stake.0), **id));
        candidates.truncate(usize::from(self.leios_committee_size));
        let total_active_stake = self.total_active_stake();
        let seat = |(id, stake, pool): (&Hash28, Lovelace, &PoolRegistration)| LeiosSeat {
            pool: *id,
            stake,
            total_active_stake,
            public_key: self.voting_key(pool).cloned(),
        };
        candidates.into_iter().map(seat).collect()
    }

    /// The BLS key of the pool, if it still counts in the committee's epoch.
    fn voting_key<'a>(&self, pool: &'a PoolRegistration) -> Option<&'a Vec<u8>> {
        let committee_epoch = self.epoch.0.saturating_add(1);
        match &pool.bls_key {
            Some(RegisteredBlsKey::Active {
                public_key,
                registered_in,
            }) if committee_epoch
                < registered_in
                    .0
                    .saturating_add(u64::from(self.leios_max_key_age)) =>
            {
                Some(public_key)
            }
            _ => None,
        }
    }
}

/// A snapshot of the stake distribution at an epoch boundary.
/// Uses `Arc` for large HashMaps to avoid deep-cloning during epoch rotation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StakeSnapshot {
    pub epoch: EpochNo,
    /// stake credential hash -> pool_id delegation
    pub delegations: Arc<HashMap<Hash32, Hash28>>,
    /// pool_id -> total active stake delegated to that pool
    pub pool_stake: HashMap<Hash28, Lovelace>,
    /// pool_id -> pool parameters at snapshot time
    pub pool_params: Arc<HashMap<Hash28, PoolRegistration>>,
    /// Individual stake per credential (for reward distribution and pledge verification)
    pub stake_distribution: Arc<HashMap<Hash32, Lovelace>>,
    /// Fee pot from the epoch this snapshot was captured (Haskell's _feeSS).
    /// Used by `calculate_rewards` (via the set snapshot) for RUPD deltaT1.
    pub epoch_fees: dugite_primitives::value::Pot,
    /// Total blocks produced in the epoch this snapshot was captured.
    /// Used for eta = actual_blocks / expected_blocks in reward calculation.
    pub epoch_block_count: u64,
    /// Per-pool block production in the epoch this snapshot was captured.
    /// Used for apparent performance in reward calculation.
    pub epoch_blocks_by_pool: Arc<HashMap<Hash28, u64>>,
    /// pool_id -> number of registered credentials delegated to the pool when
    /// the snapshot was taken, INCLUDING delegators that hold no stake.
    /// Pools with no delegator have no entry.
    ///
    /// Haskell's `StakePoolSnapShot` is built from the pool's unfiltered
    /// `spsDelegators` set (cardano-ledger rev 95b369053fd3,
    /// `State/SnapShots.hs` L241 `spssNumDelegators = Set.size spsDelegators`),
    /// while `ActiveStake` (and so `delegations` here) holds only credentials
    /// with non-zero stake. The two cannot be derived from each other.
    pub pool_num_delegators: HashMap<Hash28, u64>,
    /// pool_id -> owners that delegate to the pool (L256-257
    /// `selfDelegatedOwners = owners ∩ spsDelegators`), zero-stake ones
    /// included. Pools with none have no entry.
    pub pool_self_delegated_owners: HashMap<Hash28, Vec<Hash28>>,
    /// `msLeiosCommitteeSize`: `leiosCommitteeSize` when the snapshot was taken, 0 before
    /// Dijkstra. See [`Self::leios_committee`].
    pub leios_committee_size: u16,
    /// `msLeiosMaxKeyAge`: for how many epochs after its registration a pool's BLS key counts.
    /// 0 before Dijkstra.
    pub leios_max_key_age: u32,
    /// What does not follow from the rest as it does on every chain of valid transactions.
    pub unusual: Option<UnusualStake>,
    /// What [`Self::leios_committee`] has computed.
    #[serde(skip)]
    pub committee: KeptCommittee,
}

/// The stake of a [`StakeSnapshot`] that was taken after an endorser block with invalid
/// transactions was applied (`crate::eras::certified`).
///
/// The set of delegators that cardano-ledger keeps with each pool is then another one than the
/// delegations of the accounts say, or a balance has wrapped. So the stakes of the pools do not
/// add up to the total, and the owners that count for a pledge are those of
/// [`StakeSnapshot::pool_self_delegated_owners`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnusualStake {
    /// `ssTotalActiveStake`, which is an `Integer`.
    pub total_active_stake: u128,
}

/// The committee of a [`StakeSnapshot`], once it was asked for. A copy of the snapshot has it too.
#[derive(Debug, Clone, Default)]
pub struct KeptCommittee(std::sync::OnceLock<CommitteeOf>);

/// It follows from the snapshot that it is in, so two snapshots do not differ by it.
impl PartialEq for KeptCommittee {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// A committee, with what it was computed from.
#[derive(Debug, Clone)]
struct CommitteeOf {
    pool_params: Arc<HashMap<Hash28, PoolRegistration>>,
    size: u16,
    max_key_age: u32,
    seats: Arc<Vec<LeiosSeat>>,
}

/// `EbAnnouncement` (cardano-ledger-core 12.0.1 `State/Leios.hs` L136-147): an announced endorser
/// block and the header that announces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EbAnnouncement {
    pub announcement: dugite_primitives::block::EbReferencesAnnouncement,
    /// The pool that issued the header, which only the state of the headers holds in cardano-node
    /// (`LeiosAnnouncement`, ouroboros-consensus 12.0.1 `Leios/Protocol.hs` L73-75).
    pub issuer: Hash28,
    pub slot: SlotNo,
    pub header_hash: Hash32,
    /// Whether the transactions of the endorser block have been applied (rule `EB`).
    pub is_applied: bool,
}

impl EbAnnouncement {
    /// What the BBODY rule leaves after `block`: its header's announcement, or none, whatever the
    /// block before announced (`Dijkstra/Rules/Bbody.hs` L481-492).
    fn of(block: &dugite_primitives::block::Block) -> Option<Self> {
        let announcement = block.header.leios.as_deref()?.eb_announcement?;
        Some(EbAnnouncement {
            announcement,
            issuer: dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey),
            slot: block.slot(),
            header_hash: *block.hash(),
            is_applied: false,
        })
    }
}

impl StakeSnapshot {
    /// Create a default (empty) snapshot for use in struct update syntax.
    pub fn empty(epoch: EpochNo) -> Self {
        StakeSnapshot {
            epoch,
            delegations: Arc::new(HashMap::new()),
            pool_stake: HashMap::new(),
            pool_params: Arc::new(HashMap::new()),
            stake_distribution: Arc::new(HashMap::new()),
            epoch_fees: dugite_primitives::value::Pot(0),
            epoch_block_count: 0,
            epoch_blocks_by_pool: Arc::new(HashMap::new()),
            pool_num_delegators: HashMap::new(),
            pool_self_delegated_owners: HashMap::new(),
            leios_committee_size: 0,
            leios_max_key_age: 0,
            unusual: None,
            committee: KeptCommittee::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolRegistration {
    pub pool_id: Hash28,
    pub vrf_keyhash: Hash32,
    pub pledge: Lovelace,
    pub cost: Lovelace,
    pub margin_numerator: u64,
    pub margin_denominator: u64,
    /// Reward account for pool operator rewards
    pub reward_account: Vec<u8>,
    /// Pool owner stake key hashes
    pub owners: Vec<Hash28>,
    /// Relay endpoints declared by the pool operator
    pub relays: Vec<Relay>,
    /// Pool metadata URL
    pub metadata_url: Option<String>,
    /// Pool metadata hash, the bytes as registered (`pmHash :: ByteArray`, any length)
    pub metadata_hash: Option<Vec<u8>>,
    /// The key that the pool votes on endorser blocks with, from Dijkstra on.
    pub bls_key: Option<RegisteredBlsKey>,
}

impl PoolRegistration {
    /// The parameters as registered. A BLS key is that of future parameters: the one of a new
    /// pool still has to get its age.
    pub(crate) fn from_certificate(params: &dugite_primitives::transaction::PoolParams) -> Self {
        PoolRegistration {
            pool_id: params.operator,
            vrf_keyhash: params.vrf_keyhash,
            pledge: params.pledge,
            cost: params.cost,
            margin_numerator: params.margin.numerator,
            margin_denominator: params.margin.denominator,
            reward_account: params.reward_account.clone(),
            owners: params.pool_owners.clone(),
            relays: params.relays.clone(),
            metadata_url: params.pool_metadata.as_ref().map(|m| m.url.clone()),
            metadata_hash: params.pool_metadata.as_ref().map(|m| m.hash.clone()),
            bls_key: params.bls_key.clone().map(RegisteredBlsKey::Future),
        }
    }
}

/// A pool's BLS key as the ledger state holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegisteredBlsKey {
    /// `BlsKeyState`, of an active pool (`spsBlsKey`): the uncompressed public key, and the epoch
    /// that its age counts from. The proof of possession has done its work and is gone.
    Active {
        public_key: Vec<u8>,
        registered_in: EpochNo,
    },
    /// `BlsKey`, of parameters that wait for the epoch boundary (`psFutureStakePoolParams`): as
    /// the certificate had it.
    Future(dugite_primitives::transaction::PoolBlsKey),
}

impl RegisteredBlsKey {
    /// The uncompressed public key.
    pub fn public_key(&self) -> &[u8] {
        match self {
            RegisteredBlsKey::Active { public_key, .. } => public_key,
            RegisteredBlsKey::Future(key) => &key.public_key,
        }
    }

    /// `BlsVerKeyHash`, by which `psBlsKeyHashes` knows the key.
    pub fn key_hash(&self) -> Hash32 {
        dugite_crypto::leios::hash_public_key(self.public_key())
    }
}

/// One seat of the Leios voting committee (`LeiosSeat`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeiosSeat {
    pub pool: Hash28,
    /// `seatWeight` is `stake / total`, the pool's share of the active stake.
    pub stake: Lovelace,
    pub total_active_stake: u128,
    /// The uncompressed public key, `None` for a pool that has none or whose key is too old:
    /// it has the seat all the same.
    pub public_key: Option<Vec<u8>>,
}

/// Haskell `computeDRepExpiry`: `(current + drepActivity) - numDormantEpochs`,
/// saturating at zero. Used for DRep update and the vote-driven refresh at
/// EVERY protocol version.
pub(crate) fn drep_expiry(current_epoch: EpochNo, drep_activity: u64, num_dormant: u64) -> EpochNo {
    EpochNo(
        current_epoch
            .0
            .saturating_add(drep_activity)
            .saturating_sub(num_dormant),
    )
}

/// Haskell `computeDRepExpiryVersioned`: registration skips the dormant
/// subtraction only when the protocol version major is exactly 9
/// (`hardforkConwayBootstrapPhase`).
pub(crate) fn drep_expiry_on_registration(
    pv_major: u64,
    current_epoch: EpochNo,
    drep_activity: u64,
    num_dormant: u64,
) -> EpochNo {
    if pv_major == 9 {
        EpochNo(current_epoch.0.saturating_add(drep_activity))
    } else {
        drep_expiry(current_epoch, drep_activity, num_dormant)
    }
}

/// The era that follows `era` in the hard-fork combinator's list.
fn next_era(era: Era) -> Option<Era> {
    const ERAS: [Era; 8] = [
        Era::Byron,
        Era::Shelley,
        Era::Allegra,
        Era::Mary,
        Era::Alonzo,
        Era::Babbage,
        Era::Conway,
        Era::Dijkstra,
    ];
    ERAS.into_iter().find(|e| *e > era)
}

/// The protocol major whose adoption starts `era` (`TriggerHardForkAtVersion`).
fn first_major(era: Era) -> Option<u64> {
    (0..=64u64).find(|m| Era::from_protocol_major(*m) == era)
}

/// A protocol version the chain is certain to adopt, and the epoch that starts with it:
/// what `shelleyTransition` passes on (ouroboros-consensus 5.5.0.0
/// `Shelley/ShelleyHFC.hs` L193-226).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VersionChange {
    major: u64,
    epoch: u64,
}

impl VersionChange {
    /// The change that starts the era after `era` with `epoch`.
    pub(crate) fn of_the_era_after(era: Era, epoch: EpochNo) -> Option<Self> {
        Some(Self {
            major: first_major(next_era(era)?)?,
            epoch: epoch.0,
        })
    }
}

/// One step of the hard-fork combinator: the era after `era` and the epoch it starts in,
/// or `None` while that is not known. This is the only place that decides a hard fork
/// (`singleEraTransition`, `ShelleyHFC.hs` L236-251).
///
/// A `TestXHardForkAtEpoch` trigger replaces the version of its era. Shelley starts at
/// the network's transition epoch: the Byron update state is not read. Any later era
/// starts with the epoch that adopts exactly its first major, so a chain that adopted
/// that major without the fork (see [`LedgerState::version_change`]) stays in its era
/// until another update is decided there.
pub(crate) fn next_fork(
    era: Era,
    triggers: &std::collections::BTreeMap<Era, u64>,
    shelley_transition_epoch: u64,
    change: Option<VersionChange>,
) -> Option<(Era, u64)> {
    let next = next_era(era)?;
    let epoch = match triggers.get(&next) {
        Some(&at) => at,
        None if next == Era::Shelley => shelley_transition_epoch,
        None => change.filter(|c| first_major(next) == Some(c.major))?.epoch,
    };
    Some((next, epoch))
}

/// How many replayed blocks carried another era than [`LedgerState::check_block_era`]
/// allows. See [`era_rule_disagreements`].
static ERA_RULE_DISAGREEMENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The blocks this process replayed in `ApplyOnly` mode whose era was not the one the
/// ledger's state gives. They are applied all the same, since they were validated before.
/// Any number but 0 means that the rule would refuse a block of the real chain.
pub fn era_rule_disagreements() -> u64 {
    ERA_RULE_DISAGREEMENTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The era of a chain's first slot: Byron, and the hard forks that come at epoch 0.
///
/// Haskell starts from the Byron genesis state and extends it to slot 0
/// (`injectInitialExtLedgerState`, `HardFork/Combinator/Embed/Nary.hs`). Only a fork that
/// comes at an epoch can be there: the protocol version of the Shelley genesis plays no part.
pub fn start_era(
    triggers: &std::collections::BTreeMap<Era, u64>,
    shelley_transition_epoch: u64,
) -> Era {
    let mut era = Era::Byron;
    while let Some((next, 0)) = next_fork(era, triggers, shelley_transition_epoch, None) {
        era = next;
    }
    era
}

impl LedgerState {
    // NOTE (#989): `reset_to_origin` used to live here. It reset `tip` and
    // `epoch` and nothing else, so a "forced re-replay" restarted at slot 0
    // carrying the snapshot's treasury, reserves, certificate state,
    // governance state, nonces and protocol parameters — #985's chimera
    // shape, ending with a snapshot of the chimera saved back to disk.
    //
    // It is deliberately NOT replaced with a fuller reset: genesis state
    // cannot be reconstructed from a `LedgerState` alone (it needs the
    // genesis UTxOs, delegates and parameters), so any in-place reset is
    // structurally incapable of being correct. The only caller now rebuilds
    // through `Node::init_fresh_ledger`, the same path a from-genesis start
    // takes, and wipes the UTxO store alongside it.

    /// `drepExpiry` for a DRep REGISTERED now: Haskell's
    /// `computeDRepExpiryVersioned` (`Rules/GovCert.hs`). The dormant-epoch
    /// subtraction is skipped only during the Conway bootstrap phase
    /// (protocol version major exactly 9).
    pub fn compute_drep_expiry_on_registration(&self) -> EpochNo {
        drep_expiry_on_registration(
            self.epochs.protocol_params.protocol_version_major,
            self.epoch,
            self.epochs.protocol_params.drep_activity,
            self.gov.governance.num_dormant_epochs,
        )
    }

    /// `drepExpiry` for a DRep UPDATED or VOTING now: Haskell's
    /// `computeDRepExpiry`, which always subtracts `numDormantEpochs`
    /// (`ConwayUpdateDRep` in `Rules/GovCert.hs`, `updateVotingDRepExpiries` in
    /// `Rules/Certs.hs`), at every protocol version.
    pub fn compute_drep_expiry(&self) -> EpochNo {
        drep_expiry(
            self.epoch,
            self.epochs.protocol_params.drep_activity,
            self.gov.governance.num_dormant_epochs,
        )
    }

    /// Snapshot the enacted governance roots (Haskell `Proposals.pRoots`) for
    /// the `InvalidPrevGovActionId` validation predicate.
    ///
    /// Single source of truth for every caller that builds a
    /// [`crate::validation::ValidationContext`] — block apply, N2C submission,
    /// and rollback revalidation — so the mempool and the block-apply path can
    /// never disagree about which proposals chain correctly.
    pub fn enacted_gov_roots(&self) -> crate::validation::EnactedGovRoots {
        crate::validation::EnactedGovRoots {
            pparam_update: self.gov.governance.enacted_pparam_update.clone(),
            hard_fork: self.gov.governance.enacted_hard_fork.clone(),
            committee: self.gov.governance.enacted_committee.clone(),
            constitution: self.gov.governance.enacted_constitution.clone(),
        }
    }

    /// The ledger-derived [`crate::validation::ValidationContext`] shared by
    /// every mempool path — N2C/N2N admission and post-block revalidation — and,
    /// through `TxContexts`, by block application.
    ///
    /// # Why this exists (#996)
    ///
    /// Admission and block-apply each used to build their own context, and the
    /// admission one was a strict subset: it omitted `registered_vrf_keys`,
    /// `current_treasury`, `current_epoch`, `stake_key_deposits`,
    /// `vote_delegations`, `genesis_delegate_keys`, `update_quorum` and
    /// `constitution_script_hash`. Every omission is the same wedge — dugite
    /// admits a transaction the block-apply path (and therefore cardano-node)
    /// rejects, forges it, and every Haskell peer refuses the block forever.
    /// That is exactly how #996 presented: a `CommitteeHotAuth` for a resigned
    /// cold credential reached a forged block and permanently detached
    /// cardano-bp from the chain.
    ///
    /// It also unifies one live divergence: admission keyed the
    /// `CommitteeHotAuth` membership check off `committee_expiration` alone,
    /// while block-apply uses [`GovernanceState::committee_auth_eligible_members`],
    /// which additionally admits the `members_to_add` of any live
    /// `UpdateCommittee` proposal. Haskell's GOVCERT rule accepts a
    /// pre-authorization from such an incoming member
    /// (`isPotentialFutureMember`), so the narrower admission set was a false
    /// reject. The wider set is the correct one and is now the only one.
    ///
    /// Callers add their own non-ledger extras (network id, Plutus
    /// `SlotConfig`, mempool virtual-UTxO overlay) on top of this.
    pub fn mempool_validation_context(&self) -> crate::validation::ValidationContext {
        tx_context::TxContexts::new(self).next(
            &self.certs,
            &self.gov.governance,
            self.epochs.treasury,
        )
    }

    pub fn new(params: ProtocolParameters) -> Self {
        LedgerState {
            utxo: UtxoSubState {
                utxo_set: UtxoSet::new(),
                diff_seq: DiffSeq::new(),
                epoch_fees: dugite_primitives::value::Pot(0),
                pending_donations: dugite_primitives::value::Pot(0),
            },
            certs: CertSubState {
                delegations: ImblHashMap::new(),
                pool_params: Arc::new(HashMap::new()),
                future_pool_params: Default::default(),
                pending_retirements: HashMap::new(),
                vrf_key_hashes: ImblHashMap::new(),
                reward_accounts: ImblHashMap::new(),
                stake_key_deposits: ImblHashMap::new(),
                pool_deposits: HashMap::new(),
                total_stake_key_deposits: 0,
                pointer_map: HashMap::new(),
                stake_distribution: StakeDistributionState::default(),
                script_stake_credentials: std::collections::HashSet::new(),
                pending_mir_reserves: std::collections::HashMap::new(),
                pending_mir_treasury: std::collections::HashMap::new(),
                pending_mir_delta_reserves: 0,
                pending_mir_delta_treasury: 0,
                bls_key_hashes: Default::default(),
                unusual: Default::default(),
            },
            gov: GovSubState {
                governance: Arc::new(GovernanceState::default()),
            },
            consensus: ConsensusSubState {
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
            },
            epochs: EpochSubState {
                snapshots: EpochSnapshots::default(),
                treasury: Lovelace(0),
                reserves: Lovelace(MAX_LOVELACE_SUPPLY),
                pending_reward_update: None,
                // Haskell `emptyNonMyopic` at genesis — no pool has any history
                // yet and no RUPD has frozen a pot.
                non_myopic: non_myopic::NonMyopic::default(),
                last_applied_rupd: None,
                pending_pp_updates: BTreeMap::new(),
                future_pp_updates: BTreeMap::new(),
                ptr_stake: HashMap::new(),
                ptr_stake_excluded: false,
                protocol_params: params.clone(),
                prev_protocol_params: params,
                prev_protocol_version_major: 6, // Genesis: Alonzo (proto 6)
                prev_d: dugite_primitives::transaction::Rational {
                    numerator: 1,
                    denominator: 1,
                }, // Genesis: d=1
                rupd_addrs_rew: None,           // #11: captured at startStep during apply
                rupd_pulser_started: false,
                rupd_monetary: None,
                rupd_snapshot: None,
                rupd_fold: Default::default(),
                rupd_pulses: 0,
                pending_avvm_return: 0,
            },
            header_history: None,
            tip: Tip::origin(),
            era: Era::Conway,
            pending_era_transition: None,
            era_starts: Vec::new(),
            blocks_after_voting: Some(0),
            last_eb_announcement: None,
            epoch: EpochNo(0),
            epoch_length: 432000,          // mainnet default
            shelley_transition_epoch: 208, // mainnet default
            byron_epoch_length: 21600,     // mainnet default (10 * 2160)
            slot_config: SlotConfig::default(),
            genesis_hash: Hash32::ZERO,
            genesis_delegates: HashMap::new(),
            future_gen_delegs: HashMap::new(),
            byron: crate::eras::byron::ByronSubState::default(),
            update_quorum: default_update_quorum(),
            hard_fork_triggers: Default::default(),
            node_network: None,
            network_magic: dugite_primitives::network::NetworkId::Mainnet.magic(), // mainnet default
            randomness_stabilisation_window: 172800, // 4k/f on mainnet: ceil(4*2160/0.05)
            stability_window_3kf: 129600,            // 3k/f on mainnet: ceil(3*2160/0.05)
            security_param: 2160,
            kes_key_lifetime: 62 * 129_600, // mainnet default
            conway_genesis_init: None,
            dijkstra_genesis: None,
            max_lovelace_supply: MAX_LOVELACE_SUPPLY,
            genesis_config: None,
            phase2_apply_horizon: None,
            endorser_blocks: None,
        }
    }

    /// Override the maximum lovelace supply (genesis `sgMaxLovelaceSupply`).
    ///
    /// Resets reserves to `max` so a subsequent `seed_genesis_utxos()` can
    /// safely deduct the initial-fund distribution. For a FRESH genesis ledger
    /// only: a restored ledger's reserves are chain state, and it takes its
    /// supply from [`Self::apply_genesis_config`].
    pub fn set_max_lovelace_supply(&mut self, max: u64) {
        self.apply_max_lovelace_supply(max);
        self.reset_reserves_to_max_supply();
    }

    /// Create a `LedgerState` from a decoded Haskell `ExtLedgerState` snapshot.
    ///
    /// This is the core conversion used after Mithril ancillary import to restore
    /// a correct ledger state without replaying the entire chain from genesis.
    /// Every field is mapped from the Haskell structures; genesis-derived fields
    /// (`epoch_length`, `slot_config`, etc.) are applied by the caller afterward
    /// via the usual `set_epoch_length()` / `set_slot_config()` / etc. helpers.
    ///
    /// The UTxO set is NOT populated here — the caller must load UTxOs from the
    /// tvar file separately (they are too large to carry in the state struct).
    ///
    /// For tests and tools: the network is a test network, and it panics if the
    /// snapshot's governance terms do not decode. The node uses
    /// [`Self::try_from_haskell_snapshot`] with its own network and refuses the
    /// import.
    pub fn from_haskell_snapshot(
        hs: &dugite_serialization::haskell_snapshot::types::HaskellLedgerState,
    ) -> Self {
        Self::try_from_haskell_snapshot(hs, dugite_primitives::network::NetworkId::Testnet)
            .unwrap_or_else(|e| panic!("Haskell snapshot import refused: {e}"))
    }

    /// [`Self::from_haskell_snapshot`], refusing the import with an error when
    /// the committee or the proposals do not decode. There is no partial state:
    /// a node that carried on without them would ratify against the wrong
    /// committee or an empty proposal set.
    ///
    /// `network` is that of the node, from its Shelley genesis. The snapshot has
    /// the reward account of a registered pool without one.
    pub fn try_from_haskell_snapshot(
        hs: &dugite_serialization::haskell_snapshot::types::HaskellLedgerState,
        network: dugite_primitives::network::NetworkId,
    ) -> Result<Self, String> {
        use dugite_serialization::haskell_snapshot::types::*;

        // ── Tip ──────────────────────────────────────────────────────────
        let tip = Tip {
            point: Point::Specific(hs.tip_slot, hs.tip_hash),
            block_number: BlockNo(hs.tip_block_no),
        };

        // ── Protocol parameters ──────────────────────────────────────────
        let cur_pparams = hs.new_epoch_state.cur_pparams.clone();
        let prev_pparams = hs.new_epoch_state.prev_pparams.clone();
        // In Conway (proto >= 9), d = 0 (fully decentralized). The prev_d
        // field is a legacy cache; safe to set to 0/1 for Conway snapshots.
        let prev_d = dugite_primitives::transaction::Rational {
            numerator: 0,
            denominator: 1,
        };
        let prev_protocol_version_major = prev_pparams.protocol_version_major;

        // ── Delegations: (tag, Hash28) → Hash32 key, Hash28 pool value ──
        let mut delegations = HashMap::new();
        let mut reward_accounts = HashMap::new();
        let mut script_stake_credentials = std::collections::HashSet::new();
        let mut total_stake_key_deposits: u64 = 0;
        let mut stake_key_deposits = HashMap::new();
        let mut vote_delegations_map = HashMap::new();

        for ((tag, hash28), account) in &hs.new_epoch_state.cert_state.dstate.accounts {
            let cred_hash = haskell_credential_to_hash32(*tag, hash28);

            // Track script credentials
            if *tag == 1 {
                script_stake_credentials.insert(cred_hash);
            }

            // Delegation
            if let Some(pool_id) = &account.pool_delegation {
                delegations.insert(cred_hash, *pool_id);
            }

            // Reward balance (include zero-balance accounts — they are registered)
            reward_accounts.insert(cred_hash, Lovelace(account.balance));

            // Per-credential deposit tracking. Every registered account gets an
            // entry, a zero deposit included: the account's deposit lives in
            // the account in Haskell, so "registered, no deposit" is not a
            // state, and the refund checks treat a missing entry as corrupt.
            total_stake_key_deposits += account.deposit;
            stake_key_deposits.insert(cred_hash, account.deposit);

            // DRep vote delegation
            if let Some(drep) = &account.drep_delegation {
                let drep_native = convert_haskell_drep(drep);
                vote_delegations_map.insert(cred_hash, drep_native);
            }
        }

        // ── Pool registrations ───────────────────────────────────────────
        let mut pool_params_map = HashMap::new();
        let mut pool_deposits = HashMap::new();
        for (pool_id, pool) in &hs.new_epoch_state.cert_state.pstate.stake_pools {
            pool_params_map.insert(*pool_id, convert_pool_registration(*pool_id, pool, network));
            // Every registered pool gets an entry, a zero deposit included:
            // `spsDeposit` lives in the pool's state in Haskell, and POOLREAP
            // refunds that stored amount. A skipped zero would leave the
            // retirement to fall back to the CURRENT `ppPoolDeposit`.
            pool_deposits.insert(*pool_id, pool.deposit);
        }

        // `spsDelegators`, where the layout has it, against the accounts. They differ only on a
        // chain that has certified an invalid endorser block.
        let pools = &hs.new_epoch_state.cert_state.pstate.stake_pools;
        if !pools.is_empty() && pools.values().all(|pool| pool.delegators.is_some()) {
            let lists = |pool: &HaskellStakePoolState| pool.delegators.as_ref().map_or(0, Vec::len);
            let listed: usize = pools.values().map(lists).sum();
            let other = pools.iter().find_map(|(pool_id, pool)| {
                let mut of_pool = pool.delegators.iter().flatten();
                of_pool.find_map(|(tag, hash)| {
                    let account = haskell_credential_to_hash32(*tag, hash);
                    (delegations.get(&account) != Some(pool_id)).then_some((pool_id, hash))
                })
            });
            if let Some((pool_id, account)) = other {
                return Err(format!(
                    "pool {pool_id} lists the delegator {account}, which does not delegate to it"
                ));
            }
            if listed != delegations.len() {
                return Err(format!(
                    "the pools list {listed} delegators, and {} accounts delegate",
                    delegations.len()
                ));
            }
        }

        // ── Future pool params ───────────────────────────────────────────
        let mut future_pool_params = ImblHashMap::new();
        for (pool_id, pool) in &hs.new_epoch_state.cert_state.pstate.future_pool_params {
            future_pool_params.insert(*pool_id, convert_pool_registration(*pool_id, pool, network));
        }

        // ── Pending retirements ──────────────────────────────────────────
        let pending_retirements = hs.new_epoch_state.cert_state.pstate.retirements.clone();

        // ── Genesis delegates ────────────────────────────────────────────
        let genesis_delegates = hs
            .new_epoch_state
            .cert_state
            .dstate
            .genesis_delegates
            .clone();

        // ── Instantaneous rewards ────────────────────────────────────────
        //
        // The fork takes those of the last Babbage epoch into Conway (`TranslateEra ConwayEra
        // DState`, cardano-ledger 8af7a3a915), whose rules neither pay nor clear them.
        let dstate = &hs.new_epoch_state.cert_state.dstate;
        let pending_mir = |rewards: &HashMap<(u8, Hash28), u64>| -> HashMap<Hash32, i128> {
            rewards
                .iter()
                .map(|((tag, hash), coin)| {
                    (haskell_credential_to_hash32(*tag, hash), i128::from(*coin))
                })
                .collect()
        };
        let pending_mir_reserves = pending_mir(&dstate.i_rewards_reserves);
        let pending_mir_treasury = pending_mir(&dstate.i_rewards_treasury);
        // A transfer takes from one delta what it adds to the other (`Shelley/Rules/Deleg.hs`
        // L407-417). `mir_pot_deltas` is the way back.
        let to_treasury = i128::from(dstate.delta_treasury);
        if i128::from(dstate.delta_reserves) != -to_treasury {
            return Err(format!(
                "InstantaneousRewards: deltaReserves {} and deltaTreasury {} do not add up to zero",
                dstate.delta_reserves, dstate.delta_treasury
            ));
        }

        // ── Parts that are left out ──────────────────────────────────────
        let entries = hs.new_epoch_state.skipped_utxo_entries;
        if entries > 0 {
            warn!(
                entries,
                "The imported state file holds UTxO entries itself, where cardano-node writes \
                 none. They are left out, the UTxO comes from the tables file"
            );
        }

        // ── Opcert counters ──────────────────────────────────────────────
        let opcert_counters = hs.praos_state.opcert_counters.clone();

        // The ledger and the header state both have the announcement of the last header, only the
        // latter with the issuer.
        let announced_by = match (hs.last_eb_announcement, hs.praos_state.leios_announcement) {
            (None, _) => Hash28::ZERO,
            (
                Some(eb),
                Some(dugite_serialization::haskell_snapshot::types::HaskellCertifiable::Announced(
                    issuer,
                    announcement,
                )),
            ) if announcement == eb.announcement => issuer,
            (Some(_), other) => {
                return Err(format!(
                    "lsLastEbAnnouncement is not what the header state has: {other:?}"
                ))
            }
        };

        // ── Epoch block production ───────────────────────────────────────
        let epoch_blocks_by_pool = hs.new_epoch_state.blocks_made_cur.clone();
        let epoch_block_count: u64 = epoch_blocks_by_pool.values().sum();

        // ── Stake snapshots ──────────────────────────────────────────────
        //
        // The owners of a pool are those its snapshot holds, not those
        // registered now; see `convert_stake_snapshot`.
        let wire = &hs.new_epoch_state.snapshots;
        // The mark keeps the epoch the file has: `DecShareCBOR MarkSnapShot` compares
        // `msEpochNo` with nothing and seats the committee for the epoch after it
        // (cardano-ledger-core 12.0.1 `State/SnapShots.hs` L428-435, L456-471). It is not always
        // the epoch of the state: `emptySnapShots` has a mark of epoch 0 (L615-619), and the
        // translation from Byron starts from it in whatever epoch Shelley begins
        // (`Shelley/API/ByronTranslation.hs` L149), 208 on mainnet, up to the next boundary.
        // cardano-node 11.0.1 writes no `msEpochNo`.
        let mut mark_snapshot = convert_stake_snapshot(
            &wire.mark,
            wire.mark_epoch.unwrap_or(hs.epoch),
            &pool_params_map,
            network,
        )
        .map_err(|e| format!("mark snapshot: {e}"))?;
        mark_snapshot.leios_committee_size = wire.mark_leios_committee_size;
        mark_snapshot.leios_max_key_age = wire.mark_leios_max_key_age;
        let mark_active_stake = mark_snapshot.total_active_stake();
        let mut set_snapshot = convert_stake_snapshot(
            &hs.new_epoch_state.snapshots.set,
            EpochNo(hs.epoch.0.saturating_sub(1)),
            &pool_params_map,
            network,
        )
        .map_err(|e| format!("set snapshot: {e}"))?;
        // cardano-node keeps the committee beside the `set` instead of the size and the age it
        // was selected with. The number of seats selects the same pools as the size did. The age
        // is that of the mark, unless a parameter change lies between: then the check fails.
        set_snapshot.leios_committee_size = u16::try_from(wire.set_leios_committee.len())
            .map_err(|_| "ssLeiosCommittee: more than 65535 seats".to_string())?;
        if !wire.set_leios_committee.is_empty() {
            set_snapshot.leios_max_key_age = wire.mark_leios_max_key_age;
        }
        check_imported_leios_committee(&set_snapshot, &wire.set_leios_committee)?;
        let go_snapshot = convert_stake_snapshot(
            &hs.new_epoch_state.snapshots.go,
            EpochNo(hs.epoch.0.saturating_sub(2)),
            &pool_params_map,
            network,
        )
        .map_err(|e| format!("go snapshot: {e}"))?;

        // bprev = previous epoch's block production (used by RUPD)
        let bprev_blocks_by_pool = hs.new_epoch_state.blocks_made_prev.clone();
        let bprev_block_count: u64 = bprev_blocks_by_pool.values().sum();

        let snapshots = EpochSnapshots {
            mark: Some(mark_snapshot),
            set: Some(set_snapshot),
            go: Some(go_snapshot),
            ss_fee: dugite_primitives::value::Pot::from(Lovelace(hs.new_epoch_state.snapshots.fee)),
            bprev_block_count,
            bprev_blocks_by_pool: Arc::new(bprev_blocks_by_pool),
            rupd_ready: true,
        };

        // ── Governance state ─────────────────────────────────────────────
        let mut gov = GovernanceState::default();

        // DRep registrations
        for ((tag, hash28), drep_state) in &hs.new_epoch_state.cert_state.vstate.dreps {
            let cred = if *tag == 0 {
                Credential::VerificationKey(*hash28)
            } else {
                Credential::Script(*hash28)
            };
            let cred_hash = cred.to_typed_hash32();
            let anchor = drep_state.anchor.as_ref().map(|(url, hash)| Anchor {
                url: url.clone(),
                data_hash: *hash,
            });
            gov.dreps.insert(
                cred_hash,
                DRepRegistration {
                    credential: cred,
                    deposit: Lovelace(drep_state.deposit),
                    anchor,
                    registered_epoch: EpochNo(0), // Not tracked in Haskell snapshot
                    drep_expiry: drep_state.expiry,
                    active: hs.epoch.0 <= drep_state.expiry.0,
                    // Filled in below, once the forward map is available.
                    delegs: Default::default(),
                },
            );
        }

        // Vote delegations
        gov.vote_delegations = vote_delegations_map.into_iter().collect();

        // The live registry's `drepDelegs`, rebuilt from the forward map (#1084).
        //
        // The decoder does read the set (`HaskellDRepState::delegators`), and the
        // imported pulser's frozen DReps use it as decoded. Here it is rebuilt.
        //
        // Rebuilding is EXACT from protocol version 10 on. There the
        // hard-fork rule `updateDRepDelegations` reindexes every set from the
        // accounts map, and PV10+ delegation processing keeps the two in step,
        // so `delegs` and the forward map agree by construction. Below PV10
        // they do NOT — ledger #4772 leaves stale entries — but a Mithril
        // snapshot tracks the live chain, and preprod and mainnet are both past
        // that fork. If a PV9 snapshot ever has to be imported, take the decoded
        // set instead.
        for (stake_cred, drep) in gov.vote_delegations.iter() {
            if let Some(target) = drep.credential_hash32() {
                if let Some(state) = gov.dreps.get_mut(&target) {
                    state.delegs.insert(*stake_cred);
                }
            }
        }

        // Committee state
        for ((tag, hash28), auth) in &hs.new_epoch_state.cert_state.vstate.committee_state {
            let cold_hash = haskell_credential_to_hash32(*tag, hash28);
            if *tag == 1 {
                gov.script_committee_credentials.insert(cold_hash);
            }
            match auth {
                HaskellCommitteeAuth::Hot(hot_tag, hot_hash) => {
                    let hot_h32 = haskell_credential_to_hash32(*hot_tag, hot_hash);
                    gov.committee_hot_keys.insert(cold_hash, hot_h32);
                    if *hot_tag == 1 {
                        gov.script_committee_hot_credentials.insert(hot_h32);
                    }
                }
                HaskellCommitteeAuth::Resigned(anchor) => {
                    let a = anchor.as_ref().map(|(url, hash)| Anchor {
                        url: url.clone(),
                        data_hash: *hash,
                    });
                    gov.committee_resigned.insert(cold_hash, a);
                }
            }
        }

        // Constitutional Committee membership + threshold.  The Haskell
        // snapshot stores the canonical `Committee` value (members map +
        // voting threshold) inside `cgsCommittee` in the gov-state CBOR;
        // upstream parsing captures it verbatim as `committee_raw` bytes.
        // Without decoding it here, `committee_expiration` would contain
        // only the Conway-genesis seeds — so any UpdateCommittee action
        // enacted before the snapshot anchor (e.g. preview tx ac99…
        // enacted at epoch 1011 adding 7 of 8 current members) would be
        // invisible to `query committee-state` and to CC quorum logic.
        // See issue #485 (P0).
        //
        // `cgsCommittee = SNothing` is the NO-CONFIDENCE state, which is not
        // the same thing as a committee with no members (`SJust` of an empty
        // `Committee`). RATIFY reads the difference at
        // `Conway/Governance/Internal.hs` L377 and L508
        // (`isElectedCommittee = isSJust ... ensCommitteeL`) and picks the
        // committee-no-confidence thresholds for `UpdateCommittee` when it is
        // `SNothing`; ENACT sets it for a `NoConfidence` action
        // (`Conway/Rules/Enact.hs` L104-107) and clears it for an
        // `UpdateCommittee` (L108-111). dugite's `no_confidence` is that bit.
        gov.no_confidence = hs.new_epoch_state.gov_state.committee_raw.is_none();
        if let Some(raw) = &hs.new_epoch_state.gov_state.committee_raw {
            match dugite_serialization::haskell_snapshot::govstate::decode_committee(raw) {
                Ok((committee, _consumed)) => {
                    use dugite_primitives::transaction::Rational;
                    for ((cold_tag, cold_hash28), expiry) in &committee.members {
                        let cold = haskell_credential_to_hash32(*cold_tag, cold_hash28);
                        gov.committee_expiration.insert(cold, EpochNo(*expiry));
                        if *cold_tag == 1 {
                            gov.script_committee_credentials.insert(cold);
                        }
                    }
                    let (num, den) = committee.threshold;
                    gov.committee_threshold = Some(Rational {
                        numerator: num,
                        denominator: den,
                    });
                }
                Err(e) => {
                    return Err(format!(
                        "cgsCommittee does not decode: {e}; refusing to import a state \
                         with the wrong committee"
                    ));
                }
            }
        }

        // Dormant epochs
        gov.num_dormant_epochs = hs.new_epoch_state.cert_state.vstate.dormant_epochs;

        // Constitution
        if let Some(ref c) = hs.new_epoch_state.gov_state.constitution {
            gov.constitution = Some(haskell_gov_import::convert_constitution(c));
        }

        // ── Proposals (issue #670) ──────────────────────────────────────
        //
        // Haskell stores active governance proposals in `gov_state.proposals_raw`
        // as a CBOR list of `GovActionState` records. dugite mirrors this
        // verbatim in `gov.proposals` (an `OMap GovActionId ProposalState`).
        // Each `GovActionState` carries:
        //   * the full `ProposalProcedure` (deposit, return_addr, gov_action,
        //     anchor)
        //   * the per-voter `gas{Committee,DRep,StakePool}Votes` maps —
        //     tallied here into `(yes_votes, no_votes, abstain_votes)` and
        //     also expanded into `gov.votes_by_action` for parity with the
        //     from-genesis replay path.
        //   * `gasProposedIn` and `gasExpiresAfter` epoch numbers.
        //
        // Without this decode the imported ledger had `proposals.len() = 0`
        // and `governance` diverged from the from-genesis ledger by the
        // full proposal-state payload (~5.7 MB on preview epoch 1308).
        match dugite_serialization::haskell_snapshot::decode_proposals_with_roots(
            &hs.new_epoch_state.gov_state.proposals_raw,
            hs.era,
        ) {
            Ok(decoded) => {
                // ── Enacted roots (`pRoots` / `toPrevGovActionIds`) ──────
                //
                // #898: these MUST come from the snapshot. They record the
                // last *enacted* action per purpose and are not recoverable
                // from the active proposal set — a purpose's root is usually
                // far older than any in-flight proposal, and may have no live
                // descendants at all.
                //
                // Leaving them `None` makes the GOV rule (`proposalsAddAction`
                // / `prev_action_matches_enacted_root`) silently drop every
                // later proposal that legitimately chains onto a real root.
                // On preview that dropped an `UpdateCommittee` proposal, so
                // its 1000-ADA deposit was never refunded to the return
                // account; that account's snapshot stake stayed
                // 1_000_000_000 lovelace below Haskell's, which depressed
                // `totalActiveStake` → every pool's `appPerf` → every reward,
                // until an exact-drain withdrawal failed and chain advance
                // halted permanently.
                let to_gid =
                    |id: &dugite_serialization::haskell_snapshot::types::HaskellGovActionId| {
                        GovActionId {
                            transaction_id: id.tx_hash,
                            action_index: id.index as u32,
                        }
                    };
                gov.enacted_pparam_update = decoded.roots.pparam_update.as_ref().map(to_gid);
                gov.enacted_hard_fork = decoded.roots.hard_fork.as_ref().map(to_gid);
                gov.enacted_committee = decoded.roots.committee.as_ref().map(to_gid);
                gov.enacted_constitution = decoded.roots.constitution.as_ref().map(to_gid);
                info!(
                    pparam_update = ?gov.enacted_pparam_update.as_ref().map(|i| i.transaction_id.to_hex()),
                    hard_fork = ?gov.enacted_hard_fork.as_ref().map(|i| i.transaction_id.to_hex()),
                    committee = ?gov.enacted_committee.as_ref().map(|i| i.transaction_id.to_hex()),
                    constitution = ?gov.enacted_constitution.as_ref().map(|i| i.transaction_id.to_hex()),
                    "Loaded enacted governance roots from Haskell snapshot"
                );

                let haskell_proposals = decoded.actions;
                let proposal_count = haskell_proposals.len();
                for (submission_index, gas) in haskell_proposals.into_iter().enumerate() {
                    // `decode_proposals_with_roots` returns entries in the order
                    // they appear on the wire, which is a `StrictSeq` that
                    // preserves the Haskell `Proposals` OMap's insertion
                    // (on-chain submission) order, so the enumeration index is a
                    // faithful reconstruction of `submission_index` (#799).
                    let (action_id, state, votes) =
                        haskell_gov_import::convert_gov_action_state(&gas, submission_index as u64);
                    gov.proposals.insert(action_id.clone(), state);
                    if !votes.is_empty() {
                        gov.votes_by_action.insert(action_id, votes);
                    }
                }
                // #799: seed the monotonic submission counter past every
                // reconstructed proposal so that proposals submitted AFTER
                // this snapshot import get strictly higher `submission_index`
                // values than all pre-existing ones (correct relative
                // ordering for the ratification tie-break sort). Without
                // this, `gov.proposal_count` stays at its `Default` (0),
                // colliding with `submission_index: 0` assigned above to the
                // first reconstructed proposal.
                gov.proposal_count = gov.proposal_count.max(proposal_count as u64);

                // The proposal forest (`pRoots`, `pGraph`). Enactment and
                // expiry remove an action WITH its descendants and an enacted
                // action's siblings WITH theirs (Haskell `Proposals.hs`
                // `proposalsApplyEnactment`, `Epoch.hs` L318-333), and read it
                // from the live state. Built here, in submission order, from
                // the roots just loaded.
                let (roots, graph) = governance::rebuild_forest_from_flat(
                    &gov.proposals,
                    &gov.enacted_pparam_update,
                    &gov.enacted_hard_fork,
                    &gov.enacted_committee,
                    &gov.enacted_constitution,
                );
                gov.proposal_roots = roots;
                gov.proposal_graph = graph;
                info!(
                    proposal_count,
                    "Loaded active governance proposals from Haskell snapshot"
                );
            }
            Err(e) => {
                return Err(format!(
                    "cgsProposals does not decode: {e}; refusing to import a state \
                     with the wrong proposal set"
                ));
            }
        }

        // ── cgsFuturePParams ────────────────────────────────────────────
        //
        // `Cardano.Ledger.State.Governance` L90-102 (`FuturePParams`) and its
        // codec L150-162: `Sum _ 0` / `Sum _ 1 !> pp` / `Sum _ 2 !> maybe pp`.
        // The three arms are carried verbatim; `Potential Nothing` and
        // `Potential (Just pp)` stay distinct because `predictFuturePParams`
        // (`Conway/Governance.hs` L303-327) reopens only `Potential`, and
        // `solidifyFuturePParams` collapses them differently.
        gov.future_pparams = {
            let g = &hs.new_epoch_state.gov_state;
            match (g.future_pparams_tag, g.future_pparams.as_ref()) {
                (0, None) => FuturePParams::NoPParamsUpdate,
                (1, Some(pp)) => FuturePParams::DefinitePParamsUpdate(Box::new(pp.clone())),
                (2, None) => FuturePParams::PotentialPParamsUpdate(None),
                (2, Some(pp)) => FuturePParams::PotentialPParamsUpdate(Some(Box::new(pp.clone()))),
                // The decoder produces only the four combinations above.
                (tag, payload) => unreachable!(
                    "decode_future_pparams yields no (tag {tag}, payload {}) combination",
                    payload.is_some()
                ),
            }
        };

        // ── cgsDRepPulsingState ─────────────────────────────────────────
        //
        // Built last: it reads the committee, enacted roots, vote delegations
        // and live proposals assembled above (see `haskell_gov_import`).
        if let Some(pulser) = &hs.new_epoch_state.gov_state.drep_pulsing {
            let converted = haskell_gov_import::convert_drep_pulsing_state(
                pulser,
                hs.epoch,
                hs.new_epoch_state.treasury,
                mark_active_stake,
                &gov,
            );
            info!(
                enacted = converted.ratify_state.enacted.len(),
                expired = converted.ratify_state.expired.len(),
                delayed = converted.ratify_state.delayed,
                pulser_proposals = converted.snapshot.proposals.len(),
                drep_distr = converted.snapshot.drep_distr.len(),
                "Loaded the frozen DRep pulser from Haskell snapshot"
            );
            gov.drep_pulsing_state = Some(converted);
        }

        // ── Build stake distribution from mark snapshot ──────────────────
        // The "instant stake" from Haskell is the authoritative source.
        let mut stake_map = HashMap::new();
        for ((tag, hash28), lovelace) in &hs.new_epoch_state.instant_stake {
            let cred_hash = haskell_credential_to_hash32(*tag, hash28);
            stake_map.insert(cred_hash, Lovelace(*lovelace));
        }

        info!(
            epoch = hs.epoch.0,
            tip_slot = hs.tip_slot.0,
            tip_block = hs.tip_block_no,
            treasury = hs.new_epoch_state.treasury,
            reserves = hs.new_epoch_state.reserves,
            delegations = delegations.len(),
            pools = pool_params_map.len(),
            reward_accounts = reward_accounts.len(),
            dreps = gov.dreps.len(),
            stake_keys = stake_map.len(),
            "Building LedgerState from Haskell snapshot"
        );

        let state = LedgerState {
            utxo: UtxoSubState {
                utxo_set: UtxoSet::new(),
                diff_seq: DiffSeq::new(),
                epoch_fees: dugite_primitives::value::Pot::from(Lovelace(hs.new_epoch_state.fees)),
                pending_donations: dugite_primitives::value::Pot::from(Lovelace(
                    hs.new_epoch_state.donation,
                )),
            },
            certs: CertSubState {
                // Convert std::HashMap (built above) → imbl::HashMap for CertSubState.
                delegations: delegations.into_iter().collect::<ImblHashMap<_, _>>(),
                pool_params: Arc::new(pool_params_map),
                future_pool_params,
                pending_retirements,
                // `psVRFKeyHashes`, taken from the snapshot rather than
                // recomputed. The decoder has always read PState's field [0]
                // (`map(bytes(32) -> uint)`) — it simply had no destination
                // until #1085 gave it one.
                //
                // Deriving it from the pool set here would be wrong for the
                // reason documented at `CertSubState::vrf_key_hashes`: after a
                // POOLREAP that deletes a superseded key still held by another
                // pool, upstream's map and any derived count disagree. A
                // Mithril import lands at PV11 on every live network, which is
                // exactly where the rule is enforced.
                vrf_key_hashes: hs
                    .new_epoch_state
                    .cert_state
                    .pstate
                    .vrf_key_hashes
                    .iter()
                    .map(|(h, c)| (*h, *c))
                    .collect::<ImblHashMap<_, _>>(),
                reward_accounts: reward_accounts.into_iter().collect::<ImblHashMap<_, _>>(),
                stake_key_deposits: stake_key_deposits
                    .into_iter()
                    .collect::<ImblHashMap<_, _>>(),
                pool_deposits,
                total_stake_key_deposits,
                pointer_map: HashMap::new(), // Conway era: pointers excluded
                stake_distribution: StakeDistributionState { stake_map },
                script_stake_credentials,
                pending_mir_reserves,
                pending_mir_treasury,
                pending_mir_delta_reserves: to_treasury.max(0),
                pending_mir_delta_treasury: (-to_treasury).max(0),
                bls_key_hashes: hs
                    .new_epoch_state
                    .cert_state
                    .pstate
                    .bls_key_hashes
                    .iter()
                    .copied()
                    .collect(),
                // Checked above for the delegators of pools.
                unusual: Default::default(),
            },
            gov: GovSubState {
                governance: Arc::new(gov),
            },
            consensus: ConsensusSubState {
                evolving_nonce: hs.praos_state.evolving_nonce,
                candidate_nonce: hs.praos_state.candidate_nonce,
                epoch_nonce: hs.praos_state.epoch_nonce,
                previous_epoch_nonce: hs.praos_state.previous_epoch_nonce,
                lab_nonce: hs.praos_state.lab_nonce,
                last_epoch_block_nonce: hs.praos_state.last_epoch_block_nonce,
                // Haskell snapshots are imported for current-era (Conway) state
                // where ppExtraEntropy was removed → always NeutralNonce.
                extra_entropy: dugite_primitives::nonce::Nonce::Neutral,
                rolling_nonce: Hash32::ZERO,
                first_block_hash_of_epoch: None,
                prev_epoch_first_block_hash: None,
                epoch_blocks_by_pool: Arc::new(epoch_blocks_by_pool),
                epoch_block_count,
                opcert_counters,
            },
            epochs: EpochSubState {
                snapshots,
                treasury: Lovelace(hs.new_epoch_state.treasury),
                reserves: Lovelace(hs.new_epoch_state.reserves),
                pending_reward_update: None,
                // Carried across from the imported snapshot rather than reset.
                // The likelihoods are a 0.9-decayed accumulator over every past
                // epoch, so a fresh node that drops them needs ~20 epochs to
                // converge and reports plausible-but-wrong rankings the whole
                // time, with nothing to signal that it is wrong.
                non_myopic: non_myopic::NonMyopic::from_haskell_snapshot(
                    &hs.new_epoch_state.non_myopic,
                ),
                last_applied_rupd: None,
                pending_pp_updates: BTreeMap::new(),
                future_pp_updates: BTreeMap::new(),
                ptr_stake: HashMap::new(), // Conway: pointers excluded
                ptr_stake_excluded: true,  // Conway: already excluded
                protocol_params: cur_pparams,
                prev_protocol_params: prev_pparams,
                prev_protocol_version_major,
                prev_d,
                rupd_addrs_rew: None, // #11: captured at startStep during apply
                rupd_pulser_started: false,
                rupd_monetary: None,
                rupd_snapshot: None,
                rupd_fold: Default::default(),
                rupd_pulses: 0,
                pending_avvm_return: 0,
            },
            header_history: None,
            tip,
            era: hs.era,
            pending_era_transition: None,
            // The eras of epoch 0 come from the configuration (`eras_of_own_epochs`).
            era_starts: hs
                .era_starts
                .iter()
                .filter(|(_, epoch)| epoch.0 > 0)
                .copied()
                .collect(),
            blocks_after_voting: hs.blocks_after_voting,
            last_eb_announcement: hs.last_eb_announcement.map(|eb| EbAnnouncement {
                announcement: eb.announcement,
                issuer: announced_by,
                slot: eb.slot,
                header_hash: eb.header_hash,
                is_applied: eb.is_applied,
            }),
            epoch: hs.epoch,
            // Genesis-derived fields — caller applies via set_epoch_length() etc.
            epoch_length: 432000,
            shelley_transition_epoch: 0,
            byron_epoch_length: 0,
            slot_config: SlotConfig::default(), // Will be set by set_slot_config()
            genesis_hash: Hash32::ZERO,         // Will be set by set_genesis_hash()
            genesis_delegates,
            // Conway adds none, but adopts those that were pending when it began
            // (`adoptGenesisDelegs` in TICK, which every era runs).
            future_gen_delegs: hs
                .new_epoch_state
                .cert_state
                .dstate
                .future_gen_delegs
                .clone(),
            // Mithril import lands at a Shelley+ tip — default-empty and
            // never read (design doc §3.3).
            byron: crate::eras::byron::ByronSubState::default(),
            update_quorum: 5,
            hard_fork_triggers: Default::default(),
            node_network: None,             // Will be set by caller
            kes_key_lifetime: 62 * 129_600, // Will be set by caller
            network_magic: dugite_primitives::network::NetworkId::Mainnet.magic(), // Will be set by caller
            // Will be recalculated by set_epoch_length()
            randomness_stabilisation_window: 0,
            stability_window_3kf: 0,
            security_param: 0,         // Will be set by set_epoch_length()
            conway_genesis_init: None, // Will be set by caller
            dijkstra_genesis: None,    // Will be set by caller
            max_lovelace_supply: MAX_LOVELACE_SUPPLY, // Set by `apply_genesis_config`
            genesis_config: None,
            phase2_apply_horizon: None,
            endorser_blocks: None,
        };

        // The imported pulser's plan must reproduce, through this node's own
        // boundary code, the enact state cardano-node wrote next to it.
        if let Some(plan) = state.gov.governance.ratify_plan() {
            governance::check_imported_plan_outcome(
                plan,
                state.epoch,
                &state.epochs,
                &state.certs,
                &state.gov,
            )?;
        }
        // And the parameters it leads to must be the ones the snapshot forecasts.
        governance::check_imported_forecast(
            &state.gov.governance.future_pparams,
            state.gov.governance.ratify_plan(),
        )?;
        Ok(state)
    }

    /// Set `f` (the active-slot coefficient) on every protocol-parameter value
    /// an import decoded from a CBOR `PParams`, which carries no `f`.
    ///
    /// Beyond the live and previous parameters this covers the two copies the
    /// governance state holds from the same wire: `cgsFuturePParams` and the
    /// frozen pulser's `ensCurPParams`. Leaving them at the decoder's default
    /// would make them differ from the live parameters in one field the moment
    /// `predictFuturePParams` copies the pulser's value into `futurePParams`.
    pub fn set_imported_active_slots_coeff(&mut self, f: dugite_primitives::transaction::Rational) {
        self.epochs.protocol_params.active_slots_coeff = f.clone();
        self.epochs.prev_protocol_params.active_slots_coeff = f.clone();
        let g = Arc::make_mut(&mut self.gov.governance);
        match &mut g.future_pparams {
            FuturePParams::DefinitePParamsUpdate(pp)
            | FuturePParams::PotentialPParamsUpdate(Some(pp)) => pp.active_slots_coeff = f.clone(),
            _ => {}
        }
        if let Some(p) = g.drep_pulsing_state.as_mut() {
            p.ratify_state.cur_pparams.active_slots_coeff = f;
        }
    }

    /// Set the slot configuration for Plutus time conversion
    pub fn set_slot_config(&mut self, slot_config: SlotConfig) {
        self.slot_config = slot_config;
        debug!(
            "Ledger: slot config (zero_time={}, zero_slot={}, slot_length={})",
            slot_config.zero_time, slot_config.zero_slot, slot_config.slot_length,
        );
    }

    /// Clone without UTxO data — for LedgerSeq checkpoints.
    ///
    /// Returns a LedgerState that has no UTxO set ([`UtxoSet::absent`]) and an
    /// empty DiffSeq. All non-UTxO state (delegations, pools, rewards,
    /// governance, epochs, consensus) is cloned normally.
    pub fn clone_without_utxos(&self) -> Self {
        self.clone_with(self.certs.clone(), self.epochs.clone())
    }

    /// A copy to answer local queries from, made under the ledger's lock: without the UTxO
    /// set, and without the parts of the reward calculation that no query reads as they are
    /// (`EpochSubState::clone_for_queries`).
    ///
    /// Everything of the size of the chain in it is shared with the original, except
    /// `stake_map` and `script_stake_credentials`, which are copied. The original pays for
    /// what is shared when it changes it while the copy lives, so drop the copy soon.
    pub fn clone_for_queries(&self) -> Self {
        self.clone_with(self.certs.clone(), self.epochs.clone_for_queries())
    }

    /// A copy to judge the mempool on while blocks are applied, made under the ledger's lock.
    /// Its UTxO set is [`UtxoSet::as_it_is`].
    ///
    /// Everything of the size of the chain in it is shared with the original. The two maps over
    /// all accounts that are not persistent, the instant stake and the markers of script
    /// credentials, are left out: no rule for a transaction reads them.
    pub fn clone_for_mempool(&self) -> Self {
        let c = &self.certs;
        // Without `mark`, which also stands in for `set`, the stake of the live delegations elects
        // leaders ([`Self::pool_distribution_for_slot`]).
        let stake_distribution = match self.epochs.snapshots.mark {
            Some(_) => StakeDistributionState::default(),
            None => c.stake_distribution.clone(),
        };
        let certs = CertSubState {
            stake_distribution,
            script_stake_credentials: Default::default(),
            delegations: c.delegations.clone(),
            pool_params: Arc::clone(&c.pool_params),
            future_pool_params: c.future_pool_params.clone(),
            pending_retirements: c.pending_retirements.clone(),
            vrf_key_hashes: c.vrf_key_hashes.clone(),
            bls_key_hashes: c.bls_key_hashes.clone(),
            unusual: c.unusual.clone(),
            reward_accounts: c.reward_accounts.clone(),
            stake_key_deposits: c.stake_key_deposits.clone(),
            pool_deposits: c.pool_deposits.clone(),
            total_stake_key_deposits: c.total_stake_key_deposits,
            pointer_map: c.pointer_map.clone(),
            pending_mir_reserves: c.pending_mir_reserves.clone(),
            pending_mir_treasury: c.pending_mir_treasury.clone(),
            pending_mir_delta_reserves: c.pending_mir_delta_reserves,
            pending_mir_delta_treasury: c.pending_mir_delta_treasury,
        };
        let mut copy = self.clone_with(certs, self.epochs.clone_for_queries());
        copy.utxo.utxo_set = self.utxo.utxo_set.as_it_is();
        copy
    }

    /// What `nesRu` is computed from, or `None` while there is no pulser.
    pub fn reward_update_inputs(&self) -> Option<RewardUpdateInputs> {
        self.epochs.rupd_snapshot.as_ref()?;
        Some(RewardUpdateInputs {
            epochs: self.epochs.for_reward_update(),
            reward_accounts: self.certs.reward_accounts.clone(),
            epoch_length: self.epoch_length,
            shelley_transition_epoch: self.shelley_transition_epoch,
            max_lovelace_supply: self.max_lovelace_supply,
        })
    }

    /// The state without its UTxO set, with these as its certificate and epoch parts.
    fn clone_with(&self, certs: CertSubState, epochs: EpochSubState) -> Self {
        LedgerState {
            utxo: UtxoSubState {
                utxo_set: UtxoSet::absent(),
                diff_seq: DiffSeq::new(),
                epoch_fees: self.utxo.epoch_fees,
                pending_donations: self.utxo.pending_donations,
            },
            certs,
            gov: self.gov.clone(),
            consensus: self.consensus.clone(),
            epochs,
            header_history: self.header_history.clone(),
            tip: self.tip.clone(),
            era: self.era,
            pending_era_transition: self.pending_era_transition,
            era_starts: self.era_starts.clone(),
            blocks_after_voting: self.blocks_after_voting,
            last_eb_announcement: self.last_eb_announcement,
            epoch: self.epoch,
            epoch_length: self.epoch_length,
            shelley_transition_epoch: self.shelley_transition_epoch,
            byron_epoch_length: self.byron_epoch_length,
            slot_config: self.slot_config,
            genesis_hash: self.genesis_hash,
            genesis_delegates: self.genesis_delegates.clone(),
            future_gen_delegs: self.future_gen_delegs.clone(),
            byron: self.byron.clone(),
            update_quorum: self.update_quorum,
            hard_fork_triggers: self.hard_fork_triggers.clone(),
            node_network: self.node_network,
            network_magic: self.network_magic,
            randomness_stabilisation_window: self.randomness_stabilisation_window,
            stability_window_3kf: self.stability_window_3kf,
            security_param: self.security_param,
            kes_key_lifetime: self.kes_key_lifetime,
            conway_genesis_init: self.conway_genesis_init.clone(),
            dijkstra_genesis: self.dijkstra_genesis.clone(),
            max_lovelace_supply: self.max_lovelace_supply,
            genesis_config: self.genesis_config.clone(),
            phase2_apply_horizon: None,
            endorser_blocks: None,
        }
    }

    /// Configure the epoch length (from Shelley genesis)
    /// Re-derive the stability windows and the RUPD pulser flag after genesis
    /// protocol parameters have been applied (#1072).
    ///
    /// # Why this is separate from [`Self::set_epoch_length`]
    ///
    /// `set_epoch_length` computes `4k/f` from
    /// `active_slot_coeff_rational()`, but the Mithril / Haskell-snapshot
    /// import path calls it BEFORE it copies `active_slots_coeff` out of
    /// genesis — the decoded `array(31)` PParams carry no `f`, so the default
    /// `0.05` is used. That was harmless while the window fed only the pv<=6
    /// reward prefilter; it is not harmless now that the window decides whether
    /// a reward update happens AT ALL, in every era. On an `f = 0.5` network
    /// the window would be 10x too wide.
    ///
    /// It also derives `rupd_pulser_started`. An imported ledger is NOT a fresh
    /// one: if its tip slot is already past `epoch_first + 4k/f` then the chain
    /// has seen a qualifying block and Haskell's imported `NewEpochState`
    /// carries `nesRu = SJust`. Starting at `false` would skip a reward update
    /// Haskell applies — the same permanent divergence #1072 is about, arriving
    /// through the import path instead.
    ///
    /// Call AFTER genesis params are in `epochs.protocol_params`.
    pub fn finalise_genesis_derived_windows(&mut self) {
        self.set_epoch_length(self.epoch_length, self.security_param);

        let epoch_first = self.first_slot_of_epoch(self.epoch.0);
        let window = crate::state::reward_pulser::RewardWindow::new(
            epoch_first,
            self.randomness_stabilisation_window,
        );
        let tip_slot = self
            .tip
            .point
            .slot()
            .unwrap_or(dugite_primitives::time::SlotNo(0));
        self.epochs.rupd_pulser_started =
            window.classify(tip_slot) != crate::state::reward_pulser::RewardTiming::TooEarly;
    }

    /// `leiosMaxKeyAge`: for how many epochs after its registration the BLS key of a pool counts
    /// for the Leios committee (cardano-ledger 12.0.1, `Dijkstra/Rules/Snap.hs` L177-179).
    pub fn leios_max_key_age(&self) -> u32 {
        let epochs = self.kes_key_lifetime.div_ceil(self.epoch_length.max(1));
        u32::try_from(epochs.saturating_add(2)).unwrap_or(u32::MAX)
    }

    pub fn set_epoch_length(&mut self, epoch_length: u64, security_param: u64) {
        self.epoch_length = epoch_length;
        self.security_param = security_param;
        // Compute BOTH stability windows:
        //   randomness_stabilisation_window = ceiling(4k/f) — Conway+ candidate freeze
        //   stability_window_3kf            = ceiling(3k/f) — Alonzo/Babbage candidate freeze
        let (f_num, f_den) = self.epochs.protocol_params.active_slot_coeff_rational();
        self.randomness_stabilisation_window =
            dugite_primitives::protocol_params::ceiling_div_by_rational(
                4,
                security_param,
                f_num,
                f_den,
            );
        self.stability_window_3kf = dugite_primitives::protocol_params::ceiling_div_by_rational(
            3,
            security_param,
            f_num,
            f_den,
        );
        debug!(
            "Ledger: epoch length={}, rsw_4kf={}, sw_3kf={}, k={}",
            epoch_length,
            self.randomness_stabilisation_window,
            self.stability_window_3kf,
            security_param,
        );
    }

    /// Configure the Byron→Shelley hard fork boundary.
    ///
    /// `shelley_transition_epoch` is the number of Byron epochs before
    /// Shelley starts (e.g. mainnet=208, guild=2, preview=0).
    /// `byron_epoch_length` is 10*k in Byron slots.
    /// `network_magic` is the chain's `ProtocolMagicId` — see
    /// [`LedgerState::network_magic`]'s doc. Threaded here (rather than a
    /// separate setter) so every caller that configures the Byron/Shelley
    /// boundary is compiler-forced to supply it too, since both are
    /// genesis-derived and always known together at every call site.
    pub fn set_shelley_transition(
        &mut self,
        shelley_transition_epoch: u64,
        byron_epoch_length: u64,
        network_magic: u64,
    ) {
        self.shelley_transition_epoch = shelley_transition_epoch;
        self.byron_epoch_length = byron_epoch_length;
        self.network_magic = network_magic;
        // The ledger's network (Haskell `Globals.networkId`), read by the UTXO
        // rules `WrongNetwork`, `WrongNetworkWithdrawal` and
        // `WrongNetworkInTxBody` and the POOL rule `WrongNetworkPOOL`. Every
        // startup path calls this setter, so the network is configured
        // wherever block apply runs. This is the FALLBACK, derived from the
        // magic (only mainnet's magic is Mainnet); a node with a Shelley
        // genesis then sets the genesis `networkId` via `set_node_network`.
        // Before this, only the Haskell-snapshot import set it, so a node
        // synced from genesis or from its own snapshot skipped every one of
        // those rules in block apply.
        self.node_network = Some(
            if network_magic == dugite_primitives::network::NetworkId::Mainnet.magic() {
                dugite_primitives::network::NetworkId::Mainnet
            } else {
                dugite_primitives::network::NetworkId::Testnet
            },
        );
        debug!(
            "Ledger: Shelley transition at epoch {}, byron_epoch_len={}, network_magic={}",
            shelley_transition_epoch, byron_epoch_length, network_magic,
        );
    }

    /// Compute the HFC epoch number for a given absolute slot.
    ///
    /// Uses the CNCLI formula: for slots in the Shelley era,
    /// epoch = shelley_transition_epoch + (slot - byron_slots) / epoch_length
    /// where byron_slots = byron_epoch_length * shelley_transition_epoch.
    pub fn epoch_of_slot(&self, slot: u64) -> u64 {
        header_state::HeaderClock::of(self)
            .epoch_of_slot(SlotNo(slot))
            .0
    }

    /// Replace this ledger with a state loaded from a snapshot (rollback via
    /// snapshot, fork-rollback replay, recovery), keeping the CONFIG that is not
    /// part of a snapshot: the `TestXHardForkAtEpoch` triggers. Every runtime
    /// `*ls = snapshot_state` goes through here, or a legitimate trigger fork
    /// would be rejected after the reload.
    ///
    /// The network (`node_network`, Haskell `Globals.networkId`) and the
    /// network magic are config too: neither is in a snapshot (`node_network`
    /// is `#[serde(skip)]`, and decoding resets the magic to mainnet's). A
    /// rollback that adopted a snapshot without them would leave block apply
    /// with no network, skipping `WrongNetwork`, `WrongNetworkWithdrawal`,
    /// `WrongNetworkInTxBody`, `WrongNetworkPOOL` and the withdrawal-balance
    /// rule for the rest of the process.
    ///
    /// So are the genesis terms a snapshot does not carry and startup sets after
    /// loading one: `k` (`security_param`, the reward pulser's pulse size among
    /// other things), `maxLovelaceSupply` and the Conway genesis. Decoding leaves
    /// `k` at 0, the supply at mainnet's and no Conway genesis, so a rollback that
    /// adopted a snapshot without them would pulse the reward fold at the wrong
    /// size (`nesRu`'s pulser would not be cardano-node's), freeze the next
    /// pulser's `totalStake` from the wrong supply on a network whose supply is
    /// not mainnet's, and enter Conway without its genesis.
    ///
    /// The node's ledger always holds the [`GenesisConfig`] it started with
    /// ([`Self::apply_genesis_config`] runs on every path that builds it), and that same
    /// configuration is applied to the adopted state, so no genesis term is carried over
    /// field by field. A ledger that never had one applied (a hand-built unit-test state) keeps
    /// the narrower carry-over of the terms listed above.
    pub fn adopt_snapshot_state(&mut self, mut snapshot_state: LedgerState) {
        match self.genesis_config.clone() {
            Some(config) => snapshot_state.apply_genesis_config(&config),
            None => {
                // Production never gets here: every path that builds the node's ledger applies a
                // config. Hand-built unit-test states do (the `adopt_*` tests in `state/tests.rs`,
                // `state/apply.rs`, `tests/block_era_tag.rs` and
                // `tests/wrong_network_in_tx_body_apply.rs`), so this is a `warn!`, not an assert.
                tracing::warn!(
                    "adopting a snapshot into a ledger that never had a genesis configuration \
                     applied: carrying over only the narrow set of config terms"
                );
                snapshot_state.hard_fork_triggers = std::mem::take(&mut self.hard_fork_triggers);
                snapshot_state.node_network = self.node_network;
                snapshot_state.network_magic = self.network_magic;
                snapshot_state.security_param = self.security_param;
                snapshot_state.kes_key_lifetime = self.kes_key_lifetime;
                snapshot_state.max_lovelace_supply = self.max_lovelace_supply;
                snapshot_state.conway_genesis_init = self.conway_genesis_init.take();
                snapshot_state.dijkstra_genesis = self.dijkstra_genesis.take();
            }
        }
        // The snapshot is of an earlier block of the chain this ledger was on, or
        // of another chain: what the two share of the history is kept.
        snapshot_state.header_history = self.header_history.take();
        snapshot_state.endorser_blocks = self.endorser_blocks.take();
        *self = snapshot_state;
        self.rewind_header_history();
    }

    /// Set the ledger's network (Haskell `Globals.networkId`) from the
    /// Shelley genesis `networkId`, which is where cardano-node reads it
    /// (`sgNetworkId`). `set_shelley_transition` sets a fallback derived from
    /// the magic; a node with a Shelley genesis overrides it with this.
    pub fn set_node_network(&mut self, network: dugite_primitives::network::NetworkId) {
        self.node_network = Some(network);
    }

    /// Install the `TestXHardForkAtEpoch` triggers from the node config.
    pub fn set_hard_fork_triggers(&mut self, triggers: std::collections::BTreeMap<Era, u64>) {
        self.hard_fork_triggers = triggers;
    }

    /// The protocol-version major the NEXT epoch tick adopts, read from the
    /// ledger's own state (never from a block).
    ///
    /// * Conway and later: Haskell `nextEpochPParams` of the governance state
    ///   (`futurePParams`), the term the ledger-view forecast reads.
    /// * Earlier eras: the pre-Conway PPUP proposals that reach quorum at the
    ///   next boundary (the same fold `forecast_d_for_epoch` uses).
    pub fn next_epoch_protocol_major(&self) -> u64 {
        let current = &self.epochs.protocol_params;
        if self.era >= Era::Conway {
            return self
                .gov
                .governance
                .future_pparams
                .next_epoch_pparams(current)
                .protocol_version_major;
        }
        let Some(proposals) = self.epochs.pending_pp_updates.get(&self.epoch) else {
            return current.protocol_version_major;
        };
        let proposal_map = crate::validation::ppup::fold_pp_proposals(proposals);
        crate::validation::ppup::voted_future_pparams(&proposal_map, self.update_quorum, current)
            .and_then(|w| w.protocol_version_major)
            .unwrap_or(current.protocol_version_major)
    }

    /// The protocol version that the next epoch is certain to start with, once it is known
    /// well enough for a hard fork: `shelleyTransition` (ouroboros-consensus 5.5.0.0
    /// `Shelley/ShelleyHFC.hs` L193-226).
    ///
    /// ```haskell
    /// isTransition (ShelleyUpdatedPParams maybePParams newPParamsEpochNo) = do
    ///   SL.SJust pp <- Just maybePParams
    ///   transitionMajorVersion <- SL.mkVersion transitionMajorVersionRaw
    ///   guard $ SL.pvMajor protVer == transitionMajorVersion
    ///   guard $ shelleyAfterVoting >= fromIntegral k
    ///   return newPParamsEpochNo
    /// ```
    ///
    /// The update has to be decided (`nextEpochUpdatedPParams` gives a
    /// `DefinitePParamsUpdate` only), and k blocks of this epoch have to follow the voting
    /// deadline. A chain with fewer adopts the version at the boundary all the same, but
    /// not the era.
    ///
    /// Before Conway dugite keeps the votes and not `futurePParams`. They are decided from
    /// the first tick at the voting deadline on (`Shelley/Rules/Tick.hs`,
    /// `solidifyNextEpochPParams`), so two counted blocks say it too. Only with k = 1 could
    /// one block, the first of its epoch and after the deadline, count before they are. An
    /// update that does not name a version carries the present one.
    ///
    /// If the count is not known, the k blocks are taken to be there: to refuse a real hard
    /// fork would cut the node off.
    pub(crate) fn version_change(&self) -> Option<VersionChange> {
        if self
            .blocks_after_voting
            .is_some_and(|n| u64::from(n) < self.security_param)
        {
            return None;
        }
        let current = &self.epochs.protocol_params;
        let major = if self.era >= Era::Conway {
            match &self.gov.governance.future_pparams {
                FuturePParams::DefinitePParamsUpdate(pp) => pp.protocol_version_major,
                _ => return None,
            }
        } else {
            use crate::validation::ppup::{fold_pp_proposals, voted_future_pparams};
            let votes = fold_pp_proposals(self.epochs.pending_pp_updates.get(&self.epoch)?);
            voted_future_pparams(&votes, self.update_quorum, current)?
                .protocol_version_major
                .unwrap_or(current.protocol_version_major)
        };
        Some(VersionChange {
            major,
            epoch: self.epoch.0.saturating_add(1),
        })
    }

    /// The hard forks a tick from this state to `epoch` takes, in order: `extendToSlot`
    /// (`HardFork/Combinator/State.hs`), which repeats [`next_fork`]. A state that was just
    /// translated has no block after its voting deadline, so every fork after the first
    /// needs a trigger.
    fn forks_until(&self, epoch: u64) -> impl Iterator<Item = (Era, u64)> + '_ {
        let mut era = self.era;
        let mut change = self.version_change();
        std::iter::from_fn(move || {
            let fork = next_fork(
                era,
                &self.hard_fork_triggers,
                self.shelley_transition_epoch,
                change.take(),
            )
            .filter(|(_, at)| *at <= epoch)?;
            era = fork.0;
            Some(fork)
        })
    }

    /// The hard forks this ledger already knows of, in order, with the epoch each one starts
    /// in: what [`Self::era_at_slot_after_tick`] answers from for a slot past the ledger's
    /// epoch. Empty for a ledger without an era ([`Self::has_era`]).
    pub fn known_forks(&self) -> Vec<(Era, u64)> {
        if !self.has_era() {
            return Vec::new();
        }
        self.forks_until(u64::MAX).collect()
    }

    /// What this ledger knows of hard forks around a block at `slot`: the epoch of the last one
    /// that the tick to it takes, and the epoch of the next one. How far ahead the time of a slot
    /// is known depends on both (`EraHistory::forecast_horizon`), and Haskell asks for them in
    /// this way: `applyChainTickLedgerResult` (ouroboros-consensus 12.0.1
    /// `HardFork/Combinator/Ledger.hs` L159-205) gives the block
    /// `mostRecentTransitionInfo cfg extended`, where `extended` is the state after
    /// `extendToSlot`, and before the epoch's own rules.
    ///
    /// As a safeguard, a voted fork is taken to be known where the blocks after the voting
    /// deadline are not counted ([`Self::blocks_after_voting`]): to refuse a valid block would
    /// cut the node off. No state is without the count today.
    pub fn forks_around(&self, slot: u64) -> (Option<u64>, Option<u64>) {
        let epoch = self.epoch_of_slot(slot);
        let (started, next): (Vec<_>, Vec<_>) =
            (self.known_forks().into_iter().map(|(_, at)| at)).partition(|at| *at <= epoch);
        (started.last().copied(), next.first().copied())
    }

    /// The era the ledger will be in after the NEXT epoch tick, see
    /// [`Self::era_due_at_epoch`].
    pub fn era_due_at_next_boundary(&self) -> Era {
        self.era_due_at_epoch(self.epoch.0.saturating_add(1))
    }

    /// The epoch the next era starts in, when the ledger already knows it: the answer
    /// `singleEraTransition` gives `reconstructSummary` (`HardFork/Combinator/State/Infra.hs`
    /// L205-215, `TransitionKnown`). It is the same step as that of the era rule.
    ///
    /// `None` when nothing is known, for the last era, and for Byron, whose update state
    /// dugite does not read: that Shelley follows at a fixed epoch is not known there from
    /// the start.
    pub fn known_hard_fork(&self) -> Option<u64> {
        if self.era < Era::Shelley {
            return None;
        }
        let (_, epoch) = next_fork(
            self.era,
            &self.hard_fork_triggers,
            self.shelley_transition_epoch,
            self.version_change(),
        )?;
        Some(epoch)
    }

    /// The era of a block forged at `slot` on top of this ledger: the era of
    /// the ledger TICKED to `slot` (#1240).
    ///
    /// Haskell's forging loop ticks the tip ledger to the forging slot
    /// (`getTickedLedgerState`, `applyChainTick`, which runs the hard fork
    /// combinator's `extendToSlot` and so performs any era transition due at
    /// an epoch boundary on the way) and forges in the era of THAT state
    /// (`hardForkForgeBlock` matches the `IsLeader` proof, the ticked ledger
    /// and the `BlockForging` of one era). A slot inside the ledger's own
    /// epoch needs no tick, so the era is the ledger's. A slot in a later epoch
    /// crosses at least one boundary, so the era is the one the tick adopts,
    /// [`Self::era_due_at_epoch`]: the SAME function
    /// [`Self::check_block_era`] compares the block's tag against, so the
    /// forger and the acceptance rule cannot disagree.
    ///
    /// A ledger without a genesis configuration has no era of its own before its first
    /// block ([`Self::has_era`]) and keeps its placeholder.
    pub fn era_at_slot_after_tick(&self, slot: u64) -> Era {
        if !self.has_era() {
            return self.era;
        }
        let forge_epoch = self.epoch_of_slot(slot);
        if forge_epoch <= self.epoch.0 {
            return self.era;
        }
        self.era_due_at_epoch(forge_epoch)
    }

    /// Whether [`Self::era`] is the chain's. Before the first block it is the start era that
    /// [`Self::apply_genesis_config`] sets. Every ledger of a node has a genesis
    /// configuration; one built without it (a tool, a test of a single rule) has the
    /// placeholder of [`Self::new`] until a block fixes the era.
    pub fn has_era(&self) -> bool {
        self.tip.point != Point::Origin || self.genesis_config.is_some()
    }

    /// Note that `block` moves the ledger to a later era: set the pending
    /// transition and append to the transition log.
    pub(crate) fn record_era_transition(&mut self, block: &dugite_primitives::block::Block) {
        let event = (self.era, block.era, self.era_transition_epoch(block));
        self.pending_era_transition = Some(event);
        // Ascending and one entry per era: a re-applied transition (after a
        // rollback) replaces the entry of an era at or above it.
        self.era_starts.retain(|(era, _)| *era < event.1);
        self.era_starts.push((event.1, event.2));
    }

    /// The epoch a hard fork to `block.era` starts in, for the HFC era history.
    ///
    /// The new era's first epoch is the epoch of the tick that enacts it, which
    /// is the epoch the block is in. It must NOT be `self.epoch`: this is read
    /// before the block's epoch boundary is processed, so `self.epoch` is the
    /// epoch BEFORE the fork, and recording it moved every live transition one
    /// epoch early (#1238).
    ///
    /// Across several skipped boundaries it is the epoch of the step that reaches the
    /// block's era. When none does, which only a replay of our own blocks lets through,
    /// the block's own epoch is the best ledger state can say.
    pub(crate) fn era_transition_epoch(&self, block: &dugite_primitives::block::Block) -> EpochNo {
        let block_epoch = self.epoch_of_slot(block.slot().0).max(self.epoch.0);
        let reached = self
            .forks_until(block_epoch)
            .find(|(era, _)| *era >= block.era);
        EpochNo(reached.map_or(block_epoch, |(_, epoch)| {
            // A trigger may name an epoch that is over.
            epoch.max(self.epoch.0.saturating_add(1)).min(block_epoch)
        }))
    }

    /// The eras of our chain, as `(first_epoch, era)`, ascending: the one it began in, by
    /// the configuration ([`start_era`]), and those it crossed into, [`Self::era_starts`],
    /// which is kept in the snapshot and follows a rollback. So the answer after a restart
    /// or an import is the one a node that applied the blocks live has.
    ///
    /// Of several eras that start in one epoch the last is the epoch's.
    ///
    /// A list that does not end in the ledger's own era lacks a crossing, and nothing is
    /// said then: a wrong era would refuse an honest header. A ledger without a genesis
    /// configuration, which no node has, says nothing of the epochs before its first
    /// crossing.
    pub fn eras_of_own_epochs(&self) -> Vec<(EpochNo, Era)> {
        if !self.has_era() {
            return Vec::new();
        }
        let began = self.genesis_config.as_ref().map(|_| {
            let era = start_era(&self.hard_fork_triggers, self.shelley_transition_epoch);
            (EpochNo(0), era)
        });
        let crossed = self.era_starts.iter().map(|(era, first)| (*first, *era));
        let eras: Vec<_> = began.into_iter().chain(crossed).collect();
        if eras.last().is_none_or(|(_, era)| *era != self.era) {
            return Vec::new();
        }
        eras
    }

    /// The era the ledger is in after a tick to `target_epoch`, which is after its own.
    ///
    /// The tick is decided by this state alone, however many epochs it crosses: no block
    /// in between can add a vote. An update that is decided only at a later boundary
    /// changes the protocol version there, and not the era.
    pub fn era_due_at_epoch(&self, target_epoch: u64) -> Era {
        self.forks_until(target_epoch)
            .last()
            .map_or(self.era, |(era, _)| era)
    }

    /// The protocol-version major in force when a block at `slot` is validated:
    /// the next-epoch major for a block that crosses an epoch boundary, else
    /// the current one. This is the ticked ledger view's major
    /// (`plvProtocolVersion`) that a Praos header's `ObsoleteNode` check
    /// compares with the node's maximum: see [`Self::envelope_protocol_major`].
    pub fn protocol_major_for_slot(&self, slot: u64) -> u64 {
        // Any block past the next boundary is judged against the FIRST
        // boundary's forecast (the only one ledger state can give).
        if self.era >= Era::Conway {
            self.ticked_protocol_params(slot).protocol_version_major
        } else if self.epoch_of_slot(slot) > self.epoch.0 {
            self.next_epoch_protocol_major()
        } else {
            self.epochs.protocol_params.protocol_version_major
        }
    }

    /// Reject a block whose era tag the ledger's state cannot explain.
    ///
    /// Haskell never trusts a block's own era tag: the hard-fork combinator
    /// derives the era from the LEDGER state (`extendToSlot`), and a block that
    /// disagrees fails `HardForkEnvelopeErrWrongEra` at header validation and
    /// `HardForkLedgerErrorWrongEra` at ledger validation. dugite decoded by
    /// tag and followed it: a Babbage-tagged block in Conway moved the ledger
    /// back to Babbage, and a Byron `[0, ebb]` tag skipped every Praos header
    /// check.
    ///
    /// * The first block of a chain is no exception: the era of the genesis ledger
    ///   follows from the configuration ([`start_era`]). Only a ledger that was
    ///   given none is exempt ([`Self::has_era`]).
    /// * `block.era < self.era` is always an error.
    /// * Inside the ledger's current epoch the block must carry the ledger's
    ///   era: hard forks are enacted by the epoch TICK.
    /// * On the first block of a later epoch the block must carry exactly the
    ///   era the tick adopts, [`Self::era_due_at_epoch`], however many epochs lie
    ///   between. This is what rejects a re-tagged first block (7 -> 8 with no
    ///   fork due) AND a re-tagged first block at a real fork (old era when the
    ///   new one is due); either would otherwise leave the ledger in an era its
    ///   protocol version does not match and reject every honest block after it.
    ///
    /// `strict = false` is for replaying our OWN already-validated blocks
    /// (`ApplyOnly`: ImmutableDB, Mithril): an upgrade is accepted on any first
    /// block of a new epoch, so an error in this rule can never halt a replay.
    /// The rule is looked at all the same, and [`era_rule_disagreements`] counts
    /// where it says otherwise. Downgrades are rejected in both.
    ///
    /// Called from `apply_block_impl` (every mode, every path) and from the
    /// node's header validation and pre-storage check (always strict).
    ///
    /// (Block-number continuity is a separate rule: [`Self::check_block_no`].)
    pub fn check_block_era(
        &self,
        block: &dugite_primitives::block::Block,
    ) -> Result<(), LedgerError> {
        self.check_block_era_inner(block, true)
    }

    /// A block's number must be its predecessor's plus one (Haskell
    /// `validateEnvelope`, `UnexpectedBlockNo`; the rule, with its Byron EBB and
    /// first-block cases, is [`dugite_primitives::block::expected_next_block_no`]).
    ///
    /// (Issue #1239: no path enforced this; an inflated number won selection.)
    ///
    /// Chain selection prefers the chain with the greater block number, so a
    /// header that inflates its number would win selection over the honest
    /// chain; `prev_hash` alone does not stop it, because the lie is in a field
    /// the hash covers but the hash chain does not constrain.
    ///
    /// The predecessor is the ledger tip, so the check applies only to a block
    /// that extends it: a block whose `prev_hash` is not the tip's hash (and
    /// the ledger is not at `Origin`) is not judged here and returns `Ok`.
    /// Replay can leave the ledger tip somewhere other than the block's parent
    /// (a rollback that did not land on the intersection, a skipped block), and
    /// judging against the wrong predecessor would blame an honest block.
    ///
    /// `tip_is_byron_ebb` says whether the ledger tip block is a Byron EBB.
    /// The ledger does not record it (adding it would change the snapshot
    /// layout), so the node looks the tip block up, and only when `block` is
    /// itself an EBB, the one case the answer matters (an EBB after an EBB is
    /// `succ`, not a repeat).
    ///
    /// On the live path EBBs are applied as blocks, so the tip after an EBB is
    /// the EBB itself and carries the EBB's own number, which is its
    /// predecessor's: the main block after it is `tip + 1`. The genesis EBB is
    /// the first block at `Origin` and is number 0, the first main block 1.
    ///
    /// It is NOT part of `apply_block`: the node calls it on every path that
    /// validates a block before applying it (the peer-header validation on the
    /// live path and on fork replay, and the startup replay of the
    /// VolatileDB's blocks), and `ApplyOnly` replays of the ImmutableDB do not
    /// check it, as Haskell's `revalidateHeader` only asserts the envelope on
    /// reapplication.
    pub fn check_block_no(
        &self,
        block: &dugite_primitives::block::Block,
        tip_is_byron_ebb: bool,
    ) -> Result<(), LedgerError> {
        use dugite_primitives::block::expected_next_block_no;
        let tip = match self.tip.point.hash() {
            None => None,
            Some(tip_hash) if block.prev_hash() == tip_hash => Some(self.tip.block_number),
            // Does not extend the tip: not this check's block to judge.
            Some(_) => return Ok(()),
        };
        let actual = block.block_number();
        match expected_next_block_no(tip, tip_is_byron_ebb, block.is_byron_ebb()) {
            Some(expected) if expected == actual => Ok(()),
            expected => Err(LedgerError::UnexpectedBlockNo {
                expected: expected.map_or(u64::MAX, |e| e.0),
                actual: actual.0,
            }),
        }
    }

    /// [`Self::check_block_era`] with the strictness chosen by the validation
    /// mode: `ValidateAll` is strict, `ApplyOnly` (trusted replay) is not.
    pub fn check_block_era_for_mode(
        &self,
        block: &dugite_primitives::block::Block,
        mode: BlockValidationMode,
    ) -> Result<(), LedgerError> {
        if self.blocks_after_voting.is_none()
            && self.epoch_of_slot(block.slot().0) > self.epoch.0
            && self.version_change().is_some()
        {
            warn!(
                slot = block.slot().0,
                "The blocks after the voting deadline of the last epoch are not known; a hard \
                 fork it decided is taken to have had enough of them"
            );
        }
        self.check_block_era_inner(block, matches!(mode, BlockValidationMode::ValidateAll))
    }

    fn check_block_era_inner(
        &self,
        block: &dugite_primitives::block::Block,
        strict: bool,
    ) -> Result<(), LedgerError> {
        let wrong = |reason: &'static str| LedgerError::WrongBlockEra {
            block_era: block.era,
            ledger_era: self.era,
            reason,
        };
        if !self.has_era() {
            return Ok(());
        }
        if self.tip.point == Point::Origin
            && block.era != self.era_at_slot_after_tick(block.slot().0)
        {
            return Err(wrong(
                "the chain starts in the era that the Test<Era>HardForkAtEpoch settings of the \
                 node configuration give, and its first block is of another",
            ));
        }
        if block.era < self.era {
            return Err(wrong("era downgrade"));
        }
        let block_epoch = self.epoch_of_slot(block.slot().0);
        if block_epoch <= self.epoch.0 {
            // Inside the ledger's epoch (or behind it): no tick, no new era.
            if block.era > self.era {
                return Err(wrong("era upgrade outside the first block of a new epoch"));
            }
            return Ok(());
        }
        let due = self.era_due_at_epoch(block_epoch);
        if block.era == due {
            return Ok(());
        }
        let error = wrong(
            "era is not the era the epoch tick adopts (no hard fork due, or a due one was not taken)",
        );
        if strict {
            return Err(error);
        }
        ERA_RULE_DISAGREEMENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        warn!(
            slot = block.slot().0,
            block_era = %block.era,
            ledger_era = %self.era,
            due = %due,
            pending_major = ?self.version_change().map(|c| c.major),
            blocks_after_voting = ?self.blocks_after_voting,
            "A replayed block starts an era that the ledger's state does not give; the block \
             is applied, but the same block from a peer would be refused"
        );
        Ok(())
    }

    /// Compute the first slot of the epoch that contains the given slot.
    /// Uses saturating arithmetic to prevent u64 overflow with extreme values.
    pub fn first_slot_of_epoch(&self, epoch: u64) -> u64 {
        if epoch < self.shelley_transition_epoch {
            // Byron epoch
            epoch.saturating_mul(self.byron_epoch_length)
        } else {
            // Shelley epoch
            let byron_slots = self
                .byron_epoch_length
                .saturating_mul(self.shelley_transition_epoch);
            byron_slots.saturating_add(
                (epoch - self.shelley_transition_epoch).saturating_mul(self.epoch_length),
            )
        }
    }

    /// Return the epoch nonce that should be used to verify a block at `slot`.
    ///
    /// During normal (non-epoch-crossing) processing, this is `self.epoch_nonce`.
    /// When a block is the first block of the NEXT epoch (i.e. the epoch-transition
    /// block), its VRF proof was generated with the *new* epoch's nonce, which is
    /// computed by the TICKN rule at the epoch boundary:
    ///
    ///   epochNonce' = candidateNonce ⭒ lastEpochBlockNonce
    ///
    /// The ledger does not advance the epoch nonce until `apply_block` fires
    /// `process_epoch_transition`.  Therefore, if validation runs before apply
    /// (as in the batch-then-apply pattern in `process_forward_blocks`), the
    /// first block of a new epoch would be validated against the *old* nonce,
    /// causing a spurious VRF failure that then blocks the epoch transition from
    /// ever firing — permanently stalling the node.
    ///
    /// This function pre-computes the TICKN nonce for `slot` without mutating any
    /// state, so the validation loop can inject the correct nonce before calling
    /// `validate_header_full`.
    ///
    /// For blocks in the same epoch as the current ledger state, the existing
    /// `self.epoch_nonce` is returned directly.  For blocks exactly one epoch
    /// ahead, the next-epoch nonce is computed from `candidate_nonce` and
    /// `last_epoch_block_nonce`.  For blocks more than one epoch ahead (which
    /// should not occur at tip), `self.epoch_nonce` is returned as a fallback
    /// (VRF verification will fail non-fatally in non-strict mode, or produce
    /// an informative error in strict mode).
    /// Forecast the pool distribution `(pool_stake, total_active_stake)` for
    /// the leader VRF check at the given slot, mirroring Haskell's
    /// `protocolLedgerView` over a possibly-ticked ledger state
    /// (`Tickf.hs:nesPd = ssStakeMarkPoolDistr nes.esSnapshots`).
    ///
    /// At a normal forge — `slot`'s epoch == `self.epoch` — this returns the
    /// values from `snapshots.set` exactly as before. The "set" snapshot was
    /// rotated from "mark" at the most recent NEWEPOCH and is the canonical
    /// pool distribution for leader checks in the current epoch.
    ///
    /// At an epoch-boundary forge — `slot`'s epoch == `self.epoch + 1`, the
    /// case where our wall-clock slot has crossed into a new epoch but no
    /// peer block of the new epoch has applied yet — `snapshots.set` still
    /// holds the *previous* epoch's pool distribution (it has not been
    /// rotated yet because `process_epoch_transition` only fires on apply).
    /// Haskell handles this via a `forecastFor` / TICKF that effectively
    /// performs the rotation on the fly: the new `nesPd` is taken from
    /// `ssStakeMarkPoolDistr` of the pre-NEWEPOCH state — which is exactly
    /// `snapshots.mark` in dugite's data model. That is the value that would
    /// become the new `set` after NEWEPOCH runs.
    ///
    /// Returns `(0, 0)` when the requested snapshot is unavailable (e.g.
    /// genesis bootstrap before any snapshot has been computed) — the
    /// caller treats that as "no stake, can't be leader" which matches the
    /// Haskell behaviour in the same boundary case.
    ///
    /// Forecasting more than one epoch ahead is unsupported (the intermediate
    /// epoch's mark would itself depend on a future NEWEPOCH that hasn't
    /// run); we return the current-epoch values as a fallback, which the
    /// stability-window gate (`TraceNoLedgerView`) will normally have caught
    /// before this point.
    pub fn pool_distribution_for_slot(
        &self,
        slot: u64,
        pool_id: &dugite_primitives::hash::Hash28,
    ) -> (u64, u128) {
        match self
            .epochs
            .snapshots
            .issuer_snapshot(self.epoch.0, self.epoch_of_slot(slot))
        {
            Some(s) => {
                let total = s.total_active_stake();
                let pool = s.pool_stake.get(pool_id).map(|stake| stake.0).unwrap_or(0);
                (pool, total)
            }
            None => {
                let pool_stake = self.live_pool_stake();
                let total = pool_stake.values().copied().map(u128::from).sum();
                let pool = pool_stake.get(pool_id).copied().unwrap_or(0);
                (pool, total)
            }
        }
    }

    /// The issuer's pool stake, total active stake and registered VRF key hash
    /// for a block at `slot`, read from ONE pool distribution (see
    /// [`EpochSnapshots::issuer_snapshot`] for which snapshot and why).
    ///
    /// `None` means the pool is absent from that distribution, which Haskell
    /// reports as `VRFKeyUnknown` (`Protocol/Praos.hs` L584-587): the caller
    /// must reject, not fall back to live registration.
    ///
    /// When neither `set` nor `mark` exists (a genesis ledger with no
    /// pre-fill) the distribution is the live-delegation fallback that
    /// [`Self::pool_distribution_for_slot`] uses for forging, standing in for
    /// Haskell's genesis `nesPd`; its VRF key comes from live registration.
    /// A Conway-from-genesis devnet never reaches it: its genesis distribution
    /// is the `mark` pre-fill, which [`EpochSnapshots::issuer_snapshot`] reads.
    /// On mainnet, preprod and preview that `nesPd` is empty and `d = 1`, so
    /// every slot is an overlay slot and the distribution is never consulted.
    pub fn issuer_view_for_slot(&self, slot: u64, pool_id: &Hash28) -> Option<IssuerView> {
        match self
            .epochs
            .snapshots
            .issuer_snapshot(self.epoch.0, self.epoch_of_slot(slot))
        {
            Some(s) => s.issuer_view(pool_id),
            None => {
                let pool_stake = self.live_pool_stake();
                let reg = self.certs.pool_params.get(pool_id)?;
                Some(IssuerView {
                    vrf_keyhash: reg.vrf_keyhash,
                    pool_stake: *pool_stake.get(pool_id)?,
                    total_active_stake: pool_stake.values().copied().map(u128::from).sum(),
                })
            }
        }
    }

    /// Pool distribution computed from live delegations + stake and reward
    /// balances. Stands in for Haskell's genesis `nesPd` (computed from
    /// `sgsPools`), a SEPARATE field from `esSnapshots` that drives leader
    /// election in epoch 0 even though `ssStakeGo/Set/Mark` are all `mempty`.
    /// Without it, leaving the snapshots unseeded at genesis would silence
    /// forge-eligibility in epoch 0; pre-seeding them instead leaks the
    /// genesis stake into `ssStakeGo` at boundary 1->2 via SNAP rotation and
    /// mis-fires the RUPD per-pool distribution.
    fn live_pool_stake(&self) -> HashMap<dugite_primitives::hash::Hash28, u64> {
        let mut pool_stake: HashMap<dugite_primitives::hash::Hash28, u64> =
            HashMap::with_capacity(self.certs.pool_params.len());
        for (cred_hash, delegated_pool) in self.certs.delegations.iter() {
            if !self.certs.pool_params.contains_key(delegated_pool) {
                continue;
            }
            let utxo_stake = self
                .certs
                .stake_distribution
                .stake_map
                .get(cred_hash)
                .map(|l| l.0)
                .unwrap_or(0);
            let reward_balance = self
                .certs
                .reward_accounts
                .get(cred_hash)
                .map(|l| l.0)
                .unwrap_or(0);
            let total_for_cred = utxo_stake.saturating_add(reward_balance);
            if total_for_cred > 0 {
                *pool_stake.entry(*delegated_pool).or_insert(0) += total_for_cred;
            }
        }
        pool_stake
    }

    /// The epoch nonce for `slot`, in the era the ledger's own schedule gives it.
    pub fn epoch_nonce_for_slot(&self, slot: u64) -> Hash32 {
        self.epoch_nonce_for_slot_in(slot, self.era_at_slot_after_tick(slot))
    }

    /// The epoch nonce for a block of `era` at `slot`. A block supplies its own era: a ledger
    /// at `Origin` has none.
    ///
    /// Shelley to Alonzo run `TICKN`, `ηc ⭒ ηh ⭒ extraEntropy` (cardano-ledger 8af7a3a915,
    /// `Cardano/Protocol/TPraos/Rules/Tickn.hs` L78); Babbage and later run Praos,
    /// `candidateNonce ⭒ lastEpochBlockNonce` (ouroboros-consensus 5.5.0.0,
    /// `Ouroboros/Consensus/Protocol/Praos.hs` L462-463).
    pub fn epoch_nonce_for_slot_in(&self, slot: u64, era: Era) -> Hash32 {
        let block_epoch = self.epoch_of_slot(slot);
        if block_epoch <= self.epoch.0 {
            // Same epoch (or behind, should not happen at tip): use current nonce.
            return self.consensus.epoch_nonce;
        }
        if block_epoch == self.epoch.0.saturating_add(1) {
            // Block is in the immediately following epoch.  Pre-compute the TICKN
            // nonce: epochNonce' = candidate ⭒ lastEpochBlockNonce, and ⭒ extraEntropy
            // from Shelley to Alonzo only, by the same function as the boundary.
            // The extraEntropy term must be FORECAST from the pending PP
            // update that will be enacted at the boundary (mainnet's one-time
            // epoch-259 entropy is set this way). Omitting it would reject every
            // valid first-of-epoch block whose VRF seed uses the new nonce.
            let candidate = self.consensus.candidate_nonce;
            let prev_hash_nonce = self.consensus.last_epoch_block_nonce;
            let extra = self.forecast_extra_entropy_for_epoch(block_epoch);
            return crate::eras::common::compute_epoch_boundary_nonce(
                crate::eras::common::EpochNonceMode::for_era(era),
                candidate,
                prev_hash_nonce,
                extra,
            );
        }
        // Block is more than one epoch ahead.  The current nonce is NOT the block's
        // (Haskell ticks once, however many epochs lie between): a header that is
        // checked against it can be judged wrongly, either way.  The caller must
        // refuse such a block (dugite-node `judge_header` does).
        self.consensus.epoch_nonce
    }

    /// Forecast the decentralisation parameter `d` for `target_epoch` while the
    /// ledger is still in the current epoch.
    ///
    /// Header validation of a block in epoch N+1 must use epoch N+1's `d`
    /// (Haskell TICKF -> UPEC forecast: the LedgerView's `lvD` comes from the
    /// TICKed `curPParams` after the pending protocol-parameter update is
    /// enacted at the epoch boundary), NOT the un-ticked current `d`. The overlay
    /// (OBFT) schedule that decides whether a slot is an overlay/silent/Praos
    /// slot depends on `d`; using the wrong (higher, pre-decrease) `d` mis-counts
    /// overlay slots and rejects the first valid Praos block of the new epoch.
    ///
    /// This applies the SAME enactment as `process_epoch_transition`
    /// (proposals keyed by `target_epoch - 1`, requiring a quorum of
    /// genesis delegates to have voted the byte-identical value — see
    /// [`crate::validation::ppup::voted_future_pparams`], issue #784) but
    /// without mutating state. Only forecasts ONE epoch ahead; for the
    /// same epoch or anything further out it returns the current `d`.
    pub fn forecast_d_for_epoch(
        &self,
        target_epoch: u64,
    ) -> dugite_primitives::transaction::Rational {
        let current_d = self.epochs.protocol_params.d.clone();
        if target_epoch != self.epoch.0.saturating_add(1) {
            return current_d;
        }
        let lookup_epoch = EpochNo(target_epoch.saturating_sub(1));
        let Some(proposals) = self.epochs.pending_pp_updates.get(&lookup_epoch) else {
            return current_d;
        };
        let proposal_map = crate::validation::ppup::fold_pp_proposals(proposals);
        let Some(winner) = crate::validation::ppup::voted_future_pparams(
            &proposal_map,
            self.update_quorum,
            &self.epochs.protocol_params,
        ) else {
            return current_d;
        };
        winner.d.unwrap_or(current_d)
    }

    /// Forecast the active extra entropy (Shelley `ppExtraEntropy`) for
    /// `target_epoch` while the ledger is still in the current epoch.
    ///
    /// Header validation of a block in epoch N+1 derives its VRF seed from
    /// epoch N+1's nonce, which folds in the extraEntropy that the boundary
    /// PPUP will enact. This mirrors `process_epoch_transition`'s enactment
    /// (proposals keyed by `target_epoch - 1`, requiring a quorum of genesis
    /// delegates to have voted the byte-identical value — see
    /// [`crate::validation::ppup::voted_future_pparams`], issue #784, sticky)
    /// without mutating state. Returns the current (sticky) value for the
    /// same epoch, anything further out, or when no proposal changes it.
    pub fn forecast_extra_entropy_for_epoch(
        &self,
        target_epoch: u64,
    ) -> dugite_primitives::nonce::Nonce {
        let current = self.consensus.extra_entropy;
        if target_epoch != self.epoch.0.saturating_add(1) {
            return current;
        }
        let lookup_epoch = EpochNo(target_epoch.saturating_sub(1));
        let Some(proposals) = self.epochs.pending_pp_updates.get(&lookup_epoch) else {
            return current;
        };
        let proposal_map = crate::validation::ppup::fold_pp_proposals(proposals);
        let Some(winner) = crate::validation::ppup::voted_future_pparams(
            &proposal_map,
            self.update_quorum,
            &self.epochs.protocol_params,
        ) else {
            return current;
        };
        winner.extra_entropy.unwrap_or(current)
    }

    /// The block capacity (`maxBlockBodySize`, `maxBlockExUnits`) of the ledger
    /// TICKED to `slot`: the forger's mempool selection (#1240) AND the body-size
    /// limit a peer block is checked against (#1315).
    ///
    /// Haskell selects the block's transactions against the TICKED ledger
    /// (`getTransactionsToForge` takes `tickedLedgerState`, and the comment on
    /// it reads "respect the capacity of the ledger state we're extending"), so
    /// a limit that changes at the epoch boundary the block crosses is the NEW
    /// limit. Selecting against the pre-tick limit fills the first block of an
    /// epoch for the old limit and the node's own acceptance rejects it when
    /// the limit shrank.
    ///
    /// The same limit is the one the envelope check of a PEER block uses: in
    /// Haskell `envelopeChecks` reads `plvMaxBodySize lv`, the `ppMaxBBSizeL` of
    /// the ticked/forecast ledger view (`SupportsProtocol.hs` 86-98 and
    /// `futureForecast`, which ticks with `nextEpochPParams`). A limit raised or
    /// shrunk at the boundary the block crosses is the NEW limit; judging the
    /// first block of the epoch by the old one rejects a valid block (raise) or
    /// accepts an oversize one (shrink).
    ///
    /// Only the first boundary can be forecast from ledger state (see
    /// [`Self::era_due_at_epoch`]). A slot in the ledger's own epoch uses the
    /// current limits; a slot in ANY later epoch uses the limits the first
    /// boundary adopts.
    ///
    /// For a gap of TWO OR MORE epochs that is dugite self-consistency, NOT
    /// Haskell parity: Haskell does not tick through the boundaries of such a
    /// gap, Conway `TICKF` is the identity unless the slot is in the very next
    /// epoch (`Conway/Rules/Tickf.hs:64`, cardano-ledger-conway 1.24.0.2:
    /// `if curEpochNo /= succ (nesEL nes) then pure nes`, and likewise
    /// `NewEpoch.hs:161`), so a block there is judged by the CURRENT limits. We
    /// use the first boundary's because dugite's own apply steps every skipped
    /// boundary, so a block after an empty epoch is applied under the limits
    /// the first boundary enacted. This is not "nothing after the first
    /// boundary can change the parameters": the frozen pulser can enact a
    /// further change at the second boundary, which this forecast does not
    /// see. The case needs an epoch with no block at all (devnet-only: a
    /// mainnet/preprod/preview epoch is empty with probability ~10^-1900 or
    /// less).
    /// Conway and later read `nextEpochPParams` of the governance state
    /// ([`FuturePParams`], which covers governance-enacted parameter changes);
    /// earlier eras read the PPUP quorum fold.
    pub fn block_capacity_after_tick(&self, slot: u64) -> (u64, u64, u64) {
        let (body, _header, mem, steps) = self.ticked_block_limits(slot);
        (body, mem, steps)
    }

    /// The maximum block HEADER size (`ppMaxBHSizeL`) of the ledger ticked to
    /// `slot`: `ccMaxBHSize = plvMaxHeaderSize lv`, from the same ledger view
    /// and the same forecast as the body size (see
    /// [`Self::block_capacity_after_tick`], including its note on a gap of two
    /// or more epochs).
    pub fn max_block_header_size_after_tick(&self, slot: u64) -> u64 {
        self.ticked_block_limits(slot).1
    }

    /// The highest protocol major that the header of a block at `slot` may name, `None` for
    /// any. Conway's block rule refuses a higher one on mainnet (`HeaderProtVerTooHigh`), so
    /// the forger asks before it signs.
    pub fn newest_header_major_after_tick(&self, slot: u64) -> Option<u64> {
        if self.era_at_slot_after_tick(slot) != Era::Conway {
            return None;
        }
        let current = self.ticked_protocol_params(slot).protocol_version_major;
        crate::eras::conway::newest_header_major(self.node_network, current)
    }

    /// The lowest protocol major that the header of a block at `slot` may name. Dijkstra's block
    /// rule refuses less than the chain's own (`HeaderProtVerTooLow`); the earlier eras have no
    /// such rule.
    pub fn oldest_header_major_after_tick(&self, slot: u64) -> u64 {
        if self.era_at_slot_after_tick(slot) < Era::Dijkstra {
            return 0;
        }
        self.ticked_protocol_params(slot).protocol_version_major
    }

    /// The protocol-version major the envelope's `ObsoleteNode` check compares
    /// with the node's maximum, for `header`.
    ///
    /// Haskell's `envelopeCheck` takes `ehvProtVer` from different places in
    /// the two protocols (`Shelley/Protocol/EnvelopeChecks.hs:74-76`):
    /// * TPraos (Shelley to Alonzo): the header's own declared `bprotver`;
    /// * Praos (Babbage on): the LEDGER VIEW's protocol version, the major of
    ///   the ledger ticked to the header's slot (`plvProtocolVersion lv`). The
    ///   header's declared version is NOT compared there: honest nodes run
    ///   ahead of the enacted version while a fork is announced.
    ///
    /// The maximum itself is a node-configuration constant (the major of the
    /// node's `cardanoProtocolVersion`), not a ledger value.
    pub fn envelope_protocol_major(&self, header: &dugite_primitives::block::BlockHeader) -> u64 {
        match header.header_protocol {
            dugite_primitives::block::HeaderProtocol::TPraos => header.protocol_version.major,
            _ => self.protocol_major_for_slot(header.slot.0),
        }
    }

    /// The protocol parameters of the ledger ticked to `slot`: the current ones inside the
    /// ledger's own epoch; in a later epoch the ones the boundary adopts (Conway and later:
    /// `nextEpochPParams` of the governance state, [`FuturePParams`]; earlier eras: the PPUP
    /// quorum fold applied to the current parameters). The same forecast, and the same note on
    /// a gap of two or more epochs, as [`Self::block_capacity_after_tick`].
    ///
    /// This is the FORECAST of the boundary (`knownFuturePParams`, the term TICKF reads,
    /// [`FuturePParams::next_epoch_pparams`]): a `DefinitePParamsUpdate` is adopted, and a
    /// queued `PotentialPParamsUpdate (Just pp)` only if the tick settles it first
    /// ([`Self::settles`]). A full tick does the same: EPOCH sets `cgsCurPParams` to
    /// `nextEpochPParams govState0` and not to the parameters its plan enacted
    /// (cardano-ledger 8af7a3a915, `Conway/Rules/Epoch.hs` L327). An update that nothing
    /// settled would be lost there. dugite's boundary enacts the plan itself, and the two
    /// agree: in an epoch of two stability windows or more an update stays unsettled only
    /// if the next block comes more than two of them after the last. A header may be one at
    /// most, and our own forge makes none beyond that either.
    ///
    /// Only the parameter change is modelled. Everything else a real tick does at a boundary
    /// (enactment of other governance actions, committee changes, reward and pool updates)
    /// is not, so a predicate that reads that state still sees the tip's.
    pub fn protocol_params_after_tick(&self, slot: u64) -> ProtocolParameters {
        let mut params = self.ticked_protocol_params(slot).into_owned();
        // The tick translates the state into the era it reaches before it crosses the boundary.
        if self.era < Era::Dijkstra && self.era_at_slot_after_tick(slot) == Era::Dijkstra {
            if let Some(genesis) = &self.dijkstra_genesis {
                genesis.upgrade(&mut params);
            }
        }
        params
    }

    /// [`Self::protocol_params_after_tick`] without a copy where the answer is a set the ledger
    /// already holds (the current one, or a queued Definite update): the envelope check reads
    /// the ticked limits for every incoming block.
    fn ticked_protocol_params(&self, slot: u64) -> std::borrow::Cow<'_, ProtocolParameters> {
        use std::borrow::Cow;
        let current = &self.epochs.protocol_params;
        if self.epoch_of_slot(slot) <= self.epoch.0 {
            return Cow::Borrowed(current);
        }
        if self.era >= Era::Conway {
            let future = &self.gov.governance.future_pparams;
            return Cow::Borrowed(match future {
                FuturePParams::PotentialPParamsUpdate(Some(pending)) if self.settles(slot) => {
                    pending
                }
                _ => future.next_epoch_pparams(current),
            });
        }
        let Some(proposals) = self.epochs.pending_pp_updates.get(&self.epoch) else {
            return Cow::Borrowed(current);
        };
        let proposal_map = crate::validation::ppup::fold_pp_proposals(proposals);
        match crate::validation::ppup::voted_future_pparams(
            &proposal_map,
            self.update_quorum,
            current,
        ) {
            Some(winner) => {
                let mut next = current.clone();
                crate::eras::shelley::apply_pp_update(&mut next, &winner);
                Cow::Owned(next)
            }
            None => Cow::Borrowed(current),
        }
    }

    /// Whether a tick to `slot` settles the pending parameter update before it crosses a
    /// boundary: `solidifyNextEpochPParams`, the first step of the full tick and of the
    /// forecast alike (`Shelley/Rules/Tick.hs` L176, `Conway/Rules/Tickf.hs`). The epoch is
    /// that of `slot`, not the ledger's.
    ///
    /// It matters where an epoch is shorter than two stability windows and has one block
    /// only, the first, after which nothing has settled the update that its own boundary
    /// predicted. [`HeaderViews`](header_state::HeaderViews) asks for the first slot of an
    /// epoch, which gives the answer for all of them there.
    fn settles(&self, slot: u64) -> bool {
        let next = self.epoch_of_slot(slot).saturating_add(1);
        slot >= governance::point_of_no_return(
            self.first_slot_of_epoch(next),
            self.stability_window_3kf,
        )
    }

    /// `(maxBlockBodySize, maxBlockHeaderSize, maxBlockExUnits.mem,
    /// maxBlockExUnits.steps)` of the ledger ticked to `slot`.
    fn ticked_block_limits(&self, slot: u64) -> (u64, u64, u64, u64) {
        let p = self.ticked_protocol_params(slot);
        (
            p.max_block_body_size,
            p.max_block_header_size,
            p.max_block_ex_units.mem,
            p.max_block_ex_units.steps,
        )
    }

    /// Set the Shelley genesis hash.
    ///
    /// Initializes the Praos nonce state machine per Haskell's initialChainDepState
    /// (cardano-protocol-tpraos/API.hs) and translateChainDepStateByronToShelley:
    ///
    ///   evolvingNonce       = initNonce  (= Blake2b_256 of genesis file)
    ///   candidateNonce      = initNonce
    ///   epochNonce          = initNonce
    ///   labNonce            = NeutralNonce
    ///   lastEpochBlockNonce = NeutralNonce
    ///
    /// At the first epoch boundary, the Nonce combine with NeutralNonce is identity:
    ///   epochNonce' = candidateNonce ⭒ NeutralNonce = candidateNonce
    /// This means the first epoch transition preserves the candidate nonce directly
    /// rather than hashing it with a non-zero lastEpochBlockNonce.
    pub fn set_genesis_hash(&mut self, hash: Hash32) {
        self.genesis_hash = hash;
        // evolving/candidate/epoch all start from the genesis file hash
        self.consensus.evolving_nonce = hash;
        self.consensus.candidate_nonce = hash;
        self.consensus.epoch_nonce = hash;
        // lab and lastEpochBlockNonce start as NeutralNonce (ZERO)
        // This is critical: at the first epoch boundary, NeutralNonce identity
        // means epochNonce = candidateNonce (not hash(candidate || genesisHash))
        self.consensus.lab_nonce = Hash32::ZERO;
        self.consensus.last_epoch_block_nonce = Hash32::ZERO;
        info!(
            epoch_nonce = %hash.to_hex(),
            evolving = %hash.to_hex(),
            candidate = %hash.to_hex(),
            lab = "NeutralNonce (ZERO)",
            last_epoch_block = "NeutralNonce (ZERO)",
            "Ledger: Praos nonce state initialized from genesis hash"
        );
    }

    /// Set the update quorum threshold (from Shelley genesis)
    pub fn set_update_quorum(&mut self, quorum: u64) {
        self.update_quorum = quorum;
        debug!("Ledger: update quorum={quorum}");
    }

    /// Seed the genesis delegates from the genesis file ONLY for a ledger without a block that
    /// holds none.
    ///
    /// Haskell keeps `dsGenDelegs` in the ledger state: it is seeded once, at the
    /// Byron -> Shelley translation (cardano-ledger 95b369053fd3,
    /// `Shelley/API/ByronTranslation.hs` L134-135 and L179, `fbtcGenDelegs = sgGenDelegs` in
    /// `Shelley/Translation.hs` L99-104), and after that only an adopted `GenesisKeyDelegation`
    /// (`adoptGenesisDelegs`, [`crate::eras::common::adopt_matured_genesis_delegs`]) changes it;
    /// nothing re-reads the genesis file. So a snapshot load and a Haskell/Mithril import, whose
    /// state already carries the map, must keep it. Returns `true` when it seeded.
    ///
    /// A state with a tip and no map is not seeded: the chain may have replaced a delegate of
    /// the genesis file since. See [`Self::lacks_genesis_delegates`].
    pub fn seed_genesis_delegates_if_absent(
        &mut self,
        entries: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
    ) -> bool {
        if !self.genesis_delegates.is_empty()
            || self.tip.point != dugite_primitives::block::Point::Origin
        {
            return false;
        }
        self.set_genesis_delegates(entries);
        true
    }

    /// Whether this ledger has lost its genesis delegates: it has a tip and no delegates, though
    /// the genesis file of its network names some, and nothing ever removes one. Below protocol
    /// version 9 they sign the protocol parameter updates and, while `d > 0`, blocks, so such a
    /// ledger must not be used. From version 9 on nothing is decided by them.
    ///
    /// Call it after [`Self::apply_genesis_config`].
    pub fn lacks_genesis_delegates(&self) -> bool {
        let in_genesis_file = self
            .genesis_config()
            .and_then(|config| config.shelley.as_ref())
            .is_some_and(|shelley| !shelley.genesis_delegates.is_empty());
        in_genesis_file
            && self.genesis_delegates.is_empty()
            && self.tip.point != dugite_primitives::block::Point::Origin
            && self.epochs.protocol_params.protocol_version_major < 9
    }

    /// Load genesis delegates from Shelley genesis data.
    ///
    /// Each entry is (genesis_key_hash_28, delegate_key_hash_28, vrf_key_hash_32)
    /// as raw bytes. Called during node initialization from `ShelleyGenesis::gen_delegs_entries()`.
    pub fn set_genesis_delegates(&mut self, entries: &[(Vec<u8>, Vec<u8>, Vec<u8>)]) {
        self.genesis_delegates.clear();
        for (genesis_hash, delegate_hash, vrf_hash) in entries {
            if genesis_hash.len() == 28 && delegate_hash.len() == 28 && vrf_hash.len() == 32 {
                let gkey = Hash28::from_bytes({
                    let mut buf = [0u8; 28];
                    buf.copy_from_slice(genesis_hash);
                    buf
                });
                let dkey = Hash28::from_bytes({
                    let mut buf = [0u8; 28];
                    buf.copy_from_slice(delegate_hash);
                    buf
                });
                let vrf = Hash32::from_bytes({
                    let mut buf = [0u8; 32];
                    buf.copy_from_slice(vrf_hash);
                    buf
                });
                self.genesis_delegates.insert(gkey, (dkey, vrf));
            }
        }
    }

    /// Run the UTxO translations of the eras a chain skips at its start, see
    /// [`crate::eras::shelley::translate_genesis_utxo_to_start_era`]. Call it between
    /// the seeding of the Byron genesis outputs and that of the Shelley `initialFunds`.
    pub fn translate_genesis_utxo_to_start_era(&mut self, start_era: Era) {
        crate::eras::shelley::translate_genesis_utxo_to_start_era(
            &mut self.utxo,
            &mut self.epochs,
            start_era,
        );
    }

    /// Seed the UTxO set with genesis UTxOs (from Byron genesis nonAvvmBalances).
    ///
    /// Each genesis UTxO is assigned a deterministic transaction hash derived from
    /// blake2b-256 of the address bytes, with sequential output indices.
    /// This MUST be called before replaying blocks from genesis.
    pub fn seed_genesis_utxos(&mut self, entries: &[(Vec<u8>, u64)]) {
        let mut seeded = 0u64;
        let mut total_lovelace = 0u64;

        for (address, lovelace) in entries {
            // No zero-value skip. This was the SECOND copy of that filter — the
            // genesis parser had one too — and removing only the parser's left
            // the count unchanged, which is how a duplicated guard hides a fix.
            //
            // cardano-ledger keeps zero-value genesis entries:
            // `genesisUtxo = fromBalances (avvmBalances <> nonAvvmBalances)` is a
            // plain `M.toList` with no filter, `mkLovelace` bounds only from
            // above, and `fromTxOut` keys each TxIn on the output ADDRESS
            // (`Cardano/Chain/UTxO/GenesisUTxO.hs`, `UTxO.hs`,
            // `Common/Lovelace.hs`). Shelley's `genesisUTxO` is the same shape.
            //
            // Measured on preprod, whose Byron genesis has 8 `nonAvvmBalances`
            // entries of which SEVEN are zero: cardano-node reports UTxO count 8
            // at Byron epochs 1-3, dugite reported 1, and the BALANCES agreed to
            // the lovelace — which is why every check that sums was blind.
            //
            // False reject on block validity: a transaction spending one of
            // those outputs is accepted by cardano-node and was rejected here
            // with `InputNotFound`.
            //
            // They live as long as the chain is in Byron. The translation to
            // Shelley drops them: at the Byron-to-Shelley block, or right after
            // this seeding on a chain that does not start in Byron (preview),
            // see `translate_genesis_utxo_to_start_era`.

            // Derive a deterministic tx hash from the address (matches Byron genesis UTxO format)
            let tx_hash = dugite_primitives::hash::blake2b_256(address);

            let input = dugite_primitives::transaction::TransactionInput {
                transaction_id: tx_hash,
                index: 0,
            };

            // Parse the address bytes, or fall back to Byron if parsing fails
            let addr = dugite_primitives::Address::from_bytes(address).unwrap_or(
                dugite_primitives::Address::Byron(dugite_primitives::address::ByronAddress {
                    payload: address.clone(),
                }),
            );

            let output = dugite_primitives::transaction::TransactionOutput {
                address: addr,
                value: dugite_primitives::value::Value {
                    coin: Lovelace(*lovelace),
                    multi_asset: std::collections::BTreeMap::new(),
                },
                datum: dugite_primitives::transaction::OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            };

            self.utxo.utxo_set.insert(input, output);
            seeded += 1;
            total_lovelace += lovelace;
        }

        // Deduct seeded lovelace from reserves per Shelley spec:
        // reserves = maxLovelaceSupply - totalBalance(initialUTxO)
        // Without this, monetary expansion (rho * reserves) is computed on too
        // large a reserves value, draining reserves too fast and overfilling
        // the treasury.
        self.epochs.reserves.0 = self
            .epochs
            .reserves
            .0
            .checked_sub(total_lovelace)
            .expect("genesis UTxO total exceeds maxLovelaceSupply — invariant broken");

        debug!(
            "Ledger: seeded {} genesis UTxOs ({} lovelace, reserves now {})",
            seeded, total_lovelace, self.epochs.reserves.0
        );
    }

    /// Seed a genesis pool registration into the ledger state.
    ///
    /// Inserts the pool registration into `pool_params` and nothing else.
    ///
    /// The pool's reward account and owners are NOT registered as stake
    /// accounts. Haskell's genesis pool injection writes only
    /// `psStakePools` (cardano-ledger 95b369053fd3,
    /// `eras/shelley/impl/src/Cardano/Ledger/Shelley/Transition.hs` L527-545,
    /// `injectStakePools`: `Map.insert poolId (mkStakePoolState ...)` and
    /// `psStakePoolsL .~ poolsMap`); the accounts map is written only by the
    /// `sgsStake` injection (L270-305 Shelley, and
    /// `eras/conway/impl/src/Cardano/Ledger/Conway/Transition.hs` L214-237
    /// Conway). A pool reward credential is registered at genesis only if it
    /// also appears in `staking.stake`, which `seed_genesis_delegation`
    /// handles.
    ///
    /// Registering it here made a delegation-only certificate for that
    /// credential pass the DELEG registration check, so dugite admitted and
    /// forged a transaction cardano-node rejects with
    /// `StakeKeyNotRegisteredDELEG`, and it refused a registration
    /// certificate for the same credential that cardano-node accepts.
    pub fn seed_genesis_pool(&mut self, registration: PoolRegistration) {
        let pool_id = registration.pool_id;

        let pool_params = Arc::make_mut(&mut self.certs.pool_params);
        pool_params.insert(pool_id, registration);
        // Haskell's `injectStakePools` builds each genesis pool with
        // `mkStakePoolState epoch ppPoolDeposit mempty params`
        // (`Shelley/Transition.hs` L527-545, cardano-ledger 95b369053fd3), so
        // its `spsDeposit` is the genesis `ppPoolDeposit` and a later
        // retirement refunds that amount. Without the entry the pool would be
        // missing from the pool obligation and the refund would fall to
        // whatever `pool_deposit` is current at retirement.
        self.certs
            .pool_deposits
            .insert(pool_id, self.epochs.protocol_params.pool_deposit.0);

        debug!("Ledger: seeded genesis pool {}", pool_id.to_hex());
    }

    /// Seed a genesis stake delegation into the ledger state.
    ///
    /// Maps a stake credential (as padded Hash32) to a pool ID (Hash28).
    /// Registers the credential in reward accounts with zero balance, and records
    /// the deposit it holds.
    ///
    /// Haskell registers each `sgsStake` credential with `ppKeyDeposit`
    /// (`shelleyRegisterInitialAccounts`, `Shelley/Transition.hs` L568-581, and
    /// `injectStakeCredentials` L276-296: `registerShelleyAccount cred ptr deposit
    /// (Just pool)` with `deposit = ppKeyDeposit`), and a deregistration refunds
    /// that stored amount. The initial `utxosDeposited` is zero
    /// (`createInitialState`, L441-442: `smartUTxOState pp initialUtxo zero zero
    /// govState zero`) and neither function touches it, so
    /// `total_stake_key_deposits` is left alone; the first epoch boundary
    /// recomputes it from the stored deposits, as Haskell's `totalObligation`
    /// does.
    ///
    /// `pointer` is the certificate pointer the credential is registered at: the
    /// Shelley-to-Babbage `injectStakeCredentials` gives each one its own
    /// (`indexToPtr`), the Conway one (`Conway/Transition.hs` L207-235) none.
    pub fn seed_genesis_delegation(
        &mut self,
        stake_credential: Hash32,
        pool_id: Hash28,
        pointer: Option<dugite_primitives::credentials::Pointer>,
    ) {
        self.certs.delegations.insert(stake_credential, pool_id);
        if let Some(pointer) = pointer {
            self.certs.pointer_map.insert(pointer, stake_credential);
        }
        // Register stake credential in reward accounts if not present.
        self.certs
            .reward_accounts
            .entry(stake_credential)
            .or_insert(Lovelace(0));
        let key_deposit = self.epochs.protocol_params.key_deposit.0;
        self.certs
            .stake_key_deposits
            .entry(stake_credential)
            .or_insert(key_deposit);
    }

    /// Apply one entry of the Conway genesis `delegs`: `processDelegation` (cardano-ledger
    /// 8af7a3a915, `Conway/Rules/Deleg.hs` L308-380) on the state the Shelley genesis staking
    /// and the genesis DReps left.
    ///
    /// It changes an existing account only. A credential without one gets none, but a
    /// registered DRep it names still lists it (`isNothing mAccountState`).
    pub fn seed_genesis_conway_delegation(
        &mut self,
        credential: &Credential,
        pool_id: Option<Hash28>,
        drep: Option<&DRep>,
    ) {
        let key = credential.to_typed_hash32();
        let governance = Arc::make_mut(&mut self.gov.governance);
        if self.certs.reward_accounts.contains_key(&key) {
            if let Some(pool_id) = pool_id {
                self.certs.delegations.insert(key, pool_id);
            }
            if let Some(drep) = drep {
                governance::delegate_vote(false, key, drep, governance);
            }
            return;
        }
        warn!(
            credential = %key.to_hex(),
            "The Conway genesis delegates a credential that has no stake account"
        );
        let target = drep.and_then(|d| d.credential_hash32());
        if let Some(drep) = target.and_then(|t| governance.dreps.get_mut(&t)) {
            drep.delegs.insert(key);
        }
    }

    /// Finalize genesis state for cold-start block production.
    ///
    /// Mirrors Haskell's `resetStakeDistribution` (cardano-ledger
    /// `Shelley/Transition.hs`): after `seed_genesis_utxos`, `seed_genesis_pool`,
    /// and `seed_genesis_delegation` have been called, builds the initial
    /// stake/pool distribution and pre-populates the `mark` and `set`
    /// snapshots so that Praos leader election works from slot 0.
    ///
    /// In Haskell, leader election reads `nesPd` (active pool distribution),
    /// which `resetStakeDistribution` fills with the post-genesis pool stake.
    /// Dugite's forge path uses `snapshots.set` for the same purpose, so we
    /// populate both `mark` and `set` with the same genesis-derived data.
    ///
    /// On a chain whose genesis ledger is already Shelley-based (Shelley
    /// triggered at epoch 0), `Node::init_fresh_ledger` then also seeds `go`
    /// from this `mark` (see [`Self::seed_initial_stake_snapshots`]), as
    /// cardano-node 11.2.x does.
    ///
    /// No-op on Mithril-restored state, where snapshots are already loaded
    /// from the Haskell snapshot file.
    pub fn finalize_genesis_state(&mut self) {
        use tracing::info;

        // If a snapshot is already present (Mithril restore path), do nothing.
        if self.epochs.snapshots.set.is_some() || self.epochs.snapshots.mark.is_some() {
            return;
        }

        // Build stake_map from seeded UTxOs so pool_stake can be computed.
        self.rebuild_stake_distribution();

        // Build pool_stake and snapshot_stake exactly as the SNAP rule does
        // for the mark snapshot at an epoch boundary.
        let mut pool_stake: HashMap<Hash28, Lovelace> =
            HashMap::with_capacity(self.certs.pool_params.len());
        let mut snapshot_stake: HashMap<Hash32, Lovelace> =
            HashMap::with_capacity(self.certs.delegations.len());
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
            let total = Lovelace(utxo_stake.0.saturating_add(reward_balance.0));
            // Like SNAP: a zero-stake delegator still gives its pool an entry
            // (`pool_num_delegators > 0`), but is not an `ActiveStake` entry.
            *pool_stake.entry(*pool_id).or_insert(Lovelace(0)) += total;
            if total.0 > 0 {
                snapshot_stake.insert(*cred_hash, total);
            }
        }

        // `resetStakeDistribution` takes the mark from the same instant stake as SNAP, so
        // a pointer-addressed fund counts toward the credential its pointer names.
        for (pointer, coin) in &self.epochs.ptr_stake {
            let Some(cred_hash) = self.certs.pointer_map.get(pointer) else {
                continue;
            };
            if let (true, Some(pool_id)) = (*coin > 0, self.certs.delegations.get(cred_hash)) {
                *pool_stake.entry(*pool_id).or_insert(Lovelace(0)) += Lovelace(*coin);
                *snapshot_stake.entry(*cred_hash).or_insert(Lovelace(0)) += Lovelace(*coin);
            }
        }

        // `snapShotFromInstantStake` (cardano-ledger 8af7a3a915, `State/SnapShots.hs`
        // L626-628) is `resetStakePoolsSnapShot (VMap.fromMap psStakePools) $ mkSnapShot
        // activeStake VMap.empty`: the mark holds EVERY registered pool, with or without
        // stake delegated to it. So a genesis with pools and no delegated stake still has a
        // mark, one without active stake. Only a genesis with neither leaves Haskell's
        // empty snapshot, which is `None` here.
        if snapshot_stake.is_empty() && self.certs.pool_params.is_empty() {
            return;
        }

        let total_pool_stake: u64 = pool_stake
            .values()
            .fold(0u64, |acc, l| acc.saturating_add(l.0));
        info!(
            pools = pool_stake.len(),
            delegations = self.certs.delegations.len(),
            total_pool_stake_ada = total_pool_stake / 1_000_000,
            "Genesis: seeded initial stake/pool snapshot for cold-start leader election"
        );

        // Convert imbl::HashMap delegations → Arc<std::HashMap> for StakeSnapshot.
        let genesis_delegations = delegations_with_stake(&self.certs.delegations, &snapshot_stake);
        let (pool_num_delegators, pool_self_delegated_owners) = pool_delegator_data(
            self.certs.delegations.values(),
            |k| self.certs.delegations.get(k),
            &self.certs.pool_params,
            &self.certs.unusual,
        );
        let snap = StakeSnapshot {
            epoch: self.epoch,
            delegations: genesis_delegations,
            pool_num_delegators,
            pool_self_delegated_owners,
            pool_stake,
            pool_params: Arc::clone(&self.certs.pool_params),
            stake_distribution: Arc::new(snapshot_stake),
            epoch_fees: dugite_primitives::value::Pot(0),
            epoch_block_count: 0,
            epoch_blocks_by_pool: Arc::new(HashMap::new()),
            leios_committee_size: 0,
            leios_max_key_age: 0,
            unusual: None,
            committee: Default::default(),
        };

        self.epochs.snapshots.mark = Some(snap.clone());
        self.epochs.snapshots.set = Some(snap);
    }

    /// Warm the `set` and `go` stake snapshots from the genesis `mark`, for a
    /// chain whose genesis ledger is already in a Shelley-based era because
    /// the Shelley hard fork is triggered at epoch 0.
    ///
    /// Mirrors ouroboros-consensus-cardano 5.4.0.1 (the version cardano-node
    /// 11.2.2 ships), `Ouroboros/Consensus/Cardano/Node.hs:398-408`:
    ///
    /// ```haskell
    /// seedInitialStakeSnapshots maxKeyAge trigger nes = case trigger of
    ///   TriggerHardForkAtEpoch (EpochNo 0) -> nes & snapshotsL %~ seedGo . seedSet
    ///   TriggerHardForkAtEpoch (EpochNo 1) -> nes & snapshotsL %~ seedSet
    ///   _ -> nes
    ///  where
    ///   seedSet ss = ss & ssStakeSetL .~ mkSetSnapShot (ss ^. ssStakeMarkL) maxKeyAge
    ///   seedGo ss = ss & ssStakeGoL .~ mkGoSnapShot (ss ^. ssStakeSetL)
    /// ```
    ///
    /// applied in `shelleyInjection` (`:936-946`) to the ledger state of the
    /// era that is current at slot 0, right after cardano-ledger's
    /// `injectIntoTestState` (`resetStakeDistribution`, which seeds only
    /// `ssStakeMark` and `nesPd`). `mkSetSnapShot`/`mkGoSnapShot`
    /// (cardano-ledger-core `State/SnapShots.hs:499-521`) copy the mark's
    /// `SnapShot` unchanged. `ssFee`, `nesBprev` and the epoch are untouched.
    ///
    /// A chain that starts in Dijkstra has a Leios committee from its first epoch on
    /// (cardano-ledger 12.0.1 `Dijkstra/Transition.hs`, `seatInitialLeiosCommittee`),
    /// and the VRF and BLS keys of its genesis pools count as in use (`injectIntoTestState`).
    ///
    /// Only the epoch-0 branch is reachable: the injection runs on the era
    /// that `injectInitialExtLedgerState` reaches at slot 0, and an era is
    /// current at slot 0 only if its own trigger is `TriggerHardForkAtEpoch 0`.
    /// With Shelley at epoch 1 the genesis era is Byron and nothing is seeded.
    /// So the caller gates this on "the genesis ledger is Shelley-based"
    /// (Shelley triggered at epoch 0), and this sets `go = set = mark`.
    ///
    /// A genesis without staking leaves `mark` as `None` (Haskell: an empty
    /// snapshot), and `set`/`go` stay `None` (also empty).
    pub fn seed_initial_stake_snapshots(&mut self) {
        let (committee_size, max_key_age) = match &self.epochs.protocol_params.dijkstra {
            Some(own) => (own.leios_committee_size, self.leios_max_key_age()),
            None => (0, 0),
        };
        if self.epochs.protocol_params.dijkstra.is_some() {
            // `populateBlsKeyHashes . populateVRFKeyHashes`
            crate::eras::dijkstra_pool::recount_keys(&mut self.certs);
        }
        let Some(mark) = self.epochs.snapshots.mark.as_mut() else {
            return;
        };
        // seedGo: go = mkGoSnapShot set, the stake alone
        let go = mark.clone();
        mark.leios_committee_size = committee_size;
        mark.leios_max_key_age = max_key_age;
        // seedSet: set = mkSetSnapShot mark
        let set = mark.clone();
        self.epochs.snapshots.set = Some(set);
        self.epochs.snapshots.go = Some(go);
    }

    /// Advance the ledger tip through a Byron Epoch Boundary Block (EBB).
    ///
    /// EBBs carry no transactions and do not mutate the UTxO set, stake
    /// distribution, or any other ledger data.  They exist solely so that
    /// the next real Byron block can reference them via `prev_hash`, forming
    /// an unbroken hash chain across epoch boundaries.
    ///
    /// This method advances `self.tip` so that the EBB hash becomes the
    /// current tip hash, allowing the subsequent block's `prev_hash` check
    /// to pass.  The slot is preserved from the previous real block because
    /// EBBs do not occupy slots — this prevents incorrect "block already
    /// applied" skips in the sync loop which compares `block.slot <= ledger_slot`.
    ///
    /// # Errors
    /// Returns `LedgerError::EpochTransition` if called outside the Byron era,
    /// since EBBs do not exist in Shelley or later eras.
    pub fn advance_past_ebb(&mut self, ebb_hash: Hash32) -> Result<(), LedgerError> {
        use dugite_primitives::era::Era;

        // EBBs only exist in the Byron era.  Calling this in Shelley+ is a programming error.
        if self.era != Era::Byron {
            return Err(LedgerError::EpochTransition(format!(
                "EBB advance called in non-Byron era {:?}; EBBs do not exist after Byron",
                self.era
            )));
        }

        // Preserve the slot of the current tip.  The EBB has no slot of its
        // own; by keeping the previous slot we ensure the next real block's slot
        // satisfies `slot > ledger_slot` so it is not incorrectly skipped.
        let preserved_slot = self.tip.point.slot().unwrap_or(SlotNo(0));

        trace!(
            ebb_hash = %ebb_hash.to_hex(),
            preserved_slot = preserved_slot.0,
            current_tip = %self.tip.point,
            "Ledger: advancing tip through EBB"
        );

        // Advance the tip hash to the EBB hash while keeping the slot from the
        // previous block.  Block number is also preserved since EBBs do not
        // increment the block counter.
        self.sync_header_history();
        self.tip = Tip {
            point: Point::Specific(preserved_slot, ebb_hash),
            block_number: self.tip.block_number,
        };
        self.record_header_state(None);

        Ok(())
    }

    pub fn current_slot(&self) -> Option<SlotNo> {
        self.tip.point.slot()
    }

    pub fn current_block_number(&self) -> BlockNo {
        self.tip.block_number
    }

    /// Roll back the entire ledger state to a chain point using the
    /// in-memory [`LedgerSeq`] as the source of truth for non-UTxO state.
    ///
    /// This is the primary rollback path for in-volatile-window targets
    /// (Subsystem 4 — supersedes the snapshot-reload-and-replay approach
    /// for any target whose hash matches a delta in the seq's volatile
    /// window).  It is O(n) where `n` is the rollback distance — never
    /// triggers a full ledger replay.
    ///
    /// # Steps
    ///
    /// 1. Compute `n` from the target point via [`LedgerSeq::find_rollback_n`].
    ///    Returns `None` if the point is outside the volatile window — the
    ///    caller must fall back to snapshot-driven recovery.
    /// 2. Reverse-apply the trailing `n` UTxO diffs to the live UTxO set
    ///    (both the in-memory map and the LSM-backed store stay in sync
    ///    via the `UtxoSet::insert/remove` write-through).
    /// 3. Truncate the live `DiffSeq` by the same `n` entries.
    /// 4. Roll back the [`LedgerSeq`] (drops trailing deltas + invalidates
    ///    checkpoints that pointed into the removed range).
    /// 5. Replace every non-UTxO field on `self` with the seq's
    ///    reconstructed tip state — including `epoch_fees` / `pending_donations`
    ///    (the two UTxO-adjacent scalars the seq tracks via `BlockFieldsDelta`,
    ///    since #782) and `genesis_delegates` (a top-level field the seq
    ///    tracks via a dedicated delta snapshot, also since #782 — it is not
    ///    covered by the wholesale `certs`/`gov`/`consensus`/`epochs`
    ///    sub-state copies below because it lives directly on `LedgerState`).
    ///
    /// The LSM UTxO store stays attached the whole time: the `UtxoSet`
    /// already write-throughs to the LSM store on `insert`/`remove`, so
    /// the reverse-apply at step 2 leaves the on-disk store in the
    /// rolled-back state without a detach/re-attach dance (which would
    /// risk re-migrating reconstruction-window UTxOs over correct LSM
    /// entries via [`Self::attach_utxo_store`]).
    ///
    /// Static configuration fields (`epoch_length`, `slot_config`,
    /// `byron_epoch_length`, etc.) are unchanged by rollback and are
    /// left untouched on `self`.
    ///
    /// # Returns
    ///
    /// The number of blocks rolled back (`Some(n)`), or `None` if the
    /// target was outside the volatile window.
    ///
    /// Matches Haskell's `LedgerDB.V2.LedgerSeq.rollbackToPoint` followed
    /// by a single in-memory commit.
    pub fn rollback_via_seq(
        &mut self,
        seq: &mut crate::ledger_seq::LedgerSeq,
        target_point: &Point,
    ) -> Option<usize> {
        let n = seq.find_rollback_n(target_point)?;
        if n == 0 {
            return Some(0);
        }

        // `diff_seq` and `seq` are two structures with one entry per block each. Both
        // hold the last k blocks, and saving a snapshot leaves both as they are, so
        // `n` blocks are normally in both. If `diff_seq` were ever the shorter one,
        // undoing only its entries while the rest of the state goes back `n` blocks
        // would silently part the UTxO set from the rest. So this is checked before
        // anything changes: on `None` the caller reloads a snapshot (#806).
        if n > self.utxo.diff_seq.len() {
            tracing::warn!(
                n,
                have = self.utxo.diff_seq.len(),
                "LedgerSeq/DiffSeq desync: DiffSeq too short to cover rollback; falling back to snapshot recovery"
            );
            return None;
        }

        // Step 1+2: pop the trailing n UTxO diffs and invert each one on the
        // live store.  `DiffSeq::rollback` removes them from the seq; the
        // returned `Vec` is consumed here for the reverse-apply.
        let diffs = self.utxo.diff_seq.rollback(n);
        for (_slot, _hash, diff) in &diffs {
            // Invert `apply` exactly. Forward apply is inserts-then-deletes
            // (`ledger_seq.rs` flattened path), so the inverse must re-insert
            // `deletes` FIRST, then remove `inserts`. Within one block's merged
            // diff, an output created by tx_i and spent by tx_j (j>i) appears in
            // BOTH `inserts` and `deletes` (`UtxoDiff::merge` appends, no
            // cancellation). Removing inserts first then re-inserting deletes
            // would materialize that phantom UTxO (a spent-in-block output). The
            // opposite overlap (TxIn deleted then re-created in one block) is
            // impossible — recreating `(txhash, ix)` needs a duplicate tx hash —
            // so this ordering is the exact inverse in all cases. (#781)
            for (input, output) in &diff.deletes {
                self.utxo.utxo_set.insert(input.clone(), output.clone());
            }
            for (input, _output) in &diff.inserts {
                self.utxo.utxo_set.remove(input);
            }
        }

        // Step 3: roll back the seq.
        seq.rollback(n);

        // Step 4: replace non-UTxO state from the seq's reconstructed tip.
        self.install_non_utxo_state(seq.tip_state());

        Some(n)
    }

    /// Whether `seq` can reconstruct this ledger's CURRENT state, which is
    /// what [`Self::restore_after_failed_apply`] needs after a failed apply.
    ///
    /// `find_rollback_n` is `None` on an incoherent window and treats the two
    /// spellings of Origin as equal; `Some(0)` is "the seq tip IS the ledger
    /// tip". A caller about to apply a block checks this FIRST: once the
    /// apply has failed, the pre-block state can no longer be rebuilt from
    /// the live ledger, so a seq that cannot do it has to be re-anchored
    /// before the block goes in, not after.
    pub fn failed_apply_is_undoable(&self, seq: &crate::ledger_seq::LedgerSeq) -> bool {
        seq.find_rollback_n(&self.tip.point) == Some(0)
    }

    /// Undo a block apply that returned `Err`, using the [`LedgerSeq`] whose
    /// tip is the state before that block.
    ///
    /// A `ValidateAll` apply that fails has already undone its UTxO changes
    /// (its undo journal, see `apply_block_impl`), but the epoch tick, era
    /// translation and the transactions before the failing one may have
    /// changed every other sub-state. The block never advanced `self.tip`, so
    /// the seq's tip — the last block pushed — is the pre-block state; this
    /// replaces every non-UTxO field with it, exactly as
    /// [`Self::rollback_via_seq`] does for a rollback of `n >= 1` blocks.
    ///
    /// Returns `false`, changing nothing, when the seq cannot reconstruct
    /// that state: its window is incoherent (#985), or its tip is not the
    /// ledger tip. The caller must then treat the ledger as unusable.
    ///
    /// Haskell: a rejected block leaves no trace, because `applyBlockEither`
    /// returns `Left` and its partially-applied state is dropped
    /// (`Cardano.Ledger.Shelley.API.Validation`, cardano-ledger `f649f975`).
    pub fn restore_after_failed_apply(&mut self, seq: &crate::ledger_seq::LedgerSeq) -> bool {
        if !self.failed_apply_is_undoable(seq) {
            return false;
        }
        self.install_non_utxo_state(seq.tip_state());
        true
    }

    /// Replace every field a block apply can change, except the UTxO set and
    /// its diff window, with `new_state`'s.
    fn install_non_utxo_state(&mut self, new_state: LedgerState) {
        self.certs = new_state.certs;
        self.gov = new_state.gov;
        self.consensus = new_state.consensus;
        self.epochs = new_state.epochs;
        self.tip = new_state.tip;
        self.era = new_state.era;
        self.epoch = new_state.epoch;
        self.pending_era_transition = new_state.pending_era_transition;
        self.era_starts = new_state.era_starts.clone();
        self.blocks_after_voting = new_state.blocks_after_voting;
        self.last_eb_announcement = new_state.last_eb_announcement;
        self.utxo.epoch_fees = new_state.utxo.epoch_fees;
        self.utxo.pending_donations = new_state.utxo.pending_donations;
        // #782: top-level field, not covered by the sub-state copies above.
        self.genesis_delegates = new_state.genesis_delegates;
        // #804: same rationale — `future_gen_delegs` lives directly on
        // `LedgerState`, tracked via its own delta snapshot.
        self.future_gen_delegs = new_state.future_gen_delegs;
        // #1084: same rationale — `byron` lives directly on `LedgerState`,
        // tracked via `LedgerDelta::byron_snapshot`.
        self.byron = new_state.byron;
        self.phase2_apply_horizon = None;
        self.rewind_header_history();
    }
}

// ── Haskell snapshot conversion helpers ─────────��────────────────────────────

/// Convert a Haskell credential `(tag, Hash28)` to dugite's `Hash32` key format.
///
/// Matches `Credential::to_typed_hash32()`: the 28-byte hash occupies bytes [0..28],
/// byte 28 is `0x01` for script credentials (tag=1), `0x00` for key credentials (tag=0).
fn haskell_credential_to_hash32(tag: u8, hash: &Hash28) -> Hash32 {
    let mut bytes = [0u8; 32];
    bytes[..28].copy_from_slice(hash.as_bytes());
    if tag == 1 {
        bytes[28] = 0x01;
    }
    Hash32::from_bytes(bytes)
}

/// Convert a Haskell `HaskellStakePoolState` to dugite's `PoolRegistration`.
fn convert_pool_registration(
    pool_id: Hash28,
    pool: &dugite_serialization::haskell_snapshot::types::HaskellStakePoolState,
    network: dugite_primitives::network::NetworkId,
) -> PoolRegistration {
    use dugite_primitives::transaction::Relay;
    use dugite_serialization::haskell_snapshot::types::HaskellRelay;

    let relays: Vec<Relay> = pool
        .relays
        .iter()
        .map(|r| match r {
            HaskellRelay::SingleHostAddr(port, ipv4, ipv6) => Relay::SingleHostAddr {
                port: *port,
                ipv4: *ipv4,
                ipv6: *ipv6,
            },
            HaskellRelay::SingleHostName(port, dns) => Relay::SingleHostName {
                port: *port,
                dns_name: dns.clone(),
            },
            HaskellRelay::MultiHostName(dns) => Relay::MultiHostName {
                dns_name: dns.clone(),
            },
        })
        .collect();

    let (metadata_url, metadata_hash) = match &pool.metadata {
        Some((url, hash)) => (Some(url.clone()), Some(hash.clone())),
        None => (None, None),
    };

    PoolRegistration {
        pool_id,
        vrf_keyhash: pool.vrf_hash,
        pledge: Lovelace(pool.pledge),
        cost: Lovelace(pool.cost),
        margin_numerator: pool.margin_num,
        margin_denominator: pool.margin_den,
        reward_account: pool.reward_account.to_address(network),
        owners: pool.owners.clone(),
        relays,
        metadata_url,
        metadata_hash,
        bls_key: pool.bls_key.as_ref().map(convert_bls_key),
    }
}

/// Convert a pool's BLS key.
fn convert_bls_key(
    key: &dugite_serialization::haskell_snapshot::types::HaskellBlsKey,
) -> RegisteredBlsKey {
    use dugite_serialization::haskell_snapshot::types::HaskellBlsKey;
    match key {
        HaskellBlsKey::State {
            public_key,
            registered_in,
        } => RegisteredBlsKey::Active {
            public_key: public_key.clone(),
            registered_in: *registered_in,
        },
        HaskellBlsKey::Certified(key) => RegisteredBlsKey::Future(key.clone()),
    }
}

/// Whether the committee computed from an imported `set` snapshot is the one the file has.
fn check_imported_leios_committee(
    set: &StakeSnapshot,
    imported: &[dugite_serialization::haskell_snapshot::types::HaskellLeiosSeat],
) -> Result<(), String> {
    let computed = set.leios_committee();
    if computed.len() != imported.len() {
        return Err(format!(
            "ssLeiosCommittee has {} seats, the set snapshot gives {}",
            imported.len(),
            computed.len()
        ));
    }
    for (index, (ours, theirs)) in computed.iter().zip(imported).enumerate() {
        let (num, den) = theirs.weight;
        let same_weight =
            u128::from(ours.stake.0) * u128::from(den) == u128::from(num) * ours.total_active_stake;
        if !same_weight || ours.public_key != theirs.public_key {
            return Err(format!(
                "ssLeiosCommittee: seat {index} is not that of pool {}, which the set snapshot \
                 gives",
                ours.pool.to_hex()
            ));
        }
    }
    Ok(())
}

/// Convert a Haskell `HaskellSnapShot` to dugite's `StakeSnapshot`.
///
/// A `StakePoolSnapShot` (cardano-node >= 11.0.1) holds the owners that delegate
/// to the pool, fixed when the snapshot is taken (cardano-ledger 8af7a3a915,
/// `State/SnapShots.hs` L217-257, `mkStakePoolSnapShot`):
///
/// ```haskell
/// selfDelegatedOwners =
///   Set.filter (\ownerKeyHash -> KeyHashObj ownerKeyHash `Set.member` spsDelegators) spsOwners
/// ```
///
/// and the rewards read that field, never `psStakePools` (`Shelley/Rewards.hs`
/// L308 for the members, L360 and L387 for the pledge). So it is the owner list
/// here, also when it is empty, and also for a pool that has retired or changed
/// its owners since. An owner missing from it has no stake in the snapshot, so
/// the pledge and the member rewards need no other.
///
/// `spssSelfDelegatedOwnersStake` is the sum of their stake in the same snapshot
/// (L230-235), which is what the rewards here add up. A file in which the two
/// differ is damaged or was read wrongly, and is refused.
///
/// The older layout has the full `StakePoolParams`, and all of it is used as it
/// is: a pool without owners there has none.
///
/// `live_pool_params`, the registrations of now, gives the newer layout the
/// relays and the metadata, which cardano-ledger's snapshot does not have and
/// nothing but the debug dump reads.
fn convert_stake_snapshot(
    snap: &dugite_serialization::haskell_snapshot::types::HaskellSnapShot,
    epoch: EpochNo,
    live_pool_params: &HashMap<Hash28, PoolRegistration>,
    network: dugite_primitives::network::NetworkId,
) -> Result<StakeSnapshot, String> {
    let mut delegations = HashMap::new();
    let mut stake_distribution = HashMap::new();
    let mut pool_stake: HashMap<Hash28, Lovelace> = HashMap::new();

    // Convert delegations and per-credential stake
    for ((tag, hash28), pool_id) in &snap.delegations {
        let cred_hash = haskell_credential_to_hash32(*tag, hash28);
        delegations.insert(cred_hash, *pool_id);
    }
    for ((tag, hash28), lovelace) in &snap.stake {
        let cred_hash = haskell_credential_to_hash32(*tag, hash28);
        stake_distribution.insert(cred_hash, Lovelace(*lovelace));

        // Accumulate pool stake from delegations
        if let Some(pool_id) = delegations.get(&cred_hash) {
            *pool_stake.entry(*pool_id).or_insert(Lovelace(0)) += Lovelace(*lovelace);
        }
    }

    // Convert pool params within the snapshot.
    let mut snapshot_pool_params = HashMap::new();
    for (pool_id, pool) in &snap.pool_params {
        let mut reg = convert_snapshot_pool_registration(*pool_id, pool, network);
        if let Some(recorded) = pool.self_delegated_owners_stake {
            let held: u128 = pool
                .self_delegated_owners
                .iter()
                .map(Hash28::to_hash32_padded)
                .filter(|owner| delegations.get(owner) == Some(pool_id))
                .filter_map(|owner| stake_distribution.get(&owner))
                .map(|stake| u128::from(stake.0))
                .sum();
            if held != u128::from(recorded) {
                return Err(format!(
                    "the owners of pool {} hold {held} lovelace, but the file says {recorded}; \
                     it is damaged or was read wrongly",
                    pool_id.to_hex()
                ));
            }
            reg.owners = pool.self_delegated_owners.clone();
            if let Some(live) = live_pool_params.get(pool_id) {
                reg.relays = live.relays.clone();
                reg.metadata_url = live.metadata_url.clone();
                reg.metadata_hash = live.metadata_hash.clone();
            }
        }
        snapshot_pool_params.insert(*pool_id, reg);
    }

    // `StakePoolSnapShot` carries `spssNumDelegators` and
    // `spssSelfDelegatedOwners` (counted from the pool's unfiltered delegator
    // set), so a cardano-node >= 11.0.1 snapshot supplies them exactly, and a
    // pool with delegators but no stake keeps a zero `pool_stake` entry. The
    // legacy `StakePoolParams` layout (<= 10.6.2) carries neither: for those
    // pools only, derive them from the active (non-zero) delegators.
    let (mut pool_num_delegators, mut pool_self_delegated_owners) = pool_delegator_data(
        delegations.values(),
        |k| delegations.get(k),
        &snapshot_pool_params,
        &Default::default(),
    );
    for (pool_id, pool) in &snap.pool_params {
        let Some(n) = pool.num_delegators else {
            continue;
        };
        pool_num_delegators.remove(pool_id);
        pool_self_delegated_owners.remove(pool_id);
        if n > 0 {
            pool_num_delegators.insert(*pool_id, n);
            pool_stake.entry(*pool_id).or_insert(Lovelace(0));
        }
        if !pool.self_delegated_owners.is_empty() {
            pool_self_delegated_owners.insert(*pool_id, pool.self_delegated_owners.clone());
        }
    }
    Ok(StakeSnapshot {
        epoch,
        pool_num_delegators,
        pool_self_delegated_owners,
        delegations: Arc::new(delegations),
        pool_stake,
        pool_params: Arc::new(snapshot_pool_params),
        stake_distribution: Arc::new(stake_distribution),
        epoch_fees: dugite_primitives::value::Pot(0), // Not stored per-snapshot in Haskell
        epoch_block_count: 0,                         // Not stored per-snapshot in Haskell
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    })
}

/// Convert a Haskell `HaskellSnapShotPool` to dugite's `PoolRegistration`.
fn convert_snapshot_pool_registration(
    pool_id: Hash28,
    pool: &dugite_serialization::haskell_snapshot::types::HaskellSnapShotPool,
    network: dugite_primitives::network::NetworkId,
) -> PoolRegistration {
    use dugite_primitives::transaction::Relay;
    use dugite_serialization::haskell_snapshot::types::HaskellRelay;

    let relays: Vec<Relay> = pool
        .relays
        .iter()
        .map(|r| match r {
            HaskellRelay::SingleHostAddr(port, ipv4, ipv6) => Relay::SingleHostAddr {
                port: *port,
                ipv4: *ipv4,
                ipv6: *ipv6,
            },
            HaskellRelay::SingleHostName(port, dns) => Relay::SingleHostName {
                port: *port,
                dns_name: dns.clone(),
            },
            HaskellRelay::MultiHostName(dns) => Relay::MultiHostName {
                dns_name: dns.clone(),
            },
        })
        .collect();

    let (metadata_url, metadata_hash) = match &pool.metadata {
        Some((url, hash)) => (Some(url.clone()), Some(hash.clone())),
        None => (None, None),
    };

    PoolRegistration {
        pool_id,
        vrf_keyhash: pool.vrf_hash,
        pledge: Lovelace(pool.pledge),
        cost: Lovelace(pool.cost),
        margin_numerator: pool.margin_num,
        margin_denominator: pool.margin_den,
        reward_account: pool.reward_account.to_address(network),
        owners: pool.owners.clone(),
        relays,
        metadata_url,
        metadata_hash,
        bls_key: pool.bls_key.as_ref().map(convert_bls_key),
    }
}

/// Convert a Haskell `HaskellDRep` to dugite's native `DRep`.
fn convert_haskell_drep(drep: &dugite_serialization::haskell_snapshot::types::HaskellDRep) -> DRep {
    use dugite_serialization::haskell_snapshot::types::HaskellDRep;
    match drep {
        HaskellDRep::KeyHash(h) => DRep::KeyHash(h.to_hash32_padded()),
        HaskellDRep::ScriptHash(h) => DRep::ScriptHash(*h),
        HaskellDRep::AlwaysAbstain => DRep::Abstain,
        HaskellDRep::AlwaysNoConfidence => DRep::NoConfidence,
    }
}

/// Extract a Hash32 from a Credential for use as a map key.
///
/// Uses `to_typed_hash32()` which encodes the credential TYPE (key vs script)
/// in byte 28 of the padding. This ensures key and script credentials with
/// the same 28-byte hash are stored as separate entries, matching Haskell's
/// `KeyHashObj` / `ScriptHashObj` distinction.
fn credential_to_hash(credential: &Credential) -> Hash32 {
    credential.to_typed_hash32()
}

/// Extract the staking credential hash from an address.
///
/// Handles Base addresses (embedded credential), Reward addresses, and
/// Pointer addresses (resolved via the pointer_map, matching Haskell's
/// DState ptrs). Returns None for Enterprise and Byron addresses.
///
/// In Conway (protocol version >= 9), pointer addresses are excluded from the
/// stake distribution — Haskell's `ConwayInstantStake` has no `sisPtrStake`
/// field and `addConwayInstantStake` returns `ans` unchanged for pointer
/// addresses.  When `exclude_ptrs` is true, pointer addresses return `None`.
/// The stake routing outcome for a UTxO output address.
///
/// Haskell's `ShelleyInstantStake` tracks pointer-addressed UTxO coins separately
/// in `sisPtrStake` and defers their resolution to SNAP time.  Base/Reward addresses
/// go directly into `sisCredentialStake` (our `stake_map`).  In Conway,
/// `ConwayInstantStake` omits pointer stake entirely.
pub(crate) enum StakeRouting {
    /// Credential hash — route coins to `stake_distribution.stake_map`.
    Credential(Hash32),
    /// Pointer key — route coins to `ptr_stake` (deferred resolution at SNAP time).
    Pointer(dugite_primitives::credentials::Pointer),
    /// No stake routing (Enterprise / Byron / unknown).
    None,
}

/// Classify a UTxO address into its stake-routing bucket.
///
/// * Base / Reward  → `StakeRouting::Credential` (eager resolution)
/// * Pointer        → `StakeRouting::Pointer` (deferred — key stored in `ptr_stake`)
/// * Everything else → `StakeRouting::None`
///
/// When `exclude_ptrs` is true (Conway era), pointer addresses return
/// `StakeRouting::None` — they are silently excluded as in `ConwayInstantStake`.
pub(crate) fn stake_routing(
    address: &dugite_primitives::address::Address,
    exclude_ptrs: bool,
) -> StakeRouting {
    use dugite_primitives::address::Address;
    match address {
        Address::Base(base) => StakeRouting::Credential(credential_to_hash(&base.stake)),
        Address::Reward(reward) => StakeRouting::Credential(credential_to_hash(&reward.stake)),
        Address::Pointer(ptr_addr) => {
            if exclude_ptrs {
                StakeRouting::None
            } else {
                StakeRouting::Pointer(ptr_addr.pointer)
            }
        }
        _ => StakeRouting::None,
    }
}

/// Legacy: Extract staking credential hash without pointer resolution.
/// Used in contexts where the pointer_map isn't available.
#[cfg(test)]
fn stake_credential_hash(address: &dugite_primitives::address::Address) -> Option<Hash32> {
    use dugite_primitives::address::Address;
    match address {
        Address::Base(base) => Some(credential_to_hash(&base.stake)),
        Address::Reward(reward) => Some(credential_to_hash(&reward.stake)),
        _ => None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("Block does not connect to tip: expected {expected}, got {got}")]
    BlockDoesNotConnect { expected: String, got: String },
    /// The block's number is not the one its predecessor dictates
    /// (`UnexpectedBlockNo`, Haskell `validateEnvelope`). See
    /// [`LedgerState::check_block_no`].
    #[error("Unexpected block number: expected {expected}, got {actual}")]
    UnexpectedBlockNo { expected: u64, actual: u64 },
    /// The block's era tag disagrees with the era the ledger is in.
    ///
    /// Haskell fixes a block's era from the ledger state (`extendToSlot`),
    /// never from a tag the block carries, and rejects a disagreeing block
    /// with `HardForkEnvelopeErrWrongEra` (header) /
    /// `HardForkLedgerErrorWrongEra` (ledger). See
    /// [`LedgerState::check_block_era`].
    #[error(
        "Block era {block_era} is not valid on a ledger in era {ledger_era}: {reason} \
         (HardForkLedgerErrorWrongEra)"
    )]
    WrongBlockEra {
        block_era: Era,
        ledger_era: Era,
        reason: &'static str,
    },
    #[error("UTxO error: {0}")]
    UtxoError(String),
    #[error("Invalid transaction: {0}")]
    InvalidTransaction(String),
    #[error("Epoch transition error: {0}")]
    EpochTransition(String),
    /// The attached UTxO store could not be put back to one of its snapshots.
    #[error("Failed to restore UTxO store snapshot: {0}")]
    UtxoStoreRestore(crate::utxo_store::UtxoStoreError),
    /// A ledger snapshot file could not be read. This says nothing about its
    /// content.
    #[error(transparent)]
    UnreadableSnapshot(#[from] UnreadableStoreSnapshot),
    /// A ledger snapshot file is not what a node wrote.
    #[error("the ledger snapshot {} is damaged: {what}", path.display())]
    DamagedSnapshot {
        path: std::path::PathBuf,
        what: String,
    },
    /// The stake that a ledger snapshot holds is not the one its outputs have.
    #[error("the stake in the ledger snapshot is not that of its UTxO set: {0}")]
    OtherStakeThanOutputs(String),
    #[error("Invalid protocol parameter: {0}")]
    InvalidProtocolParam(String),
    /// The `is_valid` tag of a block transaction contradicts the Plutus
    /// evaluation of its scripts: `is_valid = true` with failing scripts
    /// (`FailedUnexpectedly`), or `is_valid = false` with passing scripts
    /// (`PassedUnexpectedly`). Haskell `ValidationTagMismatch`
    /// (`Alonzo/Rules/Utxos.hs`, `Babbage/Rules/Utxos.hs expectScriptsToPass`
    /// and `babbageEvalScriptsTxInvalid`, reused by Conway): a `UTXOS`
    /// predicate failure, which fails the transaction's `LEDGER` rule and so
    /// the whole block (`LEDGERS` folds the transactions, `BBODY` embeds
    /// `LEDGERS`, `applyBlockEither` returns `Left` on any failure). Block-fatal
    /// at apply. `detail` starts with the Haskell constructor name.
    #[error("Validation tag mismatch at slot {slot} tx {tx_hash}: block flag is_valid={block_flag} but evaluation result is_valid={eval_result} (ValidationTagMismatch {detail})")]
    ValidationTagMismatch {
        slot: u64,
        tx_hash: String,
        block_flag: bool,
        eval_result: bool,
        detail: String,
    },
    #[error("Transaction validation failed at slot {slot} tx {tx_hash}: {errors}")]
    BlockTxValidationFailed {
        slot: u64,
        tx_hash: String,
        errors: String,
    },
    #[error("Block body size mismatch: actual serialized size {actual} != header claimed size {claimed} (WrongBlockBodySizeBBODY)")]
    WrongBlockBodySize { actual: u64, claimed: u64 },
    /// The raw block bytes of a Shelley+ block could not be walked to measure the body
    /// (BBODY `WrongBlockBodySizeBBODY` is an equality check, so an unmeasurable body can
    /// never be accepted).
    #[error("Block body size could not be measured from the raw block bytes")]
    BlockBodyUnmeasurable,
    /// A Dijkstra block that certifies an endorser block, whose transactions this node does not
    /// have. Under `ValidateAll` the certificate is valid. Without those transactions there is no
    /// state to apply the block to: it is as good as absent, and neither it nor whoever sent it is
    /// to blame.
    #[error(
        "The block at slot {slot} has a Leios certificate for the endorser block {endorser_block}, \
         whose transactions this node does not have"
    )]
    EndorserBlockMissing {
        slot: u64,
        endorser_block: LeiosPoint,
    },
    /// A Dijkstra block has a valid certificate for an endorser block that this ledger cannot
    /// apply. No verdict on the block: a quorum of the stake says that the endorser block does
    /// apply. The node has to stop, as cardano-node does (`InvalidEndorserBlockReferences`,
    /// `UndecodableEndorserBlock`).
    #[error(
        "The block {block} at slot {slot} has a valid Leios certificate for the endorser block \
         {endorser_block}, which cannot be applied: {reason}"
    )]
    EndorserBlockDoesNotApply {
        slot: u64,
        block: Hash32,
        endorser_block: Hash32,
        reason: String,
    },
    /// Phase-2 collection/context error on a block transaction — Haskell
    /// `UtxosFailure (CollectErrors …)` (Babbage+), raised regardless of
    /// the `is_valid` tag. Block-fatal at apply (#733): a block containing
    /// such a tx is invalid on every honest Haskell node.
    #[error(
        "Phase-2 collection error at slot {slot} tx {tx_hash}: {error} \
         (UtxosFailure CollectErrors — block invalid regardless of is_valid)"
    )]
    Phase2CollectErrors {
        slot: u64,
        tx_hash: String,
        error: String,
    },
    /// A Byron block/certificate/proposal/vote signature failed to verify
    /// (`ValidateAll` mode only — issue #1092). Block-fatal: an invalid
    /// signature means the item was never authenticated by any genesis-key
    /// authority, matching upstream's `PBftInvalidSignature` /
    /// `Certificate.hs::isValid` / `Registration.hs` / `Voting.hs`
    /// rejections — all unconditional checks upstream, unlike the Byron
    /// state-machine rules #1084 deliberately keeps as log-and-skip (see
    /// `eras::byron::apply_delegation_payload`'s doc).
    #[error("Byron {kind} signature verification failed at slot {slot}")]
    ByronSignatureInvalid { slot: u64, kind: String },
    /// A Byron block's body does not match the proof its header carries
    /// (`ValidateAll` mode only). Upstream's `validateHeaderMatchesBody`
    /// (`Cardano.Chain.Block.Validation`) raises `DelegationProofValidationError`,
    /// `UTxOProofValidationError` or `UpdateProofValidationError`; `part`
    /// names which. Block-fatal: the header is honest but the body was
    /// substituted, so the block is invalid on every Haskell node.
    #[error("Byron block body proof mismatch at slot {slot}: {part} (ChainValidationProofValidationError)")]
    ByronBodyProofMismatch { slot: u64, part: &'static str },
    /// A Byron delegation certificate, update proposal or vote violates the
    /// scheduling / registration / voting rules (`ValidateAll` only).
    /// Upstream's `ChainValidationDelegationSchedulingError` and
    /// `ChainValidationUpdateError` (`wrapError`, unconditional): block-fatal.
    #[error("Byron rule violation at slot {slot}: {rule}")]
    ByronRuleViolation { slot: u64, rule: String },
    /// A Byron block's slot is older than the last signed slot of the PBFT
    /// window (`ValidateAll` only): upstream's `PBftInvalidSlot`.
    #[error("Byron PBFT invalid slot: block slot {slot} < last signed slot {last_signed_slot} (PBftInvalidSlot)")]
    ByronPbftInvalidSlot { slot: u64, last_signed_slot: u64 },
    /// A genesis key (through its delegate) would sign more than
    /// `floor(0.22 * k)` of the last `k` Byron blocks (`ValidateAll` only):
    /// upstream's `PBftExceededSignThreshold`.
    #[error("Byron PBFT signature threshold exceeded at slot {slot}: genesis key {genesis_key} would have signed {signed} of the window, threshold {threshold} (PBftExceededSignThreshold)")]
    ByronPbftExceededSignThreshold {
        slot: u64,
        genesis_key: String,
        signed: u64,
        threshold: u64,
    },
}

#[cfg(test)]
mod tests;
