use crate::ledger_peers::{BigPool, LedgerPool, RelayAccessPoint};
use dugite_ledger::state::{EbAnnouncement, LeiosSeat, RegisteredBlsKey};
use dugite_primitives::block::Tip;
use dugite_primitives::time::{BlockNo, EpochNo};
use num_rational::BigRational;

/// Results from local state queries
#[derive(Debug, Clone)]
#[allow(dead_code)] // variants constructed in trait impl methods (dynamic dispatch)
pub enum QueryResult {
    EpochNo(u64),
    /// GetLedgerTip result (Shelley BlockQuery tag 0).
    ///
    /// Wire shape (MsgResult): `[4, [[slot, hash]]]`, `[4, [[]]]` at the origin (an empty
    /// `hash` here)
    ///
    /// The outer `array(1)` is the HFC EitherMismatch success wrapper (this is
    /// a BlockQuery > QueryIfCurrent), and the inner `[slot, hash]` is a bare
    /// `Point` — **not** a `Tip`. GetLedgerTip deliberately does not include
    /// `block_no`; callers who need it must issue `GetChainBlockNo` (top-level
    /// outer tag 2) separately. See issue #407.
    LedgerTip {
        slot: u64,
        hash: Vec<u8>,
    },
    CurrentEra(u32),
    SystemStart(String),
    /// `GetChainBlockNo` (top-level tag 2): `WithOrigin BlockNo`, `None` at the origin. The
    /// first block of a chain has the number 0 too.
    ChainBlockNo(Option<u64>),
    /// GetChainPoint result: Point encoding ([slot, hash] or [] for Origin).
    ///
    /// Top-level query (outer tag 3) — no HFC wrapper.
    ChainPoint {
        slot: u64,
        hash: Vec<u8>,
    },
    /// `GetCurrentPParams` (tag 3): the ledger's `PParams era`, written in the shape of the
    /// era that answers it (`EncCBOR (PParams era)` is `array(length (eraPParams @era))`).
    ProtocolParams(Box<ProtocolParamsSnapshot>, ShelleyBasedEra),
    GovState(Box<GovStateSnapshot>),
    DRepState(Vec<DRepSnapshot>),
    /// `GetCommitteeMembersState` (tag 27).
    ///
    /// Carries BOTH the live committee and the committee this epoch's
    /// ratification pass will install (`rsEnactState . ensCommitteeL`).
    /// `NextEpochChange` is defined purely as a comparison between the two, so
    /// the second element is not optional context — without it the field can
    /// only ever be `NoChangeExpected`, which is what it was hardcoded to
    /// (#1020).
    CommitteeState(CommitteeSnapshot, NextCommittee, CommitteeFilter),
    StakeAddressInfo(Vec<StakeAddressSnapshot>),
    /// `GetUTxOByAddress` / `GetUTxOWhole` / `GetUTxOByTxIn` (tags 6, 7, 15): `UTxO era`, each
    /// output written as the answering era's `TxOut`.
    UtxoByAddress(Vec<UtxoSnapshot>, ShelleyBasedEra),
    /// `GetUTxOWhole` (tag 7), already written: the byte `0x81` (the HFC wrapper of a
    /// successful `QueryIfCurrent`, an array of one) followed by the `UTxO era` map. The
    /// whole set is written entry by entry as it is read (`encoding::UtxoMapWriter`) and
    /// these bytes are the reply's only copy: `handle_query` hands them on as they are.
    /// For a handler with `in_pieces` they are only the end of the reply. In a `GetCBOR` the
    /// map is wrapped already.
    UtxoEncoded(Vec<u8>),
    StakeSnapshots(StakeSnapshotsResult),
    /// Set of pool key hashes (GetStakePools tag 16)
    StakePools(Vec<Vec<u8>>),
    PoolParams(Vec<PoolParamsSnapshot>),
    AccountState {
        treasury: u64,
        reserves: u64,
    },
    GenesisConfig(Box<GenesisConfigSnapshot>),
    /// The genesis for a client of version 24, which gets `sgExtraConfig` too.
    GenesisConfigV24(Box<GenesisConfigSnapshot>),
    /// NonMyopicMemberRewards: map from `Either Coin (Credential Staking)` -> pool rewards
    NonMyopicMemberRewards(Vec<NonMyopicRewardEntry>),
    /// Constitution: anchor + optional guardrail script hash
    Constitution {
        url: String,
        data_hash: Vec<u8>,
        script_hash: Option<Vec<u8>>,
    },
    /// Stake delegation deposits: Map<Credential, Coin> (tag 22)
    StakeDelegDeposits(Vec<StakeDelegDepositEntry>),
    /// DRep stake distribution: Map<DRep, Coin> (tag 26)
    DRepStakeDistr(Vec<DRepStakeEntry>),
    /// Filtered vote delegatees: Map<Credential, DRep> (tag 28)
    FilteredVoteDelegatees(Vec<VoteDelegateeEntry>),
    /// Era history: list of era summaries for slot/time conversions
    EraHistory(Vec<EraSummary>),
    /// QueryHardFork GetCurrentEra: encoded as raw word8 (EraIndex)
    HardForkCurrentEra(u32),
    /// `QueryAnytime GetEraStart`: `Maybe Bound`, `Nothing` for an era the ledger has
    /// not reached and whose transition is not yet known.
    EraStart(Option<EraBound>),
    /// GetCBOR (tag 9): wraps an inner query result as CBOR-in-CBOR (tag 24)
    WrappedCbor(Box<QueryResult>),
    /// DebugEpochState (tag 8): full Haskell-compatible EpochState.
    ///
    /// Haskell encodes `EpochState` as `array(4)`:
    ///   `[ChainAccountState, LedgerState, SnapShots, NonMyopic]`
    ///
    /// `LedgerState = array(2)[CertState, UTxOState]` (CertState FIRST — the
    /// Haskell encoder writes it before `UTxOState` "to improve sharing",
    /// reversed from the record's own field declaration order — #1027).
    /// `UTxOState`'s embedded `GovState` and `CertState`'s embedded
    /// `VState`/`PState` carry real data via [`GovStateSnapshot`] and the
    /// pool-params/committee/DRep/genesis-delegation fields below; every OTHER
    /// LedgerState sub-field this codebase doesn't independently track
    /// (per-credential account balances, MIR pots, VRF-hash dedup registry,
    /// future pool params) is emitted structurally-correct-but-empty.
    ///
    /// `utxosUtxo` is the one field that is empty in the REAL reply too:
    /// these two queries are tagged `QFNoTables` upstream, so it is
    /// unconditionally empty even on a live mainnet node (oracle-verified
    /// against `ouroboros-consensus-cardano`'s `Shelley/Ledger/Query.hs`).
    /// That exemption does NOT extend to the rest — `dsGenDelegs` was listed
    /// here as an "also empty upstream" field and is not: a real
    /// cardano-node at preview genesis answers with all 7 entries, which is
    /// how the gap was found. Do not add fields to this list without
    /// diffing against a live node.
    DebugEpochState {
        treasury: u64,
        reserves: u64,
        /// Mark snapshot (most recent epoch boundary)
        snap_mark: Box<SnapshotStakeData>,
        /// Set snapshot (one epoch ago)
        snap_set: Box<SnapshotStakeData>,
        /// Go snapshot (two epochs ago)
        snap_go: Box<SnapshotStakeData>,
        /// Snapshot fee (lovelace unclaimed at last epoch boundary)
        snap_fee: i128,
        /// `UTxOState.utxosGovState` — the real `ConwayGovState`, shared with
        /// `GetGovState` (tag 24) via `gov_state_snapshot()` (#1027).
        gov: Box<GovStateSnapshot>,
        /// `PState.psRetiring` — real pending pool retirements.
        retiring: Vec<(Vec<u8>, u64)>,
        /// `VState.vsDReps` — real DRep registry, same data `GetDRepState`
        /// (tag 25) answers from.
        dreps: Vec<DRepSnapshot>,
        /// `VState.vsCommitteeState` — derived from the live committee
        /// registry (see `encode_vstate_committee_state`).
        committee: Box<CommitteeSnapshot>,
        /// `DState.dsGenDelegs` — real genesis delegations (#1027).
        gen_delegs: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>,
        /// `EpochState.esNonMyopic` — real per-pool likelihoods + reward pot (#1067).
        non_myopic: Box<NonMyopicSnapshot>,
        /// Accounts, pools, VRF registry, instant stake and the `UTxOState`/`VState` scalars.
        ledger_detail: std::sync::Arc<LedgerStateDetail>,
    },
    /// DebugNewEpochState (tag 12): full Haskell-compatible NewEpochState.
    ///
    /// cncli's `snapshot` command parses this response and expects the full
    /// Haskell `NewEpochState` CBOR structure (array(7)).  The critical part
    /// it reads is `[3][2]` — the `SnapShots` containing mark/set/go data.
    ///
    /// See [`QueryResult::DebugEpochState`] for the `LedgerState` field
    /// documentation — `[3][1]` here is byte-identical in shape.
    DebugNewEpochState {
        epoch: u64,
        /// Blocks made in the previous epoch (pool_id_28B → count)
        blocks_made_prev: Vec<(Vec<u8>, u64)>,
        /// Blocks made in the current epoch (pool_id_28B → count)
        blocks_made_cur: Vec<(Vec<u8>, u64)>,
        /// Account state (treasury, reserves)
        treasury: u64,
        reserves: u64,
        /// Mark snapshot (most recent epoch boundary)
        snap_mark: Box<SnapshotStakeData>,
        /// Set snapshot (one epoch ago)
        snap_set: Box<SnapshotStakeData>,
        /// Go snapshot (two epochs ago)
        snap_go: Box<SnapshotStakeData>,
        /// Snapshot fee (lovelace unclaimed at last epoch boundary)
        snap_fee: i128,
        /// See [`QueryResult::DebugEpochState::gov`].
        gov: Box<GovStateSnapshot>,
        /// See [`QueryResult::DebugEpochState::retiring`].
        retiring: Vec<(Vec<u8>, u64)>,
        /// See [`QueryResult::DebugEpochState::dreps`].
        dreps: Vec<DRepSnapshot>,
        /// See [`QueryResult::DebugEpochState::committee`].
        committee: Box<CommitteeSnapshot>,
        /// See [`QueryResult::DebugEpochState::gen_delegs`].
        gen_delegs: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>,
        /// See [`QueryResult::DebugEpochState::non_myopic`].
        non_myopic: Box<NonMyopicSnapshot>,
        /// `NewEpochState[4]` — `nesRu` (#1071). See [`PossibleRewardUpdateSnapshot`].
        possible_reward_update: std::sync::Arc<PossibleRewardUpdateSnapshot>,
        /// See [`QueryResult::DebugEpochState::ledger_detail`].
        ledger_detail: std::sync::Arc<LedgerStateDetail>,
    },
    /// DebugChainDepState (tag 13): consensus chain-dependent state.
    ///
    /// Haskell encodes `PraosState` (the `ChainDepState` for the Praos/TPraos
    /// protocol) using `encodeVersion 0`, producing:
    ///
    /// ```text
    /// array(2) [
    ///   0,              -- version number
    ///   array(7) [
    ///     lastSlot,             -- WithOrigin SlotNo: [0] or [1, slot]
    ///     ocertCounters,        -- Map<pool_hash, Word64>
    ///     evolvingNonce,        -- Nonce: [0] neutral or [1, hash32]
    ///     candidateNonce,       -- Nonce
    ///     epochNonce,           -- Nonce
    ///     labNonce,             -- Nonce (last-applied-block nonce)
    ///     lastEpochBlockNonce,  -- Nonce (lab nonce from prior epoch)
    ///   ]
    /// ]
    /// ```
    ///
    /// This matches the released `ouroboros-consensus-protocol-0.13.0.0` which
    /// ships with cardano-node 10.6.x / 10.7.x.  The `previousEpochNonce` field
    /// was added to the unreleased main branch (commit 5598d9fb, 2025-10-29) for
    /// Peras support but is NOT present in any cardano-node release as of
    /// 2026-04-06.  Sending array(8) causes cardano-cli 10.15 to reject the
    /// response with a CBOR size mismatch.
    ///
    /// Sources:
    ///   - ouroboros-consensus-protocol 3.0.1.0 tag: Ouroboros/Consensus/Protocol/Praos.hs
    ///   - ouroboros-consensus/Ouroboros/Consensus/Util/Versioned.hs (`encodeVersion`)
    DebugChainDepState {
        /// Last applied block slot (0 = Origin)
        last_slot: u64,
        /// Whether last_slot is Origin (true) or At (false)
        last_slot_is_origin: bool,
        /// Operation certificate counters: Map<pool_hash(28B), Word64>
        ocert_counters: Vec<(Vec<u8>, u64)>,
        /// Evolving nonce (32 bytes), empty = NeutralNonce
        evolving_nonce: Vec<u8>,
        /// Candidate nonce (32 bytes), empty = NeutralNonce
        candidate_nonce: Vec<u8>,
        /// Epoch nonce (32 bytes), empty = NeutralNonce
        epoch_nonce: Vec<u8>,
        /// Previous epoch nonce — the epoch nonce the last rotation replaced
        previous_epoch_nonce: Vec<u8>,
        /// Lab nonce — derived from the VRF output of the last applied block
        lab_nonce: Vec<u8>,
        /// Last epoch block nonce — lab nonce from the last block of the prior epoch
        last_epoch_block_nonce: Vec<u8>,
        /// `praosStateLeiosAnnouncement` in Dijkstra: the last header's announcement and its
        /// issuer, if it has one. `None` before Dijkstra, whose state alone has the field.
        leios: Option<Option<EbAnnouncement>>,
    },
    // GetRewardProvenance (tag 14) has NO variant on purpose.
    //
    // It used to carry a self-invented `{epoch, total_rewards_pot, treasury_tax,
    // active_stake}` that encoded as `array(4)`, while Haskell's
    // `SL.RewardProvenance` is a 16-field `Rec` — so the reply was undecodable by
    // any real client (#993's shape). Deleting the variant makes that wrong shape
    // inexpressible rather than merely unused; `handle_reward_provenance` returns
    // an explicit error and documents what a faithful answer would require.
    /// GetRewardInfoPools (tag 18): per-pool reward info
    RewardInfoPools(RewardParamsSnapshot, Vec<PoolRewardInfo>),
    /// GetPoolState (tag 19): QueryPoolStateResult
    /// array(4) [poolParams_map, futurePoolParams_map, retiring_map, deposits_map]
    PoolState {
        /// Current pool params: Map<pool_hash, PoolParams>
        pool_params: Vec<PoolParamsSnapshot>,
        /// Future pool params (pending re-registration): Map<pool_hash, PoolParams>
        future_pool_params: Vec<PoolParamsSnapshot>,
        /// Retiring pools: Map<pool_hash, EpochNo>
        retiring: Vec<(Vec<u8>, u64)>,
        /// Pool deposits: Map<pool_hash, Coin>
        deposits: Vec<(Vec<u8>, u64)>,
    },
    /// GetPoolDistr2 (tag 36):
    /// array(2)[map{pool_hash -> array(3)[rational, lovelace, vrf_hash]}, total_active_stake]
    ///
    /// Carries `total_active_stake` separately because it is
    /// `pdTotalActiveStake` — the whole `set` snapshot's total — and must NOT
    /// be re-derived from `pools`, which may have been filtered down to a
    /// single entry by the query argument. Deriving it from the filtered list
    /// would make every filtered answer report σ = 1.
    PoolDistr2 {
        pools: Vec<PoolDistrEntry>,
        total_active_stake: u128,
    },
    /// GetStakeDistribution2 (tag 37) — `poolsByTotalStakeFraction`.
    ///
    /// Wire-identical to `PoolDistr2` but computed from DIFFERENT state with a
    /// DIFFERENT ratio, so it gets its own variant: sharing one is how #964
    /// happened. Here the ratio is the pool's share of total CIRCULATION
    /// (`maxLovelaceSupply - reserves`, #905) over the LIVE `currentSnapshot`;
    /// `PoolDistr2` is the share of the frozen `set` snapshot's own
    /// `ssTotalActiveStake`.
    StakeDistribution2 {
        pools: Vec<StakePoolSnapshot>,
        total_active_stake: u128,
    },
    /// GetMaxMajorProtocolVersion (tag 38): plain integer
    MaxMajorProtocolVersion(u32),
    /// GetLedgerPeerSnapshot (tag 34): `LedgerBigPeerSnapshotV23` or
    /// `LedgerAllPeerSnapshotV23`, by the kind of `pools`.
    LedgerPeerSnapshot {
        /// The tip of the ledger state that the pools are from.
        point: dugite_primitives::block::Point,
        network_magic: u32,
        pools: LedgerPeerSnapshotPools,
    },
    /// QueryStakePoolDefaultVote (tag 35): single pool default vote
    /// Haskell returns a bare word8: 0=DefaultNo, 1=DefaultAbstain, 2=DefaultNoConfidence
    StakePoolDefaultVote(u8),
    /// GetSPOStakeDistr (tag 30): Map<pool_hash, Coin>
    /// SPO voting power per pool (lovelace), NOT IndividualPoolStake format
    SPOStakeDistr(Vec<(Vec<u8>, u64)>),
    /// GetProposals (tag 31): returns Seq of GovActionState
    Proposals(Vec<ProposalSnapshot>),
    /// GetRatifyState (tag 32): ratification state
    /// Haskell: array(4) [EnactState(array(7)), enacted_seq, expired_set, delayed_bool]
    /// Carries the full GovStateSnapshot so the encoder can build the EnactState
    /// field (committee, constitution, pparams, treasury, prev gov action IDs).
    RatifyState {
        /// Full governance state for EnactState encoding
        gov: Box<GovStateSnapshot>,
        /// Enacted GovActionStates (recently ratified)
        enacted: Vec<(ProposalSnapshot, GovActionId)>,
        /// Expired GovActionIds
        expired: Vec<GovActionId>,
        /// Whether ratification is delayed (a "delaying action" was ratified)
        delayed: bool,
    },
    /// GetFuturePParams (tag 33).
    ///
    /// Oracle-verified (ouroboros-consensus-cardano
    /// `Ouroboros/Consensus/Shelley/Ledger/Query.hs`): the GADT constructor is
    /// `GetFuturePParams :: BlockQuery .. (Maybe (PParams era))` — a BARE
    /// `Maybe`, encoded with the generic `EncCBOR (Maybe a)` instance
    /// (`array(0)` for `Nothing`, `array(1)[pp]` for `Just pp`). This is a
    /// DIFFERENT shape from the 3-way `FuturePParams` sum
    /// (`NoPParamsUpdate`/`DefinitePParamsUpdate`/`PotentialPParamsUpdate`)
    /// embedded in `GetGovState` (tag 24, field [5]) — do not reuse that
    /// encoder here.
    ///
    /// The ledger-side collapse (`queryFuturePParams`,
    /// `cardano-ledger-api/.../State/Query.hs`) is:
    /// ```text
    /// NoPParamsUpdate          -> Nothing
    /// DefinitePParamsUpdate pp -> Just pp
    /// PotentialPParamsUpdate m -> m   -- passes the inner Maybe through as-is
    /// ```
    /// Before this fix the handler was hardcoded to always answer `Nothing`
    /// regardless of state — undetected by the `future-pparams` cli-parity
    /// check because every recorded devnet sample happened to be genuinely
    /// empty (two implementations agreeing that nothing is pending is not
    /// evidence; see the #977/#992 postmortems for the same trap on the
    /// embedded copy of this field).
    FuturePParamsResult(Option<Box<ProtocolParamsSnapshot>>),
    /// GetStakePoolState (tag 40).
    StakePoolState {
        pools: Vec<QueriedStakePoolState>,
        with_delegators: bool,
    },
    /// GetLeiosCommittee (tag 41): the committee of this epoch, and of the next.
    LeiosCommittee {
        current: Vec<LeiosSeat>,
        future: Vec<LeiosSeat>,
    },
    /// GetDRepDelegations (tag 39, V23+): Map<DRep, Set<Credential Staking>>.
    ///
    /// The N2C request is a `Set<DRep>` (the DReps the client wants to look up);
    /// the response groups, for each requested DRep, the set of stake credentials
    /// that currently delegate their vote to it.  This is the OPPOSITE
    /// orientation of `FilteredVoteDelegatees` (tag 28), per Haskell
    /// `ouroboros-consensus-cardano` `Shelley/Ledger/Query.hs`.
    DRepDelegations(Vec<DRepDelegationGroup>),
    /// `QueryIfCurrent` for an era other than the ledger's current one: the
    /// `Left (MismatchEraInfo ..)` branch of the HFC `Either`
    /// (`HardForkQueryResult`, ouroboros-consensus release-5.4.0.1
    /// `HardFork/Combinator/Ledger/Query.hs` `interpretQueryIfCurrent`).
    ///
    /// Both fields are HFC era indices (Byron 0 .. Dijkstra 7). The wire form is
    /// `array(2) [[query_era, name], [ledger_era, name]]` with NO `array(1)`
    /// success wrapper (`encodeEitherMismatch`).
    EraMismatch {
        /// The era the client named in its `QueryIfCurrent`.
        query_era: u32,
        /// The era the ledger is actually in.
        ledger_era: u32,
    },
    Error(String),
}

/// `RewardParams`, the first half of the `GetRewardInfoPools` (tag 18) reply
/// (cardano-ledger 95b369053fd3 `Shelley/API/Wallet.hs` L298-308, `EncCBOR` L406-413).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RewardParamsSnapshot {
    /// `nOpt`: the desired number of stake pools (`Word16`).
    pub n_opt: u16,
    /// `a0`: the pledge influence, as `(numerator, denominator)`.
    pub a0: (u64, u64),
    /// `rPot`: `rewardPotNM`, the reward pot of the current epoch.
    pub r_pot: u64,
    /// `totalStake`: `maxLovelaceSupply - reserves` (`getTotalStake`).
    pub total_stake: u64,
}

/// Per-pool `RewardInfoPool` for GetRewardInfoPools (tag 18): the six fields of
/// cardano-ledger 95b369053fd3 `Shelley/API/Wallet.hs` L271-287, `EncCBOR` L424-433.
#[derive(Debug, Clone)]
pub struct PoolRewardInfo {
    pub pool_id: Vec<u8>,
    /// `stake`: the absolute stake delegated to the pool in the current snapshot.
    pub stake: u64,
    /// `ownerPledge`: the pool's pledge.
    pub owner_pledge: u64,
    /// `ownerStake`: the stake of the pool's owners that delegate to it.
    pub owner_stake: u64,
    /// `cost`: the pool's fixed cost.
    pub cost: u64,
    /// `margin` as `(numerator, denominator)`.
    pub margin: (u64, u64),
    /// `performanceEstimate`: `percentile'` of the pool's likelihood history, a `Double`.
    pub performance: f64,
}

/// Summary of a single Cardano era for GetEraHistory responses
#[derive(Debug, Clone)]
pub struct EraSummary {
    /// Start slot number
    pub start_slot: u64,
    /// Start epoch number
    pub start_epoch: u64,
    /// Start time in picoseconds relative to system start.
    /// Uses u128 because mainnet Byron end time (~9e19 pico) exceeds u64::MAX.
    pub start_time_pico: u128,
    /// `boundNextPerasRound` of the start bound.
    pub start_next_peras_round: u64,
    /// `eraPerasRoundLength`: `Some` only for an era with Peras enabled (Dijkstra, 90 slots),
    /// which makes the `EraParams` a 5-element list.
    pub peras_round_length: Option<u64>,
    /// End bound (None = current/unbounded era)
    pub end: Option<EraBound>,
    /// Epoch length in slots
    pub epoch_size: u64,
    /// Slot length in milliseconds
    pub slot_length_ms: u64,
    /// Safe zone (number of slots past era end where predictions are still valid)
    pub safe_zone: u64,
    /// Genesis window (security parameter k * 2, typically 36000 for mainnet)
    pub genesis_window: u64,
}

/// Era boundary
#[derive(Debug, Clone)]
pub struct EraBound {
    pub slot: u64,
    pub epoch: u64,
    /// Picoseconds from system start (u128 to avoid overflow for mainnet Byron).
    pub time_pico: u128,
    /// `boundNextPerasRound`: 0 until an era with a Peras round length has run.
    pub next_peras_round: u64,
}

/// Stake snapshot result (mark/set/go)
#[derive(Debug, Clone, Default)]
pub struct StakeSnapshotsResult {
    pub pools: Vec<PoolStakeSnapshotEntry>,
    pub total_mark_stake: u128,
    pub total_set_stake: u128,
    pub total_go_stake: u128,
}

/// Per-pool stake across mark/set/go snapshots
#[derive(Debug, Clone)]
pub struct PoolStakeSnapshotEntry {
    pub pool_id: Vec<u8>,
    pub mark_stake: u64,
    pub set_stake: u64,
    pub go_stake: u64,
}

/// Full per-credential stake snapshot for a single mark/set/go epoch snapshot.
///
/// This is the data cncli's `snapshot` command needs via `DebugNewEpochState` (tag 12).
/// It carries the three sub-maps that Haskell encodes inside `SnapShot`:
///   - `stake_map`       — credential(29B) → lovelace
///   - `delegation_map`  — credential(29B) → pool_id(28B)
///   - `pool_params_map` — pool_id(28B)    → pool registration params
///
/// There is deliberately NO delegation map. `SnapShot` upstream is `array(2)`
/// (stake, poolParams); the per-credential delegation map moved into `Accounts`.
/// dugite used to carry one here and encode it as a third element, which made
/// `query ledger-state` undecodable in its entirety — see `encode_snap_shot`.
#[derive(Debug, Clone, Default)]
pub struct SnapshotStakeData {
    /// The epoch at the beginning of which the snapshot was taken, which the reply has for the
    /// mark (`msEpochNo`). 0 without a snapshot, as in Haskell's `emptySnapShots`.
    pub epoch: u64,
    /// One `activeStake` entry per delegated credential:
    /// (credential_type_byte, credential_hash_28B, stake_lovelace, delegated_pool_id_28B)
    ///
    /// credential_type_byte: 0x00=KeyHash, 0x01=ScriptHash.
    ///
    /// The delegated pool travels WITH the stake because upstream merged the two:
    /// an entry is `[swdStake, swdDelegation]`, not a stake map plus a separate
    /// delegation map. See `encode_snap_shot`.
    pub stake_entries: Vec<(u8, [u8; 28], u64, [u8; 28])>,
    /// One `stakePoolsSnapShot` entry per pool in the snapshot.
    pub pool_entries: Vec<PoolSnapshotEntry>,
    pub leios: LeiosSnapshotPart,
}

/// `EpochState.esNonMyopic` — the fourth field of `EpochState` (#1067).
///
/// ```haskell
/// data NonMyopic = NonMyopic
///   { likelihoodsNM :: !(VMap.VMap VMap.VB VMap.VB (KeyHash StakePool) Likelihood)
///   , rewardPotNM :: !Coin }
/// ```
///
/// Both fields were hardcoded (`array(2) [map(0), 0]`) until #1067. An empty
/// `likelihoodsNM` is CORRECT until the go snapshot first carries pools — around
/// epoch 3 on a fresh chain, and cardano-node itself reports `{}` before that —
/// but `rewardPotNM` is non-zero from the very first RUPD, so the zero was
/// unconditionally wrong and live-visible.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NonMyopicSnapshot {
    /// `likelihoodsNM`: (pool_id 28B, 100 `LogWeight`s).
    ///
    /// Held **sorted by pool id**. Upstream's `VMap` is key-ordered and its
    /// CBOR map follows that order, so an unsorted vector here would encode a
    /// map cardano-node never emits — and, because the source is a `HashMap`,
    /// would differ between two runs of the same node on the same state.
    pub likelihoods: Vec<(Vec<u8>, Vec<f32>)>,
    /// `rewardPotNM` in lovelace: `_R = rPot - deltaT1`, the pot AFTER the
    /// treasury cut.
    pub reward_pot: u64,
}

/// `NewEpochState[4]` — `nesRu :: StrictMaybe PulsingRewUpdate` (#1071).
///
/// ```haskell
/// data PulsingRewUpdate = Pulsing !RewardSnapShot !Pulser | Complete !RewardUpdate
/// encCBOR (Pulsing s p) = encode (Sum Pulsing 0 !> To s !> To p)
/// encCBOR (Complete r)  = encode (Sum Complete 1 !> To r)
/// ```
///
/// `SNothing` -> `array(0)`; `SJust (Complete r)` -> `array(1)[array(2)[1, r]]`,
/// pinned against `tests/fixtures/nesru/complete-nonzero.hex`.
///
/// `SJust (Pulsing s p)` -> `array(1)[array(3)[0, RewardSnapShot(8), Pulser(4)]]`, pinned
/// against `tests/fixtures/nesru/pulsing.hex`. It is built from the ledger's own pulser
/// (`dugite_ledger::pulsing_wire_view`), whose every term is frozen at the mark.
///
/// `SNothing` is also what is reported when the node cannot say what cardano-node holds:
/// a pulser rebuilt after a restart or a rollback inside the window (the fold's position
/// is then not cardano-node's), a snapshot restored from before the account set was kept
/// above protocol version 6, or a pool the `go` snapshot does not carry. Emitting a
/// guessed `Pulsing` there would be a confident wrong answer where `SNothing` is an honest
/// one.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum PossibleRewardUpdateSnapshot {
    /// `SNothing` — no pulser for the epoch in progress, or one this node cannot
    /// report faithfully (see the type doc).
    #[default]
    SNothing,
    /// `SJust (Complete ru)` — the completed `RewardUpdate`.
    Complete(Box<CompletedRewardUpdateSnapshot>),
    /// `SJust (Pulsing snap pulser)` — the pulser as it stands mid-fold.
    Pulsing(Box<PulsingRewardUpdateSnapshot>),
}

/// One pool of `fvPoolRewardInfo` (cardano-ledger 95b369053fd3,
/// `Shelley/Rewards.hs` L242-269): `array(5)[poolRelativeStake, poolPot, poolPs,
/// poolBlocks, poolLeaderReward]`.
#[derive(Debug, Clone, PartialEq)]
pub struct PulsingPoolRewardInfo {
    pub pool_id: Vec<u8>,
    /// `poolRelativeStake`, in lowest terms; the numerator is signed because
    /// `totalStake` is.
    pub relative_stake: (i64, i64),
    /// `poolPot` — a `Coin`.
    pub pot: i64,
    /// `poolPs` — the pool's `StakePoolSnapShot` in the `go` snapshot.
    pub pool_ps: PoolSnapshotEntry,
    /// `poolBlocks`.
    pub blocks: u64,
    /// `LeaderOnlyReward`'s amount; its pool is `pool_id`.
    pub leader_amount: i64,
}

/// The `Pulsing` arm of `nesRu`:
/// `array(3)[0, RewardSnapShot, Pulser]` — one element more than `Complete`'s
/// `array(2)`.
///
/// ```haskell
/// RewardSnapShot = array(8)[rewFees, rewProtocolVersion, rewNonMyopic, rewDeltaR1,
///                           rewR, rewDeltaT1, rewLikelihoods, rewLeaders]
/// Pulser         = array(4)[pulseSize, FreeVars, balance, RewardAns]
/// FreeVars       = array(4)[fvAddrsRew, fvTotalStake, fvProtVer, fvPoolRewardInfo]
/// RewardAns      = array(2)[accumRewardAns, recentRewardAns]
/// ```
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PulsingRewardUpdateSnapshot {
    pub fees: i128,
    pub rew_prot_ver: (u64, u64),
    /// `rewNonMyopic` — `esNonMyopic` as it stood when the pulser started.
    pub rew_non_myopic: NonMyopicSnapshot,
    pub delta_r1: u64,
    pub r: u64,
    pub delta_t1: u64,
    /// `rewLikelihoods`: `(pool_id, log-weights)`.
    pub likelihoods: Vec<(Vec<u8>, Vec<f32>)>,
    /// `rewLeaders`, keyed like [`CompletedRewardUpdateSnapshot::rs`].
    pub leaders: Vec<(Vec<u8>, Vec<RewardWireEntry>)>,
    pub pulse_size: u64,
    /// `fvAddrsRew`: `(credential_type, credential_hash)`.
    pub addrs_rew: Vec<(u8, [u8; 28])>,
    /// `fvTotalStake` — a `Coin`.
    pub total_stake: i64,
    pub fv_prot_ver: (u64, u64),
    /// `fvMinPoolCost`.
    pub min_pool_cost: u64,
    /// `fvMinPoolMargin`, 0 before Dijkstra.
    pub min_pool_margin: (u64, u64),
    pub pool_reward_info: Vec<PulsingPoolRewardInfo>,
    /// `balance`: `(credential_type, credential_hash, stake, pool_id)`.
    pub balance: Vec<(u8, Vec<u8>, u64, Vec<u8>)>,
    /// `accumRewardAns`: one member `Reward` per credential (typed hash key).
    pub accum: Vec<(Vec<u8>, RewardWireEntry)>,
    /// `recentRewardAns`: the last pulse's `Set Reward` per credential.
    pub recent: Vec<(Vec<u8>, Vec<RewardWireEntry>)>,
}

/// Haskell `RewardUpdate` — the payload of `PossibleRewardUpdateSnapshot::Complete`.
///
/// ```haskell
/// data RewardUpdate = RewardUpdate
///   { deltaT :: !DeltaCoin, deltaR :: !DeltaCoin
///   , rs :: !(Map (Credential 'Staking) (Set Reward))
///   , deltaF :: !DeltaCoin, nonMyopic :: !NonMyopic }
/// ```
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompletedRewardUpdateSnapshot {
    /// `deltaT` — treasury increase (tau cut + undistributed).
    pub delta_treasury: u64,
    /// `deltaR` AS SENT ON THE WIRE. Haskell's in-memory `deltaR` is
    /// `invert deltaR1 <> deltaR2` (negative when reserves are debited), but
    /// `EncCBOR RewardUpdate` writes `encCBOR (invert dr)`, so the wire value
    /// is positive when reserves are DEBITED. That is dugite's own
    /// `PendingRewardUpdate` sign convention (#796), so the value is stored
    /// unchanged and the encoder writes it as is.
    pub delta_reserves: i128,
    /// `deltaF` AS SENT ON THE WIRE. Haskell's in-memory `deltaF` is
    /// `invert (toDeltaCoin feesSS)` (negative), but `EncCBOR RewardUpdate`
    /// writes `encCBOR (invert df)`, so the wire value is `+feesSS`. Build it
    /// with [`CompletedRewardUpdateSnapshot::wire_delta_fee`].
    pub delta_fee: i128,
    /// `rs` — the UNAGGREGATED per-source reward entries, one `Vec` per
    /// credential (Haskell's `Set Reward`).
    ///
    /// The key is a 32-byte TYPED hash (`Credential::to_typed_hash32()`'s
    /// convention): bytes `0..28` are the credential's raw hash and byte
    /// `28` is `0` for a `KeyHashObj`/`VerificationKey` credential or `1`
    /// for a `ScriptHashObj`/`Script` credential — the SAME 0/1 meaning as
    /// the wire's own `credential = [0, addr_keyhash // 1, scripthash]`
    /// discriminator, so the encoder needs no inversion to build the
    /// `array(2)[disc, hash28]` shape a real cardano-node 11.0.1 capture
    /// produces (`tests/fixtures/nesru/complete-nonzero.hex`) — dugite
    /// previously emitted a bare `bstr(32)` here, which is self-undecodable
    /// (cardano-cli expects a 2-element array).
    ///
    /// Sorted outer-to-inner: the outer `Vec` by credential using Haskell's
    /// derived `Ord Credential` — `ScriptHashObj` sorts BEFORE `KeyHashObj`
    /// (the OPPOSITE of the numeric wire discriminator, since `ScriptHashObj`
    /// is the type's first data constructor; see
    /// `dugite_primitives::credentials::Credential::cmp_ledger`, which
    /// implements exactly this rule for an unrelated call site and is the
    /// oracle-verified source of truth here too), then ascending on the raw
    /// 28-byte hash within a discriminator. Within a credential, entries sort
    /// by `(is_member, pool_id)` — the same `Ord` that decides
    /// `Set.deleteFindMin` at pv<=2 (see `RewardEntry::ord_key`).
    pub rs: Vec<(Vec<u8>, Vec<RewardWireEntry>)>,
    /// `nonMyopic` — the SAME shape `EpochState.esNonMyopic` uses.
    pub non_myopic: NonMyopicSnapshot,
}

impl CompletedRewardUpdateSnapshot {
    /// The wire `deltaF` for a frozen fee pot: Haskell's in-memory
    /// `deltaF = invert (toDeltaCoin feesSS)` passed through
    /// `EncCBOR RewardUpdate`'s `invert df`, i.e. `+feesSS`.
    pub fn wire_delta_fee(fees_ss: i128) -> i128 {
        fees_ss
    }
}

/// One element of `rs`'s `Set Reward` — Haskell `Reward`:
/// `array(3)[rewardType (0=Member,1=Leader), rewardPool (28B), rewardAmount]`.
#[derive(Debug, Clone, PartialEq)]
pub struct RewardWireEntry {
    pub is_member: bool,
    pub pool_id: Vec<u8>,
    /// `rewardAmount` — a `Coin` (an `Integer`), so signed: a leader reward is
    /// negative when reserves exceed the max supply. Encoded as CBOR
    /// major 0 for `>= 0` (byte-identical to the former `u64`) and major 1
    /// otherwise.
    pub amount: i64,
}

/// One `stakePoolsSnapShot` entry — the per-pool aggregate a snapshot carries.
///
/// This is NOT `PoolParams`. Upstream's snapshot stores a pre-aggregated record that
/// combines the pool's registration with its snapshot-time stake, and dugite emitted
/// `PoolParams` here instead, which is what made `query ledger-state` undecodable.
///
/// Field order and types were established by proxying the running cardano-node's own
/// N2C socket and matching each CBOR position against the field NAMES in the JSON
/// cardano-cli renders from the same reply — see `encode_snap_shot` for the table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PoolSnapshotEntry {
    /// Pool id (28B) — the map key.
    pub pool_id: Vec<u8>,
    /// `stake` — the pool's absolute delegated stake in this snapshot.
    pub stake: u64,
    /// `stakeRatio` numerator / denominator, in LOWEST TERMS.
    ///
    /// Haskell `Rational` is always normalised, so `pool_stake / total_active_stake`
    /// must be reduced by their gcd: a live pool at 60% of 27001412116144820 encodes
    /// as 4050148044961077/6750353029036205, not as the unreduced pair.
    pub ratio_num: u64,
    pub ratio_den: u128,
    /// `selfDelegatedOwners` — pool owners that delegate to this very pool.
    pub self_delegated_owners: Vec<Vec<u8>>,
    /// `selfDelegatedOwnersStake` — their combined stake.
    pub self_delegated_owners_stake: u64,
    /// `vrf` (32B).
    pub vrf_keyhash: Vec<u8>,
    /// `pledge`.
    pub pledge: u64,
    /// `cost`.
    pub cost: u64,
    /// `margin` numerator / denominator, in LOWEST TERMS (a 0 margin is `0/1`).
    pub margin_num: u64,
    pub margin_den: u64,
    /// `numDelegators` — how many credentials delegate to this pool.
    pub num_delegators: u64,
    /// `accountId`: whether the reward account's credential is a script hash.
    pub account_is_script: bool,
    /// `accountId`: the reward account's credential hash (28B).
    pub account_hash28: Vec<u8>,
    /// `spssBlsKey`.
    pub bls_key: Option<RegisteredBlsKey>,
}

/// Pool relay snapshot for CBOR encoding
#[derive(Debug, Clone)]
pub enum RelaySnapshot {
    SingleHostAddr {
        port: Option<u16>,
        ipv4: Option<[u8; 4]>,
        ipv6: Option<[u8; 16]>,
    },
    SingleHostName {
        port: Option<u16>,
        dns_name: String,
    },
    MultiHostName {
        dns_name: String,
    },
}

/// Pool parameters snapshot
#[derive(Debug, Clone, Default)]
pub struct PoolParamsSnapshot {
    pub pool_id: Vec<u8>,
    pub vrf_keyhash: Vec<u8>,
    pub pledge: u64,
    pub cost: u64,
    pub margin_num: u64,
    pub margin_den: u64,
    pub reward_account: Vec<u8>,
    pub owners: Vec<Vec<u8>>,
    pub relays: Vec<RelaySnapshot>,
    pub metadata_url: Option<String>,
    pub metadata_hash: Option<Vec<u8>>,
    pub bls_key: Option<RegisteredBlsKey>,
}

/// A Shelley-based ledger era: the era whose types a `QueryIfCurrent` reply is written in.
///
/// Every `BlockQuery` result is encoded by the era that answers it
/// (ouroboros-consensus release-5.4.0.1 `Shelley/Ledger/Query.hs` L898-935,
/// `encodeShelleyResult`: `GetCurrentPParams -> toCBOR`, `GetUTxOByAddress{} -> toCBOR`, ...,
/// and `toCBOR = toEraCBOR @era`). Byron answers no Shelley query, so it has no variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShelleyBasedEra {
    Shelley,
    Allegra,
    Mary,
    Alonzo,
    Babbage,
    Conway,
    Dijkstra,
}

impl ShelleyBasedEra {
    /// The era named by an HFC era index; `None` for Byron (0) and unknown indices.
    pub fn from_hfc_index(index: u32) -> Option<Self> {
        Some(match index {
            1 => Self::Shelley,
            2 => Self::Allegra,
            3 => Self::Mary,
            4 => Self::Alonzo,
            5 => Self::Babbage,
            6 => Self::Conway,
            7 => Self::Dijkstra,
            _ => return None,
        })
    }

    /// The era's lowest protocol version, `eraProtVerLow`. `fromEraCBOR @era` decodes at it,
    /// whatever version the ledger is at (cardano-ledger 8af7a3a915 `Cardano/Ledger/Core/Era.hs`
    /// L241-260).
    pub fn lowest_protocol_version(self) -> u8 {
        match self {
            Self::Shelley => 2,
            Self::Allegra => 3,
            Self::Mary => 4,
            Self::Alonzo => 5,
            Self::Babbage => 7,
            Self::Conway => 9,
            Self::Dijkstra => 12,
        }
    }
}

/// Protocol parameters snapshot for CBOR encoding in N2C queries
#[derive(Debug, Clone)]
pub struct ProtocolParamsSnapshot {
    pub min_fee_a: u64,
    pub min_fee_b: u64,
    pub max_block_body_size: u64,
    pub max_tx_size: u64,
    pub max_block_header_size: u64,
    pub key_deposit: u64,
    pub pool_deposit: u64,
    pub e_max: u64,
    pub n_opt: u64,
    pub a0_num: u64,
    pub a0_den: u64,
    pub rho_num: u64,
    pub rho_den: u64,
    pub tau_num: u64,
    pub tau_den: u64,
    pub min_pool_cost: u64,
    pub ada_per_utxo_byte: u64,
    pub cost_models_v1: Option<Vec<i64>>,
    pub cost_models_v2: Option<Vec<i64>>,
    pub cost_models_v3: Option<Vec<i64>>,
    /// PlutusV4 cost model (Dijkstra, map key 3).
    pub cost_models_v4: Option<Vec<i64>>,
    /// #770: unknown-language cost models (keys ≥ 4), preserved so the
    /// `GetCurrentPParams` reply routes the full `flattenCostModels` map like
    /// Haskell `EncCBOR CostModels`. Ascending Word8 key order via `BTreeMap`.
    pub cost_models_unknown: std::collections::BTreeMap<u8, Vec<i64>>,
    pub execution_costs_mem_num: u64,
    pub execution_costs_mem_den: u64,
    pub execution_costs_step_num: u64,
    pub execution_costs_step_den: u64,
    pub max_tx_ex_mem: u64,
    pub max_tx_ex_steps: u64,
    pub max_block_ex_mem: u64,
    pub max_block_ex_steps: u64,
    pub max_val_size: u64,
    pub collateral_percentage: u64,
    pub max_collateral_inputs: u64,
    pub protocol_version_major: u64,
    pub protocol_version_minor: u64,
    // Conway minFeeRefScriptCostPerByte is a NonNegativeInterval (rational),
    // stored as num/den like a0/rho/tau above.
    pub min_fee_ref_script_cost_per_byte_num: u64,
    pub min_fee_ref_script_cost_per_byte_den: u64,
    // Conway governance
    pub drep_deposit: u64,
    pub drep_activity: u64,
    pub gov_action_deposit: u64,
    pub gov_action_lifetime: u64,
    pub committee_min_size: u64,
    pub committee_max_term_length: u64,
    pub dvt_pp_network_group_num: u64,
    pub dvt_pp_network_group_den: u64,
    pub dvt_pp_economic_group_num: u64,
    pub dvt_pp_economic_group_den: u64,
    pub dvt_pp_technical_group_num: u64,
    pub dvt_pp_technical_group_den: u64,
    pub dvt_pp_gov_group_num: u64,
    pub dvt_pp_gov_group_den: u64,
    pub dvt_hard_fork_num: u64,
    pub dvt_hard_fork_den: u64,
    pub dvt_no_confidence_num: u64,
    pub dvt_no_confidence_den: u64,
    pub dvt_committee_normal_num: u64,
    pub dvt_committee_normal_den: u64,
    pub dvt_committee_no_confidence_num: u64,
    pub dvt_committee_no_confidence_den: u64,
    pub dvt_constitution_num: u64,
    pub dvt_constitution_den: u64,
    pub dvt_treasury_withdrawal_num: u64,
    pub dvt_treasury_withdrawal_den: u64,
    pub pvt_motion_no_confidence_num: u64,
    pub pvt_motion_no_confidence_den: u64,
    pub pvt_committee_normal_num: u64,
    pub pvt_committee_normal_den: u64,
    pub pvt_committee_no_confidence_num: u64,
    pub pvt_committee_no_confidence_den: u64,
    pub pvt_hard_fork_num: u64,
    pub pvt_hard_fork_den: u64,
    pub pvt_pp_security_group_num: u64,
    pub pvt_pp_security_group_den: u64,
    // Pre-Babbage parameters, written only by the eras that have them.
    /// `ppD` (decentralization, a `UnitInterval`): Shelley through Alonzo.
    pub d_num: u64,
    pub d_den: u64,
    /// `ppExtraEntropy` (a `Nonce`): Shelley through Alonzo. `None` is `NeutralNonce`,
    /// `Some(h)` is `Nonce h`.
    pub extra_entropy: Option<Vec<u8>>,
    /// `ppMinUTxOValue` (`Coin`): Shelley, Allegra and Mary.
    pub min_utxo_value: u64,
    /// `ppCoinsPerUTxOWord` (`CoinPerWord`): Alonzo only.
    pub coins_per_utxo_word: u64,
    /// The parameters of a Dijkstra ledger that Conway does not have.
    pub dijkstra: Option<dugite_primitives::dijkstra_params::DijkstraPParams>,
}

impl Default for ProtocolParamsSnapshot {
    fn default() -> Self {
        ProtocolParamsSnapshot {
            min_fee_a: 44,
            min_fee_b: 155381,
            max_block_body_size: 90112,
            max_tx_size: 16384,
            max_block_header_size: 1100,
            key_deposit: 2_000_000,
            pool_deposit: 500_000_000,
            e_max: 18,
            n_opt: 500,
            a0_num: 3,
            a0_den: 10,
            rho_num: 3,
            rho_den: 1000,
            tau_num: 2,
            tau_den: 10,
            min_pool_cost: 170_000_000,
            ada_per_utxo_byte: 4310,
            cost_models_v1: None,
            cost_models_v2: None,
            cost_models_v3: None,
            cost_models_v4: None,
            cost_models_unknown: std::collections::BTreeMap::new(),
            execution_costs_mem_num: 577,
            execution_costs_mem_den: 10000,
            execution_costs_step_num: 721,
            execution_costs_step_den: 10000000,
            max_tx_ex_mem: 14_000_000,
            max_tx_ex_steps: 10_000_000_000,
            max_block_ex_mem: 62_000_000,
            max_block_ex_steps: 40_000_000_000,
            max_val_size: 5000,
            collateral_percentage: 150,
            max_collateral_inputs: 3,
            protocol_version_major: 9,
            protocol_version_minor: 0,
            min_fee_ref_script_cost_per_byte_num: 15,
            min_fee_ref_script_cost_per_byte_den: 1,
            drep_deposit: 500_000_000,
            drep_activity: 20,
            gov_action_deposit: 100_000_000_000,
            gov_action_lifetime: 6,
            committee_min_size: 7,
            committee_max_term_length: 146,
            dvt_pp_network_group_num: 67,
            dvt_pp_network_group_den: 100,
            dvt_pp_economic_group_num: 67,
            dvt_pp_economic_group_den: 100,
            dvt_pp_technical_group_num: 67,
            dvt_pp_technical_group_den: 100,
            dvt_pp_gov_group_num: 67,
            dvt_pp_gov_group_den: 100,
            dvt_hard_fork_num: 60,
            dvt_hard_fork_den: 100,
            dvt_no_confidence_num: 67,
            dvt_no_confidence_den: 100,
            dvt_committee_normal_num: 67,
            dvt_committee_normal_den: 100,
            dvt_committee_no_confidence_num: 60,
            dvt_committee_no_confidence_den: 100,
            dvt_constitution_num: 75,
            dvt_constitution_den: 100,
            dvt_treasury_withdrawal_num: 67,
            dvt_treasury_withdrawal_den: 100,
            pvt_motion_no_confidence_num: 51,
            pvt_motion_no_confidence_den: 100,
            pvt_committee_normal_num: 51,
            pvt_committee_normal_den: 100,
            pvt_committee_no_confidence_num: 51,
            pvt_committee_no_confidence_den: 100,
            pvt_hard_fork_num: 51,
            pvt_hard_fork_den: 100,
            pvt_pp_security_group_num: 51,
            pvt_pp_security_group_den: 100,
            d_num: 0,
            d_den: 1,
            extra_entropy: None,
            min_utxo_value: 1_000_000,
            coins_per_utxo_word: 34_482,
            dijkstra: None,
        }
    }
}

/// `Either Coin (Credential Staking)`, the key of a `GetNonMyopicMemberRewards` request and
/// reply (ouroboros-consensus release-5.4.0.1 `Shelley/Ledger/Query.hs` L110-117): a
/// hypothetical stake (`Left`) or a registered stake credential (`Right`).
///
/// The derived order is `Either`'s: every `Coin` before every credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NonMyopicKey {
    /// `Left coin`: a hypothetical delegator stake, in lovelace.
    Coin(u64),
    /// `Right credential`: `(discriminator, hash28)`, 0 = key hash, 1 = script hash.
    Credential(u8, Vec<u8>),
}

/// Entry for NonMyopicMemberRewards query result
#[derive(Debug, Clone)]
pub struct NonMyopicRewardEntry {
    /// The requested key: `Either Coin (Credential Staking)`.
    pub key: NonMyopicKey,
    /// Pool ID -> estimated reward for this stake amount
    pub pool_rewards: Vec<(Vec<u8>, u64)>,
}

/// Stake delegation deposit entry for GetStakeDelegDeposits (tag 22)
#[derive(Debug, Clone)]
pub struct StakeDelegDepositEntry {
    /// Stake credential hash (28 bytes)
    pub credential_hash: [u8; 28],
    /// Credential type: 0=KeyHash, 1=ScriptHash
    pub credential_type: u8,
    /// Deposit amount in lovelace
    pub deposit: u64,
}

/// One registered stake credential, as `DState.dsAccounts` carries it.
///
/// `ConwayAccountState` (cardano-ledger `Conway/State/Account.hs`): balance,
/// deposit, optional stake-pool delegation, optional DRep delegation.
#[derive(Debug, Clone)]
pub struct LedgerAccountEntry {
    /// Credential type: 0 = KeyHashObj, 1 = ScriptHashObj.
    pub credential_type: u8,
    pub credential_hash: [u8; 28],
    /// `casBalance` — the reward account balance.
    pub balance: u64,
    /// `casDeposit` — the deposit paid at registration.
    pub deposit: u64,
    /// `casStakePoolDelegation` — 28-byte pool key hash.
    pub pool: Option<[u8; 28]>,
    /// `casDRepDelegation` — `(drep_type, hash)`: 0 key, 1 script, 2 abstain, 3 no confidence.
    pub drep: Option<(u8, Option<[u8; 28]>)>,
}

/// One registered pool, as `PState.psStakePools` carries it (`StakePoolState`).
#[derive(Debug, Clone)]
pub struct LedgerStakePoolState {
    pub params: PoolParamsSnapshot,
    /// `spsDeposit` — the deposit paid at registration.
    pub deposit: u64,
    /// `spsDelegators` — `(credential_type, credential_hash)` of every account
    /// delegating to this pool.
    pub delegators: Vec<(u8, [u8; 28])>,
}

/// One pool of `GetStakePoolState`'s reply (`QueryResultStakePoolState`).
#[derive(Debug, Clone)]
pub struct QueriedStakePoolState {
    pub pool: LedgerStakePoolState,
    /// The epoch at the beginning of which the pool retires.
    pub retiring: Option<u64>,
    /// The parameters that apply from the next epoch on.
    pub future_params: Option<PoolParamsSnapshot>,
}

/// The parts of `LedgerState` that `DebugEpochState`/`DebugNewEpochState`
/// report and no other query needs: per-credential accounts, per-pool state,
/// the VRF registry, the instant-stake index and the `UTxOState`/`VState`
/// scalars. Shared behind an `Arc` because it is as large as the account set.
#[derive(Debug, Clone, Default)]
pub struct LedgerStateDetail {
    /// `DState.dsAccounts`.
    pub accounts: Vec<LedgerAccountEntry>,
    /// `PState.psStakePools`.
    pub stake_pools: Vec<LedgerStakePoolState>,
    /// `PState.psVRFKeyHashes` — VRF key hash (32 bytes) to number of holders.
    pub vrf_key_hashes: Vec<(Vec<u8>, u64)>,
    /// `PState.psFutureStakePoolParams`.
    pub future_pool_params: Vec<PoolParamsSnapshot>,
    /// `utxosInstantStake` — `(credential_type, credential_hash, lovelace)`.
    pub instant_stake: Vec<(u8, [u8; 28], u64)>,
    /// `utxosDeposited`.
    pub deposited: i128,
    /// `utxosFees`.
    pub fees: i128,
    /// `utxosDonation`.
    pub donation: i128,
    /// `vsNumDormantEpochs`.
    pub num_dormant_epochs: u64,
    /// `DState.dsFutureGenDelegs`.
    pub future_gen_delegs: Vec<FutureGenDelegSnapshot>,
    /// `DState.dsIRewards`.
    pub instantaneous_rewards: InstantaneousRewardsSnapshot,
    /// `nesLastTickSlotNo`: the slot of the tip.
    pub last_tick_slot: u64,
    /// `PState.psBlsKeyHashes`, empty before Dijkstra.
    pub bls_key_hashes: Vec<[u8; 32]>,
    /// `lsLastEbAnnouncement`, `None` before Dijkstra.
    pub last_eb_announcement: Option<EbAnnouncement>,
}

/// The Leios committee's part of a stake snapshot: before Dijkstra zeros and no seats.
#[derive(Debug, Clone, Default)]
pub struct LeiosSnapshotPart {
    /// `msLeiosCommitteeSize` and `msLeiosMaxKeyAge`.
    pub committee_size: u16,
    pub max_key_age: u32,
    /// The committee of the epoch in which this is the `set`.
    pub committee: Vec<LeiosSeat>,
}

/// An entry of `dsFutureGenDelegs`: a genesis key delegation that waits for its slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FutureGenDelegSnapshot {
    /// The slot it is adopted at.
    pub slot: u64,
    pub genesis_key_hash: [u8; 28],
    pub delegate_key_hash: [u8; 28],
    pub vrf_key_hash: [u8; 32],
}

/// `InstantaneousRewards`: the MIR certificates that no epoch boundary has paid.
#[derive(Debug, Clone, Default)]
pub struct InstantaneousRewardsSnapshot {
    /// `iRReserves` — `(credential_type, credential_hash, lovelace)`.
    pub reserves: Vec<(u8, [u8; 28], i128)>,
    /// `iRTreasury`, likewise.
    pub treasury: Vec<(u8, [u8; 28], i128)>,
    /// `deltaReserves`: what the reserves gain from the transfers between the pots.
    pub delta_reserves: i128,
    /// `deltaTreasury`.
    pub delta_treasury: i128,
}

/// DRep stake distribution entry for GetDRepStakeDistr (tag 26)
#[derive(Debug, Clone)]
pub struct DRepStakeEntry {
    /// DRep type: 0=KeyHash, 1=ScriptHash, 2=AlwaysAbstain, 3=AlwaysNoConfidence
    pub drep_type: u8,
    /// DRep credential hash (28 bytes, None for AlwaysAbstain/AlwaysNoConfidence)
    pub drep_hash: Option<Vec<u8>>,
    /// Total delegated stake in lovelace
    pub stake: u64,
}

/// Vote delegatee entry for GetFilteredVoteDelegatees (tag 28)
#[derive(Debug, Clone)]
pub struct VoteDelegateeEntry {
    /// Stake credential hash (28 bytes)
    pub credential_hash: [u8; 28],
    /// Credential type: 0=KeyHash, 1=ScriptHash
    pub credential_type: u8,
    /// DRep type: 0=KeyHash, 1=ScriptHash, 2=AlwaysAbstain, 3=AlwaysNoConfidence
    pub drep_type: u8,
    /// DRep credential hash (28 bytes, None for AlwaysAbstain/AlwaysNoConfidence)
    pub drep_hash: Option<[u8; 28]>,
}

/// Wire-format DRep identifier shared by the request and response of
/// `GetDRepDelegations` (tag 39, V23+).
///
/// CBOR:
///   `array(2) [0, bstr(28)]`  — DRepKeyHash
///   `array(2) [1, bstr(28)]`  — DRepScriptHash
///   `array(1) [2]`            — DRepAlwaysAbstain
///   `array(1) [3]`            — DRepAlwaysNoConfidence
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DRepKey {
    /// 0=KeyHash, 1=ScriptHash, 2=AlwaysAbstain, 3=AlwaysNoConfidence
    pub drep_type: u8,
    /// 28-byte hash; `None` for AlwaysAbstain / AlwaysNoConfidence
    pub drep_hash: Option<Vec<u8>>,
}

/// One key/value pair of the `GetDRepDelegations` response map.
///
/// `drep` is the map key; `credentials` is the value (`Set<Credential Staking>`)
/// — the staking credentials currently delegating to that DRep.  Each credential
/// is `(credential_type, credential_hash)` where `credential_type` is 0=KeyHash,
/// 1=ScriptHash and `credential_hash` is 28 bytes.
#[derive(Debug, Clone)]
pub struct DRepDelegationGroup {
    pub drep: DRepKey,
    pub credentials: Vec<(u8, [u8; 28])>,
}

/// CompactGenesis snapshot for GetGenesisConfig (tag 11).
/// CBOR: array(15) matching ShelleyGenesis wire format.
#[derive(Debug, Clone)]
pub struct GenesisConfigSnapshot {
    /// ISO-8601 UTC timestamp, e.g. "2022-04-01T00:00:00Z"
    pub system_start: String,
    pub network_magic: u32,
    /// 0=Testnet, 1=Mainnet
    pub network_id: u8,
    /// activeSlotsCoeff as numerator/denominator (no tag(30))
    pub active_slots_coeff_num: u64,
    pub active_slots_coeff_den: u64,
    pub security_param: u64,
    pub epoch_length: u64,
    pub slots_per_kes_period: u64,
    pub max_kes_evolutions: u64,
    /// Slot length in microseconds (1 second = 1_000_000)
    pub slot_length_micros: u64,
    pub update_quorum: u64,
    pub max_lovelace_supply: u64,
    /// Legacy Shelley protocol params
    pub protocol_params: ShelleyPParamsSnapshot,
    /// Genesis delegates: Vec<(genesis_keyhash_28, delegate_keyhash_28, vrf_hash_32)>
    pub gen_delegs: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>,
}

/// Legacy Shelley-era protocol parameters for CompactGenesis.
/// CBOR: array(18) with split protocolVersion major/minor (legacy encoding).
#[derive(Debug, Clone)]
pub struct ShelleyPParamsSnapshot {
    pub min_fee_a: u64,
    pub min_fee_b: u64,
    pub max_block_body_size: u32,
    pub max_tx_size: u32,
    pub max_block_header_size: u16,
    pub key_deposit: u64,
    pub pool_deposit: u64,
    pub e_max: u32,
    pub n_opt: u16,
    /// a0 as tagged rational tag(30)[num, den]
    pub a0_num: u64,
    pub a0_den: u64,
    /// rho as tagged rational
    pub rho_num: u64,
    pub rho_den: u64,
    /// tau as tagged rational
    pub tau_num: u64,
    pub tau_den: u64,
    /// decentralization parameter (d) -- 0 in Conway
    pub d_num: u64,
    pub d_den: u64,
    /// `extraEntropy`; `None` is `NeutralNonce`
    pub extra_entropy: Option<Vec<u8>>,
    /// protocol version major
    pub protocol_version_major: u64,
    /// protocol version minor
    pub protocol_version_minor: u64,
    pub min_utxo_value: u64,
    pub min_pool_cost: u64,
}

/// One entry of Haskell's `PoolDistr` — an `IndividualPoolStake`, plus the
/// delegator count that decides whether it appears at all.
///
/// Deliberately NOT [`StakePoolSnapshot`]. The two are computed from different
/// ledger state with different denominators, and conflating them was #964:
///
/// * `GetStakeDistribution2` (tag 37) is `poolsByTotalStakeFraction`, which
///   builds `currentSnapshot` from the **live** instant stake and then rescales
///   the ratio by `totalActiveStake / circulation`, so its ratio is
///   `stake / (maxLovelaceSupply - reserves)` (#905).
/// * `GetPoolDistr2` (tag 36) is `calculatePoolDistr' pred (ssStakeSet …)`,
///   which reads the **frozen `set` snapshot** and does not rescale at all —
///   its ratio is `spssStake / ssTotalActiveStake` *of that snapshot*.
///
/// dugite served tag 36 from live state with tag 37's circulation denominator.
/// Both are wrong, and the denominator alone shrank σ by the ratio of active
/// stake to circulation — which is what made `query leadership-schedule`
/// report roughly half the leader slots cardano-node reports.
#[derive(Debug, Clone, Default)]
pub struct PoolDistrEntry {
    pub pool_id: Vec<u8>,
    /// `individualTotalPoolStake` — the pool's stake in the `set` snapshot.
    pub stake: u64,
    /// `individualPoolStakeVrf`.
    pub vrf_keyhash: Vec<u8>,
    /// `spssNumDelegators`. `calculatePoolDistr'` drops pools with NO
    /// DELEGATORS — not pools with no stake. A pool with delegators whose
    /// stake happens to be zero stays in the map, at ratio 0.
    pub delegator_count: u64,
    /// `qripsBls`, which only a Dijkstra ledger answers: `None` in an era without it.
    pub bls_key: Option<Option<RegisteredBlsKey>>,
}

/// A registered pool with its LIVE stake (GetStakePools, GetStakeDistribution2).
///
/// Wire format: Map<pool_hash(28), [tag(30)[num,den], lovelace, vrf_hash(32)]>
#[derive(Debug, Clone)]
pub struct StakePoolSnapshot {
    pub pool_id: Vec<u8>,
    pub stake: u64,
    pub vrf_keyhash: Vec<u8>,
    /// Total CIRCULATING stake: `maxLovelaceSupply - reserves`.
    ///
    /// The denominator of `individualPoolStake` for `GetStakeDistribution2`
    /// (tag 37) only — see #905, and [`PoolDistrEntry`] for why tag 36 uses
    /// a different one. `pdTotalActiveStake` is carried by the `QueryResult`
    /// variant rather than repeated on every entry.
    pub total_circulation: u64,
    /// `spssNumDelegators`, delegators without stake included. A pool with none is
    /// not in `GetStakeDistribution2`, see [`PoolDistrEntry::delegator_count`].
    pub delegator_count: u64,
    /// `individualPoolStakeBls`.
    pub bls_key: Option<RegisteredBlsKey>,
}

/// Snapshot of a DRep for query results.
///
/// Wire format: Map<Credential, DRepState>
///   Credential: [0=KeyHash|1=ScriptHash, hash(28)]
///   DRepState: array(4) [expiry, maybe_anchor, deposit, set_delegators]
#[derive(Debug, Clone)]
pub struct DRepSnapshot {
    pub credential_hash: Vec<u8>,
    /// 0 = KeyHashObj, 1 = ScriptHashObj
    pub credential_type: u8,
    pub deposit: u64,
    pub anchor_url: Option<String>,
    pub anchor_hash: Option<Vec<u8>>,
    /// Epoch when this DRep expires (drepExpiry)
    pub expiry_epoch: u64,
    /// `drepDelegs :: Set (Credential Staking)` — each delegator as
    /// `(credential_type, hash28)`, `0` = KeyHashObj, `1` = ScriptHashObj.
    /// The TYPE is carried, not just the hash: a script stake credential is
    /// `[1, hash]` on the wire and sorts BEFORE every key credential.
    pub delegators: Vec<(u8, [u8; 28])>,
}

/// The terms of `rsEnactState` that the plan's own enactments may have moved
/// past the live governance state.
///
/// RATIFY starts from `mkEnactState` of the governance state at the freeze and
/// returns the state after every action it accepted (cardano-ledger 8af7a3a915a2,
/// `Conway/Rules/Ratify.hs` L346-355). The committee and the parameters are
/// carried separately (`committee_after_enacted`, `enact_cur_pparams`), and
/// `ensTreasury` is always 0 (L361; `mkEnactState`, `Conway/Governance.hs` L336).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnactStateSnapshot {
    /// `ensConstitution`: anchor URL, anchor data hash, guardrail script hash.
    pub constitution_url: String,
    pub constitution_hash: Vec<u8>,
    pub constitution_script: Option<Vec<u8>>,
    /// `ensPrevGovActionIds`, in `GovRelation` field order: parameter update,
    /// hard fork, committee, constitution.
    pub prev_gov_action_ids: [Option<(Vec<u8>, u32)>; 4],
}

/// Snapshot of Conway governance state for array(7) CBOR encoding.
///
/// ConwayGovState = array(7):
///   [0] Proposals (roots + ordered proposals)
///   [1] Committee (StrictMaybe)
///   [2] Constitution (anchor + optional script hash)
///   [3] curPParams (array(31), or 54 in Dijkstra)
///   [4] prevPParams (array(31), or 54 in Dijkstra)
///   [5] FuturePParams (sum type)
///   [6] DRepPulsingState (DRComplete)
#[derive(Debug, Clone, Default)]
pub struct GovStateSnapshot {
    pub proposals: Vec<ProposalSnapshot>,
    /// Committee data (reused from CommitteeSnapshot)
    pub committee: CommitteeSnapshot,
    /// Constitution anchor URL
    pub constitution_url: String,
    /// Constitution anchor data hash (32 bytes)
    pub constitution_hash: Vec<u8>,
    /// Constitution guardrail script hash (28 bytes), if any
    pub constitution_script: Option<Vec<u8>>,
    /// Current protocol parameters
    pub cur_pparams: Box<ProtocolParamsSnapshot>,
    /// `ensCurPParams` for the EnactState embedded in `nextRatifyState` — the
    /// pulser's frozen params (#994), NOT the live `cur_pparams` above.
    pub enact_cur_pparams: Box<ProtocolParamsSnapshot>,
    /// Previous protocol parameters (defaults to current if not tracked)
    pub prev_pparams: Box<ProtocolParamsSnapshot>,
    /// Enacted governance roots (prev_action_ids per purpose)
    /// Each is Option<(tx_hash_bytes, action_index)>
    pub enacted_pparam_update: Option<(Vec<u8>, u32)>,
    pub enacted_hard_fork: Option<(Vec<u8>, u32)>,
    pub enacted_committee: Option<(Vec<u8>, u32)>,
    pub enacted_constitution: Option<(Vec<u8>, u32)>,
    /// `rsEnactState`'s constitution and roots, which are NOT the live ones above
    /// when this epoch's plan enacts something.
    pub enact_state: EnactStateSnapshot,
    /// `futurePParams` (#977): 0 = NoPParamsUpdate, 1 = DefinitePParamsUpdate,
    /// 2 = PotentialPParamsUpdate. The payload is present for tag 1 always and
    /// for tag 2 when the update is already known.
    pub future_pparams_tag: u8,
    /// The parameters carried by tags 1 and 2, when present.
    pub future_pparams: Option<Box<ProtocolParamsSnapshot>>,
    /// `cgsDRepPulsingState`, always in its `DRComplete` form (#992).
    ///
    /// `ConwayGovState` embeds the whole pulser, and cardano-cli renders its
    /// `RatifyState` half as `nextRatifyState`. dugite used to encode a
    /// hardcoded EMPTY pulser here — no proposals, no distributions, no
    /// enacted or expired actions, `rsDelayed` always false — while answering
    /// `GetRatifyState` (tag 32) from the real one. Correct on every devnet
    /// sample where nothing is enacting, wrong on exactly the boundaries that
    /// matter; the #977 shape.
    ///
    /// `psProposals` — the pulser's frozen candidate set, same source as
    /// `GetProposals` (tag 31).
    pub pulser_proposals: Vec<ProposalSnapshot>,
    /// `psDRepDistr` — same source as `GetDRepStakeDistr` (tag 26).
    pub pulser_drep_distr: Vec<DRepStakeEntry>,
    /// `psDRepState`: the DReps as of the freeze. NOT what `GetDRepState`
    /// (tag 25) serves, which is the live registry with the dormant refund.
    pub pulser_drep_state: Vec<DRepSnapshot>,
    /// `psPoolDistr`: the SPO voting stake, proposal deposits included, as
    /// `(pool id, lovelace)`. Same source as `GetSPOStakeDistr` (tag 30), and
    /// not the `set` snapshot that `GetStakeDistribution` serves.
    pub pulser_pool_distr: Vec<(Vec<u8>, u64)>,
    /// `rsEnacted` — what WILL enact at the next boundary, and since #988
    /// step 2 what the boundary actually applies.
    pub ratify_enacted: Vec<(ProposalSnapshot, GovActionId)>,
    /// `rsExpired`.
    pub ratify_expired: Vec<GovActionId>,
    /// `rsDelayed`.
    pub ratify_delayed: bool,
}

/// Vote entry: (credential_hash, credential_type, vote)
/// credential_type: 0=KeyHash, 1=ScriptHash
/// vote: 0=No, 1=Yes, 2=Abstain
pub type VoteEntry = (Vec<u8>, u8, u8);

/// Snapshot of a governance proposal (GovActionState)
#[derive(Debug, Clone)]
#[allow(dead_code)] // fields used in encoding (dynamic dispatch through QueryHandler trait)
pub struct ProposalSnapshot {
    pub tx_id: Vec<u8>,
    pub action_index: u32,
    /// Human-readable action type string (e.g. "InfoAction", "ParameterChange").
    /// Used for logging and display only.  The canonical CBOR encoding uses
    /// `gov_action` below, which carries all structured action data.
    pub action_type: String,
    pub proposed_epoch: u64,
    /// `gasExpiresAfter`: the first epoch at which the proposal is no longer
    /// active.  Matches Haskell's `gasExpiresAfter = proposedIn + govActionLifetime + 1`.
    /// The expiry filter is `expires_epoch <= currentEpoch`, so a proposal submitted
    /// at epoch E with lifetime L expires at the E+L+1 epoch boundary.
    pub expires_epoch: u64,
    pub yes_votes: u64,
    pub no_votes: u64,
    pub abstain_votes: u64,
    /// Deposit amount in lovelace
    pub deposit: u64,
    /// Return address (raw bytes)
    pub return_addr: Vec<u8>,
    /// Anchor URL for the proposal
    pub anchor_url: String,
    /// Anchor data hash (32 bytes)
    pub anchor_hash: Vec<u8>,
    /// Full governance action with all structured data.
    /// Used by the CBOR encoder to faithfully reproduce the GovAction body on
    /// the wire — prevents the information loss that would occur if only the
    /// `action_type` string were stored.
    pub gov_action: dugite_primitives::transaction::GovAction,
    /// Per-credential committee votes: (credential_hash, cred_type, vote)
    pub committee_votes: Vec<VoteEntry>,
    /// Per-credential DRep votes: (credential_hash, cred_type, vote)
    pub drep_votes: Vec<VoteEntry>,
    /// SPO votes: (pool_keyhash_28bytes, vote) — SPO uses bare KeyHash, no credential wrapper
    pub spo_votes: Vec<(Vec<u8>, u8)>,
}

/// The pools of a [`QueryResult::LedgerPeerSnapshot`], in order of stake, largest first.
#[derive(Debug, Clone)]
pub enum LedgerPeerSnapshotPools {
    /// `BigLedgerPeers`: the shares are of the stake of all pools with a relay.
    Big(Vec<BigPool>),
    /// `AllLedgerPeers`: each pool's share of the active stake, and its relays.
    All(Vec<(BigRational, Vec<RelayAccessPoint>)>),
}

/// GovActionId for query results
#[derive(Debug, Clone)]
pub struct GovActionId {
    pub tx_id: Vec<u8>,
    pub action_index: u32,
}

/// Snapshot of a stake address for query results
#[derive(Debug, Clone)]
pub struct StakeAddressSnapshot {
    pub credential_hash: [u8; 28],
    /// Credential type: 0 = KeyHashObj, 1 = ScriptHashObj.
    pub credential_type: u8,
    pub delegated_pool: Option<[u8; 28]>,
    pub reward_balance: u64,
    /// The account's stake in the CURRENT snapshot (`ssActiveStake`): UTxO stake plus reward
    /// balance when it is delegated to a registered pool, otherwise 0.
    pub active_stake: u64,
}

/// Snapshot of the constitutional committee.
///
/// Wire format: array(3)
///   [0] Map<ColdCredential, CommitteeMemberState>
///   [1] Maybe(UnitInterval) -- quorum threshold
///   [2] EpochNo -- current epoch
#[derive(Debug, Clone, Default)]
pub struct CommitteeSnapshot {
    /// The live committee (`comMembers`).
    pub members: Vec<CommitteeMemberSnapshot>,
    /// Committee-state entries (`comStateMembers`) for credentials that are NOT in the live
    /// committee: a hot key authorised, or a resignation recorded, by a potential member of a
    /// pending `UpdateCommittee`. `queryCommitteeMembersState` reports them with status
    /// `Unrecognized` and no expiration. Never part of the committee itself: nothing that
    /// derives the committee (`committee_after_enacted`, `GetGovState`) reads this.
    pub state_only: Vec<CommitteeMemberSnapshot>,
    /// Quorum threshold (numerator, denominator)
    pub threshold: Option<(u64, u64)>,
    /// Current epoch
    pub current_epoch: u64,
}

/// The three filter sets of `GetCommitteeMembersState` (tag 27), already decoded.
///
/// An EMPTY set means "do not filter" for all three (`queryCommitteeMembersState`,
/// cardano-ledger 95b369053fd3 `Api/State/Query.hs` L303-368: `Set.null` guards).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitteeFilter {
    /// `Set (Credential ColdCommitteeRole)` as `(discriminator, hash28)`.
    pub cold: Vec<(u8, Vec<u8>)>,
    /// `Set (Credential HotCommitteeRole)` as `(discriminator, hash28)`.
    pub hot: Vec<(u8, Vec<u8>)>,
    /// `Set MemberStatus`: 0 = Active, 1 = Expired, 2 = Unrecognized.
    pub statuses: Vec<u8>,
}

impl CommitteeFilter {
    /// Whether the member `cold` is part of the answer.
    ///
    /// `hot` is the member's hot credential when its committee-state entry is
    /// `CommitteeHotCredential` (a resigned or unauthorised member has none, so
    /// a non-empty hot filter never selects it). `status` is the member's
    /// `MemberStatus`, `in_committee` whether it is in the CURRENT committee
    /// (`comMembers`); a member only in the post-ratification committee has
    /// status `Unrecognized`.
    ///
    /// ```haskell
    /// relevantColdKeys
    ///   | Set.null statusFilter || Set.member Unrecognized statusFilter = withFilteredColdCreds (unions [..])
    ///   | otherwise = withFilteredColdCreds (Map.keysSet comMembers)
    /// relevant | Set.null hotCredsFilter = relevantColdKeys
    ///          | otherwise = relevantColdKeys `Set.intersection` relevantHotKeys
    /// guard (null statusFilter || status `Set.member` statusFilter)
    /// ```
    pub fn admits(
        &self,
        cold: (u8, &[u8]),
        hot: Option<(u8, &[u8])>,
        status: u8,
        in_committee: bool,
    ) -> bool {
        let all_sources = self.statuses.is_empty() || self.statuses.contains(&2);
        if !all_sources && !in_committee {
            return false;
        }
        if !self.cold.is_empty() && !self.cold.iter().any(|c| (c.0, c.1.as_slice()) == cold) {
            return false;
        }
        if !self.hot.is_empty() {
            match hot {
                Some(h) if self.hot.iter().any(|f| (f.0, f.1.as_slice()) == h) => {}
                _ => return false,
            }
        }
        self.statuses.is_empty() || self.statuses.contains(&status)
    }
}

/// The committee AFTER this epoch's ratification pass applies — Haskell's
/// `getNextEpochCommitteeMembers`, i.e. `rsEnactState . ensCommitteeL` read off
/// the completed DRep pulser.
///
/// `None` encodes `SNothing`: a ratified `NoConfidence` clears the committee.
pub type NextCommittee = Option<NextCommitteeData>;

/// Members + threshold of the post-ratification committee.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NextCommitteeData {
    /// `(cold_credential_type, cold_credential_hash_28)` -> term expiry epoch.
    /// Keyed the same way the wire encodes a `Credential` so the two never
    /// need converting between representations.
    pub members: std::collections::BTreeMap<(u8, Vec<u8>), u64>,
    /// Quorum threshold as `(numerator, denominator)`.
    pub threshold: (u64, u64),
}

/// Snapshot of a committee member
#[derive(Debug, Clone)]
pub struct CommitteeMemberSnapshot {
    pub cold_credential: Vec<u8>,
    pub cold_credential_type: u8,
    /// Hot credential authorization status: 0=Authorized(cred), 1=NotAuthorized, 2=Resigned
    pub hot_status: u8,
    /// The resignation's anchor as `(url, data_hash)`, when `hot_status` is 2 (Resigned):
    /// `CommitteeMemberResigned (StrictMaybe Anchor)`, reported as `MemberResigned (Maybe
    /// Anchor)`. `None` for a resignation without an anchor and for every other status.
    pub resigned_anchor: Option<(String, Vec<u8>)>,
    pub hot_credential: Option<Vec<u8>>,
    /// Hot credential type: 0=KeyHashObj, 1=ScriptHashObj
    pub hot_credential_type: u8,
    /// 0=Active, 1=Expired, 2=Unrecognized
    pub member_status: u8,
    /// Term expiration epoch
    pub expiry_epoch: Option<u64>,
}

/// Snapshot of the node state used for answering queries.
/// This is updated from the node when the ledger state changes.
#[derive(Debug, Clone)]
#[allow(dead_code)] // fields used in encoding (dynamic dispatch through QueryHandler trait)
pub struct NodeStateSnapshot {
    pub tip: Tip,
    pub epoch: EpochNo,
    pub era: u32,
    pub block_number: BlockNo,
    pub system_start: String,
    pub utxo_count: usize,
    pub delegations_count: usize,
    pub pool_count: usize,
    pub treasury: u64,
    pub reserves: u64,
    pub drep_count: usize,
    pub proposal_count: usize,
    /// Protocol parameters for CBOR encoding
    pub protocol_params: ProtocolParamsSnapshot,
    /// Parameters in force BEFORE the most recent epoch-boundary enactment
    /// (`previousPParams` / Haskell `cgsPrevPParams`).
    pub prev_protocol_params: ProtocolParamsSnapshot,
    /// `ensCurPParams` of the FROZEN ratification state — the params sealed
    /// into the DRep pulser at the last boundary, which is what
    /// `nextRatifyState.nextEnactState` reports (#994).
    ///
    /// Mid-chain this equals `protocol_params`, because protocol parameters
    /// only ever change AT a boundary and `setFreshDRepPulsingState` seals
    /// them there. It differs exactly once: before the first boundary there is
    /// no pulser, and upstream's initial `EnactState` carries the
    /// genesis-translated params — which lack the cost models
    /// `alonzoInjectCostModels` writes into `curPParams` from
    /// `agExtraConfig.aecCostModels` (#1046). On a `create-testnet-data` devnet
    /// that is PlutusV1+PlutusV2; on mainnet/preview/preprod there is no
    /// `extraConfig` at all, so there is nothing to lack.
    pub ratify_cur_protocol_params: ProtocolParamsSnapshot,
    /// Stake pool distribution data, built from LIVE ledger state. Feeds
    /// `GetStakePools` (tag 16) and `GetStakeDistribution2` (tag 37), both of
    /// which upstream computes from live state — `poolsByTotalStakeFraction`
    /// calls `currentSnapshot`, which is `snapShotFromInstantStake` over the
    /// live instant stake. Do NOT use it for `GetPoolDistr2`; see
    /// `pool_distr` below and [`PoolDistrEntry`].
    pub stake_pools: Vec<StakePoolSnapshot>,
    /// `PoolDistr` as `GetPoolDistr2` (tag 36) must
    /// answer it: `calculatePoolDistr'` over the FROZEN `set` snapshot
    /// (`ssStakeSet`), not live state (#964).
    pub pool_distr: Vec<PoolDistrEntry>,
    /// `pdTotalActiveStake` — the `set` snapshot's own `ssTotalActiveStake`,
    /// and the denominator of every `individualPoolStake` above.
    pub pool_distr_total_active_stake: u128,
    /// The pools of the same distribution that have a usable relay, as the governor's
    /// ledger peers are (`crate::ledger_peers::ledger_pools`). For `GetLedgerPeerSnapshot`.
    pub ledger_pools: Vec<LedgerPool>,
    /// `psPoolDistr`: the SPO voting stake frozen in the DRep pulser, proposal
    /// deposits included, as `(pool id, lovelace)`. Answers `GetSPOStakeDistr`
    /// (tag 30). Empty without a pulser, like Haskell's `DRComplete def def`.
    /// Neither `stake_pools` (live) nor `pool_distr` (the set snapshot) is a
    /// substitute.
    pub spo_voting_stake: Vec<(Vec<u8>, u64)>,
    /// DRep registration data, with the stored expiry (`vsDReps`)
    pub drep_entries: Vec<DRepSnapshot>,
    /// `psDRepState`: the DReps frozen in the pulser, with their stored expiry.
    pub pulser_drep_state: Vec<DRepSnapshot>,
    /// `rsEnactState` of the pulser's result.
    pub enact_state: EnactStateSnapshot,
    /// Governance proposals — LIVE view, embedded in `GetGovState`'s
    /// (tag 24) `ConwayGovState.cgsProposals`. Haskell's `ConwayGovState`
    /// carries the live `Proposals` structure directly (distinct from the
    /// DRep pulser), so this field legitimately reflects mid-epoch
    /// submissions immediately.
    pub governance_proposals: Vec<ProposalSnapshot>,
    /// Governance proposals — FROZEN DRep-pulser view, answered by
    /// `GetProposals` (tag 31).
    ///
    /// Per the proven Haskell mechanism (#922): `queryProposals` never reads
    /// live `cgsProposals` — it reads `dpProposals`/`psProposals` from the
    /// `DRepPulsingState`, which is refreshed exactly once per epoch boundary
    /// (`setFreshDRepPulsingState` inside `ConwayEPOCH`). A governance action
    /// submitted mid-epoch is invisible to this query until the *next* epoch
    /// boundary rotates the pulser, even though it is already visible in
    /// `governance_proposals` (the live view) and in the mempool/ledger.
    ///
    /// Sourced from `GovernanceState::ratification_snapshot`, dugite's
    /// existing `dpProposals`-equivalent captured at each epoch boundary for
    /// the #903 ratification-input fix. Empty without a pulser, like
    /// Haskell's `DRComplete def`.
    pub governance_proposals_frozen: Vec<ProposalSnapshot>,
    /// Enacted governance action roots (for GovState query)
    pub enacted_pparam_update: Option<(Vec<u8>, u32)>,
    pub enacted_hard_fork: Option<(Vec<u8>, u32)>,
    pub enacted_committee: Option<(Vec<u8>, u32)>,
    pub enacted_constitution: Option<(Vec<u8>, u32)>,
    /// Committee members
    pub committee: CommitteeSnapshot,
    /// `DState.dsGenDelegs` — the live genesis-delegation map, as
    /// `(genesis_key_hash_28, delegate_key_hash_28, vrf_key_hash_32)`.
    ///
    /// Real `cardano-node` answers `DebugEpochState`/`DebugNewEpochState` with
    /// the full map (7 entries on preview), so emitting it empty was a genuine
    /// content divergence — unlike `utxosUtxo`, which is empty upstream too
    /// because those queries are tagged `QFNoTables` (#1027).
    pub gen_delegs: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>,
    /// `EpochState.esNonMyopic` — per-pool `Likelihood` history and the frozen
    /// reward pot, read from the ledger's own persisted record (#1067).
    ///
    /// Cannot be derived here: the likelihoods are a decayed accumulator over
    /// every past epoch and the pot is `_R` from a boundary whose inputs have
    /// moved, so this snapshot copies what the ledger stored rather than
    /// recomputing anything.
    pub non_myopic: NonMyopicSnapshot,
    /// `NewEpochState[4]` — `nesRu` (#1071). See [`PossibleRewardUpdateSnapshot`].
    pub possible_reward_update: crate::node::query::LazyRewardUpdate,
    /// Constitution anchor URL
    pub constitution_url: String,
    /// Constitution anchor data hash
    pub constitution_hash: Vec<u8>,
    /// Constitution guardrail script hash (if any)
    pub constitution_script: Option<Vec<u8>>,
    /// Stake address info (delegations + rewards)
    pub stake_addresses: Vec<StakeAddressSnapshot>,
    /// Stake snapshots (mark/set/go) for stake-snapshot queries
    pub stake_snapshots: StakeSnapshotsResult,
    /// Full per-credential mark snapshot (for DebugNewEpochState / cncli snapshot)
    pub snap_mark: SnapshotStakeData,
    /// Full per-credential set snapshot
    pub snap_set: SnapshotStakeData,
    /// Full per-credential go snapshot
    pub snap_go: SnapshotStakeData,
    /// Snapshot fee (unclaimed lovelace at last epoch boundary)
    pub snap_fee: i128,
    /// Per-pool block counts for the current epoch (pool_id → count)
    pub epoch_blocks_by_pool: Vec<(Vec<u8>, u64)>,
    /// Per-pool blocks made in the PREVIOUS epoch (`nesBprev`, rendered by
    /// cardano-cli as `blocksBefore`), from the ledger's own `nesBprev`.
    pub prev_epoch_blocks_by_pool: Vec<(Vec<u8>, u64)>,
    /// Pool parameters for pool-params queries
    pub pool_params_entries: Vec<PoolParamsSnapshot>,
    /// `psFutureStakePoolParams`: re-registrations waiting for the next epoch boundary.
    pub future_pool_params_entries: Vec<PoolParamsSnapshot>,
    /// Each registered pool's OWN deposit (`spsDeposit`: what it paid when it registered), keyed
    /// by pool id: one entry per registered pool (see `pool_own_deposit`).
    pub pool_deposit_entries: Vec<(Vec<u8>, u64)>,
    /// Pending pool retirements: Map<pool_hash, EpochNo> (matching Haskell's psRetiring)
    pub pending_retirements: Vec<(Vec<u8>, u64)>,
    /// Pool deposit amount (protocol parameter)
    pub pool_deposit: u64,
    /// Epoch length in slots (for era history query)
    pub epoch_length: u64,
    /// Shelley genesis slot length in microseconds (`GetGenesisConfig`'s `sgSlotLength`)
    pub slot_length_micros: u64,
    /// Network magic number
    pub network_magic: u32,
    /// Security parameter (k)
    pub security_param: u64,
    /// Full genesis config for GetGenesisConfig query (tag 11)
    pub genesis_config: Option<GenesisConfigSnapshot>,
    /// Stake delegation deposits for GetStakeDelegDeposits (tag 22)
    pub stake_deleg_deposits: Vec<StakeDelegDepositEntry>,
    /// DRep stake distribution for GetDRepStakeDistr (tag 26)
    pub drep_stake_distr: Vec<DRepStakeEntry>,
    /// Vote delegatees for GetFilteredVoteDelegatees (tag 28)
    pub vote_delegatees: Vec<VoteDelegateeEntry>,
    /// What `DebugEpochState`/`DebugNewEpochState` report beyond the other fields.
    pub ledger_detail: std::sync::Arc<LedgerStateDetail>,
    /// DRep delegations for GetDRepDelegations (tag 39, V23+).
    /// One group per DRep that currently has delegators (or, when accessed via
    /// the handler, one group per requested DRep — possibly with empty
    /// credential sets if no one delegates to it).
    pub drep_delegations: Vec<DRepDelegationGroup>,
    /// Era summaries for GetEraHistory query
    pub era_summaries: Vec<EraSummary>,
    /// The end of the CURRENT era when its transition is KNOWN (a hard fork confirmed in the
    /// ledger), else `None`. `GetEraStart` for the next era answers from this alone
    /// (`SituatedNext`: `Nothing` unless `singleEraTransition` is known); a horizon a
    /// `GetInterpreter` summary may carry for the final era is not a transition.
    pub known_era_transition: Option<EraBound>,
    /// Active slots coefficient as numerator/denominator
    pub active_slots_coeff_num: u64,
    pub active_slots_coeff_den: u64,
    /// Slots per KES period (genesis value)
    pub slots_per_kes_period: u64,
    /// Maximum KES evolutions (genesis value)
    pub max_kes_evolutions: u64,
    /// Update quorum (genesis value)
    pub update_quorum: u64,
    /// Maximum lovelace supply (genesis value)
    pub max_lovelace_supply: u64,
    /// `rsEnacted`: what the pulser decided the next boundary enacts.
    pub ratify_enacted: Vec<(ProposalSnapshot, GovActionId)>,
    /// `rsExpired`, from the same result.
    pub ratify_expired: Vec<GovActionId>,
    /// `rsDelayed`, from the same result.
    pub ratify_delayed: bool,
    /// `futurePParams` variant for `GetGovState` (#977).
    pub future_pparams_tag: u8,
    /// Its payload, when the variant carries one.
    pub future_pparams: Option<Box<ProtocolParamsSnapshot>>,
    /// Epoch nonce (32 bytes) for DebugChainDepState
    pub epoch_nonce: Vec<u8>,
    /// `praosStatePreviousEpochNonce` (32 bytes) — field [5] of the 8-element
    /// PraosState cardano-node 11.0.x expects (#902).
    pub previous_epoch_nonce: Vec<u8>,
    /// `praosStateLastEpochBlockNonce` (32 bytes). Distinct from `lab_nonce`:
    /// this is the snapshot of lab_nonce taken at the last epoch boundary.
    pub last_epoch_block_nonce: Vec<u8>,
    /// `praosStateOCertCounters`: issuer cold-key hash -> latest operational
    /// certificate sequence number, accumulated over applied headers.
    pub opcert_counters: Vec<(Vec<u8>, u64)>,
    /// Evolving nonce (32 bytes) for DebugChainDepState
    pub evolving_nonce: Vec<u8>,
    /// Candidate nonce (32 bytes) for DebugChainDepState
    pub candidate_nonce: Vec<u8>,
    /// Lab nonce (32 bytes, derived from latest VRF output) for DebugChainDepState
    pub lab_nonce: Vec<u8>,
    /// `ssTotalActiveStake` of the live stake (`currentSnapshot`), for `GetStakeDistribution2`
    pub total_active_stake: u128,
    /// Per-stake-address reward accounts total for DebugEpochState
    pub total_rewards: u64,
    /// Number of active stake delegations for DebugEpochState
    pub active_delegations: u64,
    /// Protocol version (major.minor) for DebugNewEpochState
    pub protocol_version_major: u64,
    pub protocol_version_minor: u64,
}

impl Default for NodeStateSnapshot {
    fn default() -> Self {
        NodeStateSnapshot {
            tip: Tip::origin(),
            epoch: EpochNo(0),
            era: 6, // Conway
            block_number: BlockNo(0),
            system_start: "2017-09-23T21:44:51Z".to_string(), // Mainnet
            utxo_count: 0,
            delegations_count: 0,
            pool_count: 0,
            treasury: 0,
            reserves: 0,
            drep_count: 0,
            proposal_count: 0,
            protocol_params: ProtocolParamsSnapshot::default(),
            prev_protocol_params: ProtocolParamsSnapshot::default(),
            ratify_cur_protocol_params: ProtocolParamsSnapshot::default(),
            stake_pools: Vec::new(),
            pool_distr: Vec::new(),
            pool_distr_total_active_stake: 0,
            ledger_pools: Vec::new(),
            spo_voting_stake: Vec::new(),
            drep_entries: Vec::new(),
            pulser_drep_state: Vec::new(),
            enact_state: EnactStateSnapshot {
                constitution_hash: vec![0u8; 32],
                ..Default::default()
            },
            governance_proposals: Vec::new(),
            governance_proposals_frozen: Vec::new(),
            enacted_pparam_update: None,
            enacted_hard_fork: None,
            enacted_committee: None,
            enacted_constitution: None,
            committee: CommitteeSnapshot::default(),
            gen_delegs: Vec::new(),
            non_myopic: NonMyopicSnapshot::default(),
            possible_reward_update: Default::default(),
            constitution_url: String::new(),
            constitution_hash: vec![0u8; 32],
            constitution_script: None,
            stake_addresses: Vec::new(),
            stake_snapshots: StakeSnapshotsResult::default(),
            snap_mark: SnapshotStakeData::default(),
            snap_set: SnapshotStakeData::default(),
            snap_go: SnapshotStakeData::default(),
            snap_fee: 0,
            epoch_blocks_by_pool: Vec::new(),
            prev_epoch_blocks_by_pool: Vec::new(),
            pool_params_entries: Vec::new(),
            future_pool_params_entries: Vec::new(),
            pool_deposit_entries: Vec::new(),
            pending_retirements: Vec::new(),
            pool_deposit: 500_000_000,
            epoch_length: 432000,          // Mainnet default
            slot_length_micros: 1_000_000, // Shelley slot length
            network_magic: 764824073,      // Mainnet magic
            security_param: 2160,          // Mainnet security parameter
            genesis_config: None,
            stake_deleg_deposits: Vec::new(),
            drep_stake_distr: Vec::new(),
            vote_delegatees: Vec::new(),
            ledger_detail: std::sync::Arc::default(),
            drep_delegations: Vec::new(),
            era_summaries: Vec::new(),
            known_era_transition: None,
            active_slots_coeff_num: 1,
            active_slots_coeff_den: 20,
            slots_per_kes_period: 129600,
            max_kes_evolutions: 62,
            update_quorum: 5,
            max_lovelace_supply: 45_000_000_000_000_000,
            ratify_enacted: Vec::new(),
            future_pparams_tag: 0,
            future_pparams: None,
            ratify_expired: Vec::new(),
            ratify_delayed: false,
            epoch_nonce: vec![0u8; 32],
            previous_epoch_nonce: vec![0u8; 32],
            last_epoch_block_nonce: vec![0u8; 32],
            opcert_counters: Vec::new(),
            evolving_nonce: vec![0u8; 32],
            candidate_nonce: vec![0u8; 32],
            lab_nonce: vec![0u8; 32],
            total_active_stake: 0,
            total_rewards: 0,
            active_delegations: 0,
            protocol_version_major: 10,
            protocol_version_minor: 0,
        }
    }
}

/// Multi-asset snapshot: Vec<(policy_id_bytes, Vec<(asset_name_bytes, quantity)>)>
#[allow(dead_code)] // used in encoding (dynamic dispatch)
pub type MultiAssetSnapshot = Vec<(Vec<u8>, Vec<(Vec<u8>, u64)>)>;

/// Snapshot of a UTxO entry for query results.
///
/// Encodes as Cardano wire format: Map<[tx_hash, index], output>
// Re-export UtxoSnapshot and UtxoQueryProvider from the network crate.
// These are the canonical definitions — no duplication.
pub use dugite_network::{UtxoQueryProvider, UtxoSnapshot};

impl QueryResult {
    /// A query this node understood and does not answer. `reason` names the query, why,
    /// and what the user can do. It is an [`QueryResult::Error`] whose text carries the
    /// marker of `dugite_network`'s `refused_query`, so that the server reports a refused
    /// query and not one that failed to decode.
    pub(crate) fn refused(reason: impl std::fmt::Display) -> Self {
        QueryResult::Error(
            dugite_network::protocol::local_state_query::server::refused_query(reason),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── Default impls ───────────────────────────────────────────────────────
    //
    // The `Default` impls drive the *initial* response shape that N2C clients
    // see before the first `update_query_state()` runs (i.e. before any block
    // has been applied).  Operators on a fresh node — and integration tests
    // that issue queries during early sync — depend on these defaults being
    // sensible (mainnet-typical pparams, empty governance state, valid hash
    // sizes).  The tests here pin a representative subset; full enumeration
    // of every default is unnecessary churn.

    #[test]
    fn protocol_params_snapshot_default_matches_mainnet_typicals() {
        // Spot-check the parameters that other code paths assume specific
        // values for.  `min_fee_a` and `min_fee_b` feed cardano-cli's
        // `transaction calculate-min-fee`, so an accidental change would
        // produce off-by-one fee mistakes for any client that issues a
        // pparams query before the node has ever applied a block.
        let pp = ProtocolParamsSnapshot::default();
        assert_eq!(pp.min_fee_a, 44);
        assert_eq!(pp.min_fee_b, 155381);
        assert_eq!(pp.max_tx_size, 16384);
        assert_eq!(pp.key_deposit, 2_000_000);
        assert_eq!(pp.pool_deposit, 500_000_000);
        assert_eq!(pp.min_pool_cost, 170_000_000);

        // Conway governance defaults must be non-zero — otherwise the first
        // pparams query during early sync would silently report a
        // "no-deposit, instant-vote" governance configuration.
        assert!(pp.drep_deposit > 0);
        assert!(pp.gov_action_deposit > 0);
        assert!(pp.committee_min_size > 0);

        // All voting-threshold rationals must have non-zero denominators —
        // a bad default here would make any threshold check divide by zero
        // when a client queries pparams before block apply.
        let rats: [(u64, u64); 18] = [
            (pp.dvt_pp_network_group_num, pp.dvt_pp_network_group_den),
            (pp.dvt_pp_economic_group_num, pp.dvt_pp_economic_group_den),
            (pp.dvt_pp_technical_group_num, pp.dvt_pp_technical_group_den),
            (pp.dvt_pp_gov_group_num, pp.dvt_pp_gov_group_den),
            (pp.dvt_hard_fork_num, pp.dvt_hard_fork_den),
            (pp.dvt_no_confidence_num, pp.dvt_no_confidence_den),
            (pp.dvt_committee_normal_num, pp.dvt_committee_normal_den),
            (
                pp.dvt_committee_no_confidence_num,
                pp.dvt_committee_no_confidence_den,
            ),
            (pp.dvt_constitution_num, pp.dvt_constitution_den),
            (
                pp.dvt_treasury_withdrawal_num,
                pp.dvt_treasury_withdrawal_den,
            ),
            (
                pp.pvt_motion_no_confidence_num,
                pp.pvt_motion_no_confidence_den,
            ),
            (pp.pvt_committee_normal_num, pp.pvt_committee_normal_den),
            (
                pp.pvt_committee_no_confidence_num,
                pp.pvt_committee_no_confidence_den,
            ),
            (pp.pvt_hard_fork_num, pp.pvt_hard_fork_den),
            (pp.pvt_pp_security_group_num, pp.pvt_pp_security_group_den),
            (pp.a0_num, pp.a0_den),
            (pp.rho_num, pp.rho_den),
            (pp.tau_num, pp.tau_den),
        ];
        for (n, d) in rats {
            assert!(d > 0, "rational denominator must be > 0 (n={n}, d={d})");
        }
    }

    #[test]
    fn node_state_snapshot_default_is_self_consistent() {
        let s = NodeStateSnapshot::default();
        // Origin tip must be paired with block_number 0 — the wire-format
        // encoder for GetTip and GetChainBlockNo treats these as a unit.
        assert_eq!(s.block_number.0, 0);
        assert_eq!(s.epoch.0, 0);
        // Era 6 is Conway — the default era assumed before the node has
        // observed an era transition, matching the era we ship in.
        assert_eq!(s.era, 6);
        // Counts and balances must default to zero on an empty ledger.
        assert_eq!(s.utxo_count, 0);
        assert_eq!(s.delegations_count, 0);
        assert_eq!(s.pool_count, 0);
        assert_eq!(s.treasury, 0);
        assert_eq!(s.reserves, 0);
        assert_eq!(s.drep_count, 0);
        assert_eq!(s.proposal_count, 0);
        // Constitution hash must be exactly 32 bytes — clients deserialize
        // it as a Hash32 and any other length panics in the decoder.
        assert_eq!(s.constitution_hash.len(), 32);
        // Each chain-dep nonce slot is a 32-byte Blake2b-256 hash — a
        // truncated default would break DebugChainDepState consumers.
        assert_eq!(s.epoch_nonce.len(), 32);
        assert_eq!(s.evolving_nonce.len(), 32);
        assert_eq!(s.candidate_nonce.len(), 32);
        assert_eq!(s.lab_nonce.len(), 32);
        // Mainnet defaults are stable wire-contract values.
        assert_eq!(s.network_magic, 764824073);
        assert_eq!(s.security_param, 2160);
        assert_eq!(s.epoch_length, 432_000);
        assert_eq!(s.max_lovelace_supply, 45_000_000_000_000_000);
    }

    #[test]
    fn empty_aggregate_defaults_are_empty() {
        let cs = CommitteeSnapshot::default();
        assert!(cs.members.is_empty());
        assert_eq!(cs.threshold, None);
        assert_eq!(cs.current_epoch, 0);

        let ssr = StakeSnapshotsResult::default();
        assert!(ssr.pools.is_empty());
        assert_eq!(ssr.total_mark_stake, 0);
        assert_eq!(ssr.total_set_stake, 0);
        assert_eq!(ssr.total_go_stake, 0);

        let ssd = SnapshotStakeData::default();
        assert!(ssd.stake_entries.is_empty());
        assert!(ssd.pool_entries.is_empty());

        let gs = GovStateSnapshot::default();
        assert!(gs.proposals.is_empty());
        assert!(gs.constitution_url.is_empty());
        assert!(gs.enacted_pparam_update.is_none());
        assert!(gs.enacted_hard_fork.is_none());
        assert!(gs.enacted_committee.is_none());
        assert!(gs.enacted_constitution.is_none());
        // GovStateSnapshot embeds a default ProtocolParamsSnapshot for both
        // cur/prev — verify the boxed defaults survive round-trip.
        assert_eq!(gs.cur_pparams.min_fee_a, 44);
        assert_eq!(gs.prev_pparams.min_fee_a, 44);
    }

    // ─── Clone preserves fields that are easy to silently corrupt ────────────

    #[test]
    fn protocol_params_snapshot_clone_preserves_all_fields() {
        // PartialEq isn't derived (Vec<i64> Option is, but the struct isn't),
        // so we round-trip through Debug to assert identical state.
        let pp = ProtocolParamsSnapshot {
            cost_models_v1: Some(vec![1, 2, 3]),
            cost_models_v3: Some(vec![]),
            protocol_version_major: 11,
            protocol_version_minor: 7,
            ..ProtocolParamsSnapshot::default()
        };
        let cloned = pp.clone();
        assert_eq!(format!("{pp:?}"), format!("{cloned:?}"));
    }

    #[test]
    fn relay_snapshot_variants_clone_independently() {
        // Sanity-check that the three Relay variants survive clone without
        // collapsing to a single shape (a regression that bit us once when
        // an enum got accidentally re-derived without `Clone`).
        let v1 = RelaySnapshot::SingleHostAddr {
            port: Some(3001),
            ipv4: Some([10, 0, 0, 1]),
            ipv6: None,
        };
        let v2 = RelaySnapshot::SingleHostName {
            port: None,
            dns_name: "relay.example".to_string(),
        };
        let v3 = RelaySnapshot::MultiHostName {
            dns_name: "_cardano._tcp.example.org".to_string(),
        };
        for v in [&v1, &v2, &v3] {
            let cloned = v.clone();
            assert_eq!(format!("{v:?}"), format!("{cloned:?}"));
        }
    }
}
