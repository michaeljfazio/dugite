//! Intermediate types representing the decoded Haskell ExtLedgerState.
//!
//! These mirror the Haskell CBOR structure and are converted to dugite's
//! native LedgerState in a separate step.

use crate::mempack::compact::MultiAssetLayout;
use dugite_primitives::block::EbReferencesAnnouncement;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{EpochNo, SlotNo};
use dugite_primitives::transaction::PoolBlsKey;
use std::collections::{HashMap, HashSet};

/// Top-level decoded Haskell ledger snapshot.
#[derive(Debug)]
pub struct HaskellLedgerState {
    pub tip_slot: SlotNo,
    pub tip_block_no: u64,
    pub tip_hash: Hash32,
    pub epoch: EpochNo,
    /// The era of the telescope's current element (index = array length - 1). It fixes the
    /// native-script grammar of the UTxO's reference scripts.
    pub era: Era,
    /// How the values in the tables file next to the state hold their native assets. The version
    /// of the `state` file fixes it.
    pub tables_layout: MultiAssetLayout,
    /// The epoch each era after Byron started in, up to the current one, ascending: the
    /// start bounds of the telescope. Several eras can start in one epoch. Empty when the
    /// source has no telescope.
    pub era_starts: Vec<(Era, EpochNo)>,
    /// `shelleyAfterVoting`: the blocks of the epoch from the voting deadline on. A
    /// `state` file always has it. `None` says that the source has not, never 0.
    pub blocks_after_voting: Option<u32>,
    /// `nesLastTickSlotNo`, from cardano-node 12.0.1 on.
    pub last_tick_slot: Option<SlotNo>,
    /// `lsLastEbAnnouncement`, from cardano-node 12.0.1 on.
    pub last_eb_announcement: Option<HaskellEbAnnouncement>,
    pub new_epoch_state: HaskellNewEpochState,
    pub praos_state: HaskellPraosState,
}

/// `EbAnnouncement` (cardano-ledger-core 12.0.1 `State/Leios.hs` L136-167).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HaskellEbAnnouncement {
    pub announcement: EbReferencesAnnouncement,
    pub slot: SlotNo,
    pub header_hash: Hash32,
    pub is_applied: bool,
}

/// One entry of an inline Haskell `UTxO` map: the `TxIn` and the era's MemPack
/// `TxOut` bytes (still undecoded — see
/// [`crate::mempack::txout::decode_mempack_txout`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HaskellUtxoEntry {
    pub txid: Hash32,
    pub txix: u64,
    pub txout_mempack: Vec<u8>,
}

/// A decoded bare `LedgerState = [CertState, UTxOState]`: everything the LEDGER
/// rule reads and writes.
#[derive(Debug)]
pub struct HaskellBareLedgerState {
    pub cert_state: HaskellCertState,
    pub utxo: Vec<HaskellUtxoEntry>,
    pub deposited: u64,
    pub fees: u64,
    pub gov_state: HaskellGovState,
    pub instant_stake: HashMap<(u8, Hash28), u64>,
    pub donation: u64,
    /// `lsLastEbAnnouncement`, from cardano-node 12.0.1 on.
    pub last_eb_announcement: Option<HaskellEbAnnouncement>,
}

/// NewEpochState fields extracted from the CBOR.
#[derive(Debug)]
pub struct HaskellNewEpochState {
    pub epoch: EpochNo,
    pub blocks_made_prev: HashMap<Hash28, u64>,
    pub blocks_made_cur: HashMap<Hash28, u64>,
    pub treasury: u64,
    pub reserves: u64,
    pub cur_pparams: ProtocolParameters,
    pub prev_pparams: ProtocolParameters,
    pub deposited: u64,
    pub fees: u64,
    pub donation: u64,
    pub cert_state: HaskellCertState,
    pub snapshots: HaskellSnapShots,
    /// `nesPd`. cardano-node 12.0.1 has none: it is what the `set` snapshot says.
    pub pool_distr: HashMap<Hash28, HaskellPoolDistrEntry>,
    pub pool_distr_total_stake: u64,
    pub gov_state: HaskellGovState,
    /// Instant stake: credential → lovelace (reconstructed from DState + PState).
    pub instant_stake: HashMap<(u8, Hash28), u64>,
    /// `EpochState.esNonMyopic` — per-pool `Likelihood` history and the frozen
    /// reward pot.
    ///
    /// Decoded rather than skipped because `mithril-import` is the bootstrap
    /// path for mainnet/preview/preprod, and the likelihoods are a 0.9-decayed
    /// accumulator over every past epoch: a node that discards them starts from
    /// nothing and reports converging-but-wrong values for ~20 epochs, with no
    /// way to tell that it is wrong.
    pub non_myopic: HaskellNonMyopic,
    /// `nesRu`: `None` until the first block after the epoch's stabilisation window.
    pub reward_update: Option<HaskellRewardUpdate>,
    /// How many UTxO entries a `state` file held in its own UTxO field, where cardano-node
    /// writes none. They are not decoded.
    pub skipped_utxo_entries: u64,
}

/// A reward as cardano-node writes it: whether it is a member's (else the leader's), the pool
/// and the amount.
pub type HaskellReward = (bool, Hash28, i64);

/// `PulsingRewUpdate`: what an import needs of it, and what it can compare.
#[derive(Debug, Clone, PartialEq)]
pub enum HaskellRewardUpdate {
    /// The rewards are being computed, some stake credentials with every block.
    Pulsing {
        /// `rewFees`
        fees: i64,
        /// `rewDeltaR1`
        delta_r1: i64,
        /// `rewDeltaT1`
        delta_t1: i64,
        /// `rewLikelihoods`: 32-bit floats, whose last bit depends on the machine.
        likelihoods: HashMap<Hash28, Vec<f32>>,
        /// `fvTotalStake`
        total_stake: i64,
        /// `fvMinPoolCost` and `fvMinPoolMargin`, from cardano-node 12.0.1 on.
        min_pool: Option<(u64, (u64, u64))>,
        /// `fvAddrsRew`: the accounts registered when the computation started.
        accounts: Vec<(u8, Hash28)>,
        /// Credentials per block.
        pulse_size: u64,
        /// How many credentials are still to do (the size of `balance`).
        remaining: usize,
    },
    /// The rewards are there, and the next epoch boundary pays them.
    Complete {
        /// `deltaF` as written, which is the fee pot.
        fees: i64,
        /// `deltaT`
        delta_treasury: i64,
        /// `deltaR` as written: what leaves the reserves.
        delta_reserves: i64,
        /// `rs`: every reward, also those of accounts which are not registered.
        rewards: Vec<((u8, Hash28), Vec<HaskellReward>)>,
        /// `nonMyopic`, which the boundary puts into the epoch state as it is.
        non_myopic: HaskellNonMyopic,
    },
}

/// `NonMyopic` as it appears in a Haskell ledger snapshot.
///
/// ```haskell
/// data NonMyopic = NonMyopic
///   { likelihoodsNM :: !(VMap.VMap VMap.VB VMap.VB (KeyHash StakePool) Likelihood)
///   , rewardPotNM :: !Coin }
/// ```
///
/// The log-weights stay as raw `f32` here — this crate decodes the wire shape
/// and does not own the `Likelihood` semantics (decay, combine, normalise),
/// which live in `dugite-ledger`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HaskellNonMyopic {
    /// pool id → 100 `LogWeight`s.
    pub likelihoods: HashMap<Hash28, Vec<f32>>,
    /// `rewardPotNM` in lovelace.
    pub reward_pot: u64,
}

/// PraosState from the HeaderState telescope.
#[derive(Debug)]
pub struct HaskellPraosState {
    pub last_slot: Option<SlotNo>,
    pub opcert_counters: HashMap<Hash28, u64>,
    pub evolving_nonce: Hash32,
    pub candidate_nonce: Hash32,
    pub epoch_nonce: Hash32,
    /// `praosStatePreviousEpochNonce` — field [5] of the 8-element PraosState.
    /// `Hash32::ZERO` (NeutralNonce) when decoded from a 7-element snapshot
    /// that predates the field. See #902.
    pub previous_epoch_nonce: Hash32,
    pub lab_nonce: Hash32,
    pub last_epoch_block_nonce: Hash32,
    /// `praosStateLeiosAnnouncement`, which the state of Dijkstra's protocol has.
    pub leios_announcement: Option<HaskellCertifiable>,
}

/// What the next header may certify (ouroboros-consensus-protocol 12.0.1 `PolyPraos.hs`
/// L435-452).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaskellCertifiable {
    /// The last header announced nothing.
    NothingAnnounced,
    AnnouncedInPreviousEra,
    AnnouncedInPreviousEpoch,
    /// What the last header announced, and the pool that issued it.
    Announced(Hash28, EbReferencesAnnouncement),
}

/// Individual pool stake entry from PoolDistr.
#[derive(Debug)]
pub struct HaskellPoolDistrEntry {
    pub stake_ratio_num: u64,
    pub stake_ratio_den: u64,
    pub stake_coin: u64,
    pub vrf_hash: Hash32,
}

/// Decoded CertState (VState + PState + DState).
#[derive(Debug)]
pub struct HaskellCertState {
    pub vstate: HaskellVState,
    pub pstate: HaskellPState,
    pub dstate: HaskellDState,
}

/// VState: DRep registrations + committee state.
#[derive(Debug)]
pub struct HaskellVState {
    /// DRep credential → (expiry_epoch, deposit, anchor_url, anchor_hash)
    pub dreps: HashMap<(u8, Hash28), HaskellDRepState>,
    /// Committee cold credential → authorization (hot credential or resigned)
    pub committee_state: HashMap<(u8, Hash28), HaskellCommitteeAuth>,
    pub dormant_epochs: u64,
}

/// DRep registration state.
#[derive(Debug)]
pub struct HaskellDRepState {
    pub expiry: EpochNo,
    pub deposit: u64,
    pub anchor: Option<(String, Hash32)>,
    /// `drepDelegs`, as `(credential tag, hash)`: 0 = key, 1 = script.
    pub delegators: Vec<(u8, Hash28)>,
}

/// Committee member authorization.
#[derive(Debug)]
pub enum HaskellCommitteeAuth {
    /// tag 0: CommitteeHotCredential (type, hash28)
    Hot(u8, Hash28),
    /// tag 1: CommitteeMemberResigned (optional anchor)
    Resigned(Option<(String, Hash32)>),
}

/// PState: pool registrations.
#[derive(Debug)]
pub struct HaskellPState {
    /// VRF hash → reference count
    pub vrf_key_hashes: HashMap<Hash32, u64>,
    pub stake_pools: HashMap<Hash28, HaskellStakePoolState>,
    pub future_pool_params: HashMap<Hash28, HaskellPoolParams>,
    pub retirements: HashMap<Hash28, EpochNo>,
    /// `psBlsKeyHashes`, from cardano-node 12.0.1 on.
    pub bls_key_hashes: HashSet<Hash32>,
}

/// The BLS key of a pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HaskellBlsKey {
    /// `BlsKeyState`, of a registered pool: the uncompressed public key and the epoch it was
    /// registered in.
    State {
        public_key: Vec<u8>,
        registered_in: EpochNo,
    },
    /// `BlsKey`, of future pool parameters.
    Certified(PoolBlsKey),
}

/// The reward account of a pool, as a snapshot has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HaskellRewardAccount {
    /// `AccountAddress`: the raw reward address, 29 bytes with the network in the first. Future
    /// pool parameters have it (`sppAccountAddress`), and cardano-node up to 10.6.2 wrote it
    /// everywhere.
    Address(Vec<u8>),
    /// `AccountId`: a credential and no network. A registered pool (`spsAccountId`) and a pool of
    /// a stake snapshot (`spssAccountId`) have it from cardano-node 11.0.1 on.
    Id { script: bool, hash: Hash28 },
}

impl HaskellRewardAccount {
    /// The raw reward address. `network` is that of the node (`Globals.networkId`), which
    /// cardano-node puts beside an `AccountId` when it needs the address
    /// (`stakePoolStateToStakePoolParams`, cardano-ledger 8af7a3a915
    /// `libs/cardano-ledger-core/src/Cardano/Ledger/State/StakePool.hs` L310-324). An address
    /// keeps its own.
    pub fn to_address(&self, network: NetworkId) -> Vec<u8> {
        match self {
            Self::Address(address) => address.clone(),
            Self::Id { script, hash } => {
                let kind = if *script { 0xf0 } else { 0xe0 };
                [&[kind | network.to_u8()][..], hash.as_bytes()].concat()
            }
        }
    }
}

/// StakePoolState (9 or 10 fields from PState).
#[derive(Debug)]
pub struct HaskellStakePoolState {
    pub vrf_hash: Hash32,
    pub pledge: u64,
    pub cost: u64,
    pub margin_num: u64,
    pub margin_den: u64,
    pub reward_account: HaskellRewardAccount,
    pub owners: Vec<Hash28>,
    pub relays: Vec<HaskellRelay>,
    /// URL and hash; the hash is `pmHash :: ByteArray`, so of any length.
    pub metadata: Option<(String, Vec<u8>)>,
    pub deposit: u64,
    /// `spsBlsKey` or `sppBlsKey`.
    pub bls_key: Option<HaskellBlsKey>,
    /// `spsDelegators`. `None` where the layout has none.
    pub delegators: Option<Vec<(u8, Hash28)>>,
}

/// PoolParams (array(9) from `futureStakePoolParams`).
///
/// CDDL `pool_params` is `[operator, vrf, pledge, cost, margin, reward_acct,
/// owners, relays, metadata]` — note the leading `operator` (pool ID, 28B)
/// that distinguishes it from `StakePoolState` (no operator, vrf comes first).
/// The decoder discards the operator (already in the map key) and synthesises
/// `deposit = 0` so the resulting Rust value reuses `HaskellStakePoolState`.
pub type HaskellPoolParams = HaskellStakePoolState;

/// Pool relay descriptor.
#[derive(Debug)]
pub enum HaskellRelay {
    SingleHostAddr(Option<u16>, Option<[u8; 4]>, Option<[u8; 16]>),
    SingleHostName(Option<u16>, String),
    MultiHostName(String),
}

/// DState: accounts + genesis delegates.
#[derive(Debug)]
pub struct HaskellDState {
    /// Credential → ConwayAccountState (balance, deposit, pool_delegation, drep_delegation)
    pub accounts: HashMap<(u8, Hash28), HaskellAccountState>,
    /// `dsFutureGenDelegs`: (slot of adoption, genesis key hash) → (delegate hash, VRF key hash)
    pub future_gen_delegs: HashMap<(u64, Hash28), (Hash28, Hash32)>,
    /// Genesis key hash → (delegate hash, VRF key hash)
    pub genesis_delegates: HashMap<Hash28, (Hash28, Hash32)>,
    pub i_rewards_reserves: HashMap<(u8, Hash28), u64>,
    pub i_rewards_treasury: HashMap<(u8, Hash28), u64>,
    pub delta_reserves: i64,
    pub delta_treasury: i64,
}

/// ConwayAccountState = array(4) [balance, deposit, pool?, drep?]
#[derive(Debug)]
pub struct HaskellAccountState {
    pub balance: u64,
    pub deposit: u64,
    pub pool_delegation: Option<Hash28>,
    pub drep_delegation: Option<HaskellDRep>,
}

/// DRep delegation target.
#[derive(Debug)]
pub enum HaskellDRep {
    KeyHash(Hash28),
    ScriptHash(Hash28),
    AlwaysAbstain,
    AlwaysNoConfidence,
}

/// SnapShots (mark/set/go) decoded from the EpochState.
#[derive(Debug, Default)]
pub struct HaskellSnapShots {
    pub mark: HaskellSnapShot,
    pub set: HaskellSnapShot,
    pub go: HaskellSnapShot,
    pub fee: u64,
    /// `msEpochNo`, from cardano-node 11.2.x on.
    pub mark_epoch: Option<EpochNo>,
    /// `msLeiosCommitteeSize`: 0 before Dijkstra.
    pub mark_leios_committee_size: u16,
    /// `msLeiosMaxKeyAge`: 0 before Dijkstra.
    pub mark_leios_max_key_age: u32,
    /// `ssLeiosCommittee`: empty before Dijkstra.
    pub set_leios_committee: Vec<HaskellLeiosSeat>,
}

/// `LeiosSeat`, one seat of the Leios committee.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HaskellLeiosSeat {
    /// `seatWeight`: the pool's share of the active stake, as a reduced fraction.
    pub weight: (u64, u64),
    /// `seatVKey`: the uncompressed public key.
    pub public_key: Option<Vec<u8>>,
}

/// Individual stake snapshot. Handles both old (array 3) and new (array 2) formats.
#[derive(Debug, Default)]
pub struct HaskellSnapShot {
    /// Credential → staked lovelace.
    pub stake: HashMap<(u8, Hash28), u64>,
    /// Credential → pool hash.
    pub delegations: HashMap<(u8, Hash28), Hash28>,
    /// Pool hash → pool snapshot params.
    pub pool_params: HashMap<Hash28, HaskellSnapShotPool>,
}

/// Pool data within a snapshot.
#[derive(Debug)]
pub struct HaskellSnapShotPool {
    pub vrf_hash: Hash32,
    pub pledge: u64,
    pub cost: u64,
    pub margin_num: u64,
    pub margin_den: u64,
    pub reward_account: HaskellRewardAccount,
    pub owners: Vec<Hash28>,
    pub relays: Vec<HaskellRelay>,
    /// URL and hash; the hash is `pmHash :: ByteArray`, so of any length.
    pub metadata: Option<(String, Vec<u8>)>,
    /// `spssSelfDelegatedOwners` (`StakePoolSnapShot` field [2]): owners that
    /// delegate to the pool, zero-stake ones included. Empty in the legacy
    /// `StakePoolParams` layout, which does not carry it.
    pub self_delegated_owners: Vec<Hash28>,
    /// `spssSelfDelegatedOwnersStake` (`StakePoolSnapShot` field [3]): what those
    /// owners hold in this snapshot. `None` in the legacy layout.
    pub self_delegated_owners_stake: Option<u64>,
    /// `spssNumDelegators` (`StakePoolSnapShot` field [8]), counted from the
    /// pool's unfiltered delegator set. `None` in the legacy layout.
    pub num_delegators: Option<u64>,
    /// `spssBlsKey`, from cardano-node 11.2.x on.
    pub bls_key: Option<HaskellBlsKey>,
    /// `spssStake` and `spssStakeRatio`. `None` in the legacy layout.
    pub stake: Option<(u64, (u64, u64))>,
}

/// Governance state decoded from `ConwayGovState array(7)`.
///
/// The PParams fields ([3] curPParams and [4] prevPParams) are fully decoded
/// here because they live inside the GovState CBOR.  The top-level decoder
/// copies them into `HaskellNewEpochState` after calling `decode_govstate`.
///
/// All complex sub-structures that dugite does not currently need (proposals,
/// committee, DRep pulsing state) are preserved verbatim as raw CBOR bytes so
/// consumers can decode them on-demand without re-parsing the entire snapshot.
#[derive(Debug)]
pub struct HaskellGovState {
    /// Raw proposals CBOR (complex structure, decoded on-demand).
    pub proposals_raw: Vec<u8>,
    /// Committee raw CBOR bytes (inner value only, StrictMaybe wrapper stripped).
    pub committee_raw: Option<Vec<u8>>,
    /// Constitution anchor + optional script hash.
    pub constitution: Option<HaskellConstitution>,
    /// Current protocol parameters (decoded from GovState position [3]).
    pub cur_pparams: ProtocolParameters,
    /// Previous protocol parameters (decoded from GovState position [4]).
    pub prev_pparams: ProtocolParameters,
    /// FuturePParams variant tag: 0=NoPParamsUpdate, 1=Definite, 2=Potential.
    pub future_pparams_tag: u8,
    /// Decoded future PParams if the variant carries one.
    pub future_pparams: Option<ProtocolParameters>,
    /// DRep pulsing state raw CBOR.
    pub drep_pulsing_raw: Vec<u8>,
    /// `cgsDRepPulsingState`, decoded. Always `Some` from [`decode_govstate`]
    /// (a pulser that does not decode fails the whole import); `None` only in
    /// hand-built test states, which then carry no pulser.
    ///
    /// [`decode_govstate`]: super::govstate::decode_govstate
    pub drep_pulsing: Option<HaskellDRepPulsingState>,
}

/// `DRepPulsingState` as it is on the wire: always the `DRComplete` form.
///
/// cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`,
/// `Conway/Governance/DRepPulser.hs` L468-472: `encCBOR (DRComplete x y)` is
/// `Rec DRComplete !> To x !> To y`, and the `DRPulsing` arm encodes through
/// `finishDRepPulser` into the same `DRComplete`, so a snapshot never carries
/// a half-pulsed state and the decoder (L488-489) has the single constructor.
#[derive(Debug)]
pub struct HaskellDRepPulsingState {
    // ── `PulsingSnapshot` (DRepPulser.hs L98-103) ───────────────────────────
    /// `psProposals`: the candidate set RATIFY ran over, in OMap order.
    pub ps_proposals: Vec<HaskellGovActionState>,
    /// `psDRepDistr`: DRep voting power, `AlwaysAbstain` and
    /// `AlwaysNoConfidence` included as ordinary keys.
    pub ps_drep_distr: Vec<(HaskellDRep, u64)>,
    /// `psDRepState`: the DRep registry frozen with the pulser.
    pub ps_drep_state: Vec<((u8, Hash28), HaskellDRepState)>,
    /// `psPoolDistr`: pool voting stake.
    pub ps_pool_distr: Vec<(Hash28, u64)>,
    // ── `RatifyState` (Governance/Internal.hs L255-278) ─────────────────────
    /// `rsEnactState`: the enact state AFTER the plan's own enactments.
    pub rs_enact_state: HaskellEnactState,
    /// `rsEnacted`: what enacts at the next boundary, in enactment order.
    pub rs_enacted: Vec<HaskellGovActionState>,
    /// `rsExpired`.
    pub rs_expired: Vec<HaskellGovActionId>,
    /// `rsDelayed`.
    pub rs_delayed: bool,
}

/// `EnactState` (`Governance/Internal.hs` L135-146), seven positional fields.
#[derive(Debug)]
pub struct HaskellEnactState {
    /// `ensCommittee`; `None` is `SNothing`, the no-confidence state.
    pub committee: Option<super::govstate::HaskellCommittee>,
    pub constitution: Option<HaskellConstitution>,
    pub cur_pparams: ProtocolParameters,
    pub prev_pparams: ProtocolParameters,
    pub treasury: u64,
    pub withdrawals: Vec<((u8, Hash28), u64)>,
    pub prev_gov_action_ids: super::govstate::HaskellGovRoots,
}

/// Constitution anchor.
#[derive(Debug)]
pub struct HaskellConstitution {
    pub anchor_url: String,
    pub anchor_hash: Hash32,
    pub script_hash: Option<Hash28>,
}

/// Decoded `GovActionState` from the Haskell `Proposals` CBOR.
///
/// Haskell stores the proposal state as
/// `array(7) [gasId, gasCommitteeVotes, gasDRepVotes, gasStakePoolVotes,
///             gasProposalProcedure, gasProposedIn, gasExpiresAfter]`.
/// We retain the full procedure (deposit/return_addr/gov_action/anchor)
/// plus the three vote maps and the proposed/expires epoch numbers.
///
/// Note: per Haskell, the per-voter `gas*Votes` maps store only
/// `Vote` (`Yes` / `No` / `Abstain`) — the original `VotingProcedure.anchor`
/// is intentionally discarded at the time the vote is recorded into
/// `GovActionState`. dugite's `votes_by_action` map therefore receives
/// `VotingProcedure { vote, anchor: None }` when imported from a Haskell
/// snapshot; the from-genesis path retains anchors so this field still
/// diverges by anchor presence. Tracked separately under #670 follow-up.
#[derive(Debug, Clone)]
pub struct HaskellGovActionState {
    pub gas_id: HaskellGovActionId,
    pub committee_votes: Vec<((u8, Hash28), HaskellVote)>,
    pub drep_votes: Vec<((u8, Hash28), HaskellVote)>,
    pub pool_votes: Vec<(Hash28, HaskellVote)>,
    pub procedure: dugite_primitives::transaction::ProposalProcedure,
    pub proposed_in: EpochNo,
    pub expires_after: EpochNo,
}

/// GovActionId = `array(2) [tx_hash(32), gov_action_index(uint)]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HaskellGovActionId {
    pub tx_hash: Hash32,
    pub index: u64,
}

/// Vote enum: `0 = No`, `1 = Yes`, `2 = Abstain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaskellVote {
    No,
    Yes,
    Abstain,
}
