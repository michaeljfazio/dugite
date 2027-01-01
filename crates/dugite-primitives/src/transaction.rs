use crate::address::Address;
use crate::credentials::Credential;
use crate::dijkstra_params::DijkstraParamUpdate;
use crate::era::Era;
use crate::hash::{
    AuxiliaryDataHash, DatumHash, Hash28, Hash32, PolicyId, ScriptHash, TransactionHash,
};
use crate::time::SlotNo;
use crate::value::{AssetName, Lovelace, Value};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The bytes of a transaction's `ScriptIntegrity`, whose hash the body declares: the redeemers, the
/// datums and the cost models in use. A client is told them with a wrong hash
/// (`expectedScriptIntegrity`, cardano-ledger 12.0.1 `Alonzo/Rules/Utxow.hs` L288).
///
/// Whoever submits the transaction chooses most of them, so a log gets their number only: `Debug`
/// prints no more, in every error that holds them.
#[derive(Clone, PartialEq, Eq)]
pub struct ScriptIntegrityBytes(pub Vec<u8>);

impl std::fmt::Debug for ScriptIntegrityBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes", self.0.len())
    }
}

/// A reference to a specific output from a previous transaction
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TransactionInput {
    pub transaction_id: TransactionHash,
    pub index: u32,
}

impl std::fmt::Display for TransactionInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.transaction_id, self.index)
    }
}

/// Transaction output (Babbage/Conway era - post-Alonzo)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionOutput {
    pub address: Address,
    pub value: Value,
    pub datum: OutputDatum,
    pub script_ref: Option<ScriptRef>,
    /// True when the output was encoded in the legacy Shelley-era array format:
    /// `[address, value]` or `[address, value, datum_hash]`.
    ///
    /// Conway-era transactions may still contain legacy-format outputs for simple
    /// change outputs. When `is_legacy` is true, `encode_transaction_output()`
    /// produces the array encoding rather than the Babbage/Conway map format.
    /// This flag is stored in bincode (no `#[serde(skip)]`) so it survives LSM
    /// round-trips.
    #[serde(default)]
    pub is_legacy: bool,
    /// Raw CBOR encoding of this output (for Plutus script evaluation)
    #[serde(skip)]
    pub raw_cbor: Option<Vec<u8>>,
}

/// How datum is attached to a UTxO
///
/// The `raw_cbor` field on `InlineDatum` stores the exact CBOR bytes of the
/// PlutusData as they appeared on-chain (inside the tag(24) wrapper). This
/// preserves encoding details that cannot round-trip through `PlutusData` alone,
/// such as indefinite-length array notation (0x9f..0xff) for Constr fields and
/// List items. Without it, re-encoding for Plutus script context construction or
/// N2C UTxO responses would produce a different byte string, invalidating any
/// script that hashes the datum.
///
/// `raw_cbor` is serialized to bincode (no `#[serde(skip)]`) so it survives
/// LSM store round-trips. It is `None` only for outputs constructed locally
/// (not received from the wire), in which case `encode_transaction_output()`
/// falls back to a fresh encoding of the parsed `PlutusData`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputDatum {
    None,
    DatumHash(DatumHash),
    /// An inline datum embedded in the output.
    ///
    /// `data` — the parsed Plutus data (used by ledger and Plutus evaluation).
    /// `raw_cbor` — the verbatim CBOR bytes of `data` as received on the wire,
    ///              preserved through LSM storage for byte-exact re-encoding.
    InlineDatum {
        data: PlutusData,
        /// Raw CBOR encoding of `data` as it appeared in the original transaction.
        /// Stored in bincode (not skipped) so LSM round-trips preserve it.
        raw_cbor: Option<Vec<u8>>,
    },
}

/// Reference to a script embedded in a UTxO
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScriptRef {
    /// A native (timelock) reference script.
    ///
    /// Haskell keeps a native script as `MemoBytes`: the decoded tree plus the
    /// exact bytes it was decoded from (`newtype Timelock era = MkTimelock
    /// (MemoBytes (TimelockRaw era))`, cardano-ledger f649f975
    /// `eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:253`). Its hash
    /// is taken over those bytes (`hashScript`, `Core.hs:603-608`), the
    /// reference-script fee and size limits count them (`originalBytesSize`,
    /// `Conway/UTxO.hs:166-170`), and re-encoding the output writes them back
    /// verbatim. A re-encode of `script` differs whenever the wire form was not
    /// canonical, for instance indefinite-length arrays or long-form integers.
    NativeScript {
        script: NativeScript,
        /// The script's original CBOR (the memo bytes), as decoded from the
        /// output or imported from a Haskell ledger snapshot.
        ///
        /// Serialized, so the LSM UTxO store and ledger snapshots keep it,
        /// as with [`OutputDatum::InlineDatum`]'s `raw_cbor`. `None` only for
        /// a script built locally; [`Self::native`] makes one, and every
        /// consumer then falls back to the canonical encoding of `script`.
        raw_cbor: Option<Vec<u8>>,
    },
    PlutusV1(Vec<u8>),
    PlutusV2(Vec<u8>),
    PlutusV3(Vec<u8>),
    /// PlutusV4 (Dijkstra era, language tag 4, hash prefix `\x04`).
    ///
    /// Initial Dijkstra rollout: same wire shape as V3 — `bstr(flat_program)`.
    /// Cost-model slot 3 governs evaluation; the slot is initialised identical
    /// to V3 per upstream (`IntersectMBO/cardano-ledger:eras/dijkstra/impl`).
    /// See issue #475 Phase 5.
    PlutusV4(Vec<u8>),
}

impl ScriptRef {
    /// A native reference script built locally, with no original bytes.
    pub fn native(script: NativeScript) -> Self {
        ScriptRef::NativeScript {
            script,
            raw_cbor: None,
        }
    }
}

/// Native script (multi-sig and time-lock)
///
/// Nesting is unbounded, as in Haskell's `Timelock` / `MultiSig` decoders and
/// `evalTimelock` (cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5,
/// `Allegra/Scripts.hs:235-245` and `:477-496`), so a valid transaction can carry
/// about 5,000 levels at the 16 KiB `maxTxSize`. `Drop`, `Clone`, `PartialEq`,
/// `Debug` and the serde impls are hand-written in [`crate::nested`] so that none of
/// them overflows the native stack; the serde wire format is unchanged from the
/// derived one (the type is bincode-stored in the UTxO set inside `ScriptRef`).
#[derive(Serialize, Deserialize)]
pub enum NativeScript {
    ScriptPubkey(Hash32),
    ScriptAll(#[serde(with = "crate::nested::grow_serde")] Vec<NativeScript>),
    ScriptAny(#[serde(with = "crate::nested::grow_serde")] Vec<NativeScript>),
    /// `RequireMOf m [..]`. The threshold is a signed 64-bit `Int` in the
    /// reference (`TimelockMOf !Int`, cardano-ledger 95b369053fd3
    /// `Allegra/Scripts.hs:194-195`, decoded with `decodeInt`): negative values and
    /// values above the child count are valid scripts, so it is never clamped.
    ScriptNOfK(
        i64,
        #[serde(with = "crate::nested::grow_serde")] Vec<NativeScript>,
    ),
    InvalidBefore(SlotNo),
    InvalidHereafter(SlotNo),
    /// Dijkstra (PV12+) only: native-script tag 6 `RequireGuard` —
    /// composes a credential-based guard inside a native script.
    ///
    /// Wire shape (per `Cardano.Ledger.Dijkstra.Scripts.DijkstraRequireGuard`):
    /// `array(2) [uint 6, credential]` where `credential` is the standard
    /// `[type, hash28]` Conway encoding (0 = key-hash, 1 = script-hash).
    ///
    /// Semantics: this script succeeds iff the named credential is satisfied
    /// by the surrounding tx — either by a matching vkey signature in the
    /// witness set (for `Credential::VerificationKey`) or by a matching
    /// script invocation in the witness set (for `Credential::Script`).
    /// It is the script-level analogue of TxBody key 14 (`guards`) and is
    /// only valid in Dijkstra+ era native scripts.
    ///
    /// See issue #475 Phase 3.5 / cardano-ledger
    /// `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Scripts.hs`
    /// (`DijkstraRequireGuard` constructor, `Sum 6`).
    RequireGuard(Credential),
}

/// Plutus data (arbitrary structured data for smart contracts).
///
/// `Integer` holds an arbitrary-precision signed integer (Haskell `Integer`).
/// Cardano Plutus values are unbounded — real mainnet/preprod blocks routinely
/// contain BigInts > 2^127, so a fixed `i128` cannot represent them and would
/// reject legitimate canonical chain data during block decode. Use `num_bigint::BigInt`.
///
/// The value can nest as deep as the transaction size allows (about 16,000 levels at
/// the 16 KiB `maxTxSize`), as in Haskell, which has no depth limit. `Drop`, `Clone`,
/// `PartialEq`, `Debug` and the serde impls are hand-written in [`crate::nested`] so
/// that none of them overflows the native stack; the serde wire format is unchanged
/// from the derived one (the type is bincode-stored in the UTxO set).
#[derive(Serialize, Deserialize)]
pub enum PlutusData {
    Constr(
        u64,
        #[serde(with = "crate::nested::grow_serde")] Vec<PlutusData>,
    ),
    Map(#[serde(with = "crate::nested::grow_serde")] Vec<(PlutusData, PlutusData)>),
    List(#[serde(with = "crate::nested::grow_serde")] Vec<PlutusData>),
    Integer(num_bigint::BigInt),
    Bytes(Vec<u8>),
}

/// Redeemer purpose
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RedeemerTag {
    Spend,
    Mint,
    Cert,
    Reward,
    Vote,
    Propose,
    /// Dijkstra (PV12+) only: redeemer tag 6 `Guarding`.
    ///
    /// Tags a Plutus script invocation whose purpose is to satisfy a
    /// credential-based guard from TxBody key 14 (`guards`). Per
    /// `Cardano.Ledger.Dijkstra.Scripts.DijkstraPlutusPurpose`
    /// (`DijkstraGuarding`, `Sum 6`).
    ///
    /// See issue #475 Phase 3.5.
    Guarding,
}

/// Redeemer for Plutus script execution
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redeemer {
    pub tag: RedeemerTag,
    pub index: u32,
    pub data: PlutusData,
    pub ex_units: ExUnits,
}

/// Execution units for Plutus script execution
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExUnits {
    pub mem: u64,
    pub steps: u64,
}

/// Certificate for staking operations and governance
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Certificate {
    StakeRegistration(Credential),
    StakeDeregistration(Credential),
    /// Conway-era stake registration with explicit deposit (cert tag 7)
    ConwayStakeRegistration {
        credential: Credential,
        deposit: Lovelace,
    },
    /// Conway-era stake deregistration with explicit refund (cert tag 8)
    ConwayStakeDeregistration {
        credential: Credential,
        refund: Lovelace,
    },
    StakeDelegation {
        credential: Credential,
        pool_hash: Hash28,
    },
    PoolRegistration(PoolParams),
    PoolRetirement {
        pool_hash: Hash28,
        epoch: u64,
    },
    // Conway-era governance certificates
    RegDRep {
        credential: Credential,
        deposit: Lovelace,
        anchor: Option<Anchor>,
    },
    UnregDRep {
        credential: Credential,
        refund: Lovelace,
    },
    UpdateDRep {
        credential: Credential,
        anchor: Option<Anchor>,
    },
    VoteDelegation {
        credential: Credential,
        drep: DRep,
    },
    StakeVoteDelegation {
        credential: Credential,
        pool_hash: Hash28,
        drep: DRep,
    },
    RegStakeDeleg {
        credential: Credential,
        pool_hash: Hash28,
        deposit: Lovelace,
    },
    CommitteeHotAuth {
        cold_credential: Credential,
        hot_credential: Credential,
    },
    CommitteeColdResign {
        cold_credential: Credential,
        anchor: Option<Anchor>,
    },
    /// Combined: register stake + delegate to pool + delegate vote (CIP-1694)
    RegStakeVoteDeleg {
        credential: Credential,
        pool_hash: Hash28,
        drep: DRep,
        deposit: Lovelace,
    },
    /// Combined: register stake + delegate vote (CIP-1694)
    VoteRegDeleg {
        credential: Credential,
        drep: DRep,
        deposit: Lovelace,
    },
    // Pre-Conway legacy certificates
    /// Genesis key delegation (Shelley-era, cert tag 5)
    GenesisKeyDelegation {
        genesis_hash: Hash32,
        genesis_delegate_hash: Hash32,
        vrf_keyhash: Hash32,
    },
    /// Move instantaneous rewards (Shelley-era, cert tag 6)
    MoveInstantaneousRewards {
        /// Source: 0 = Reserves, 1 = Treasury
        source: MIRSource,
        /// Target: either per-credential amounts or transfer to other pot
        target: MIRTarget,
    },
}

/// MIR source pot
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MIRSource {
    Reserves,
    Treasury,
}

/// MIR target
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MIRTarget {
    /// Distribute to specific stake credentials with amounts
    StakeCredentials(Vec<(Credential, i64)>),
    /// Transfer a coin amount to the other accounting pot
    OtherAccountingPot(u64),
}

/// Pre-Conway protocol parameter update proposal (Shelley-Babbage)
/// Contains proposed updates keyed by genesis delegate key hash, targeting a specific epoch
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProposal {
    /// Proposed updates: genesis_delegate_hash -> proposed_params
    pub proposed_updates: Vec<(Hash32, ProtocolParamUpdate)>,
    /// Target epoch for the update
    pub epoch: u64,
}

/// Delegated Representative
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DRep {
    KeyHash(Hash32),
    ScriptHash(ScriptHash),
    Abstain,
    NoConfidence,
}

impl DRep {
    /// Typed-Hash32 credential key for `KeyHash`/`ScriptHash` variants,
    /// matching the encoding produced by `Credential::to_typed_hash32`:
    ///   `[28-byte hash | 0x00 (key) or 0x01 (script) | 0x00 0x00 0x00]`
    ///
    /// All voter lookups against governance state (`drep_distribution_snapshot`,
    /// the live `dreps` map keyed by `credential_to_hash`, the per-action
    /// vote cache) compare against this typed form.  Use this method instead
    /// of `Hash28::to_hash32_padded` for `ScriptHash` — the latter zero-pads
    /// without the discriminator and silently mis-routes script DRep keys.
    ///
    /// Returns `None` for the two pseudo-DReps (`Abstain`/`NoConfidence`),
    /// which are aggregated into separate counters rather than a per-DRep
    /// map.
    pub fn credential_hash32(&self) -> Option<crate::hash::Hash32> {
        match self {
            // DRep::KeyHash already stores the 32-byte form (constructed via
            // `Hash28::to_hash32_padded` at every site — the type byte is 0x00
            // by zero-padding, which matches the key discriminator).
            DRep::KeyHash(h) => Some(*h),
            DRep::ScriptHash(h) => {
                let mut bytes = [0u8; 32];
                bytes[..28].copy_from_slice(h.as_bytes());
                bytes[28] = 0x01;
                Some(crate::hash::Hash::<32>(bytes))
            }
            DRep::Abstain | DRep::NoConfidence => None,
        }
    }
}

/// URL + hash for off-chain metadata
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Anchor {
    pub url: String,
    pub data_hash: Hash32,
}

/// Stake pool parameters
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PoolParams {
    pub operator: Hash28,
    pub vrf_keyhash: Hash32,
    pub pledge: Lovelace,
    pub cost: Lovelace,
    pub margin: Rational,
    pub reward_account: Vec<u8>,
    pub pool_owners: Vec<Hash28>,
    pub relays: Vec<Relay>,
    pub pool_metadata: Option<PoolMetadata>,
    /// The BLS key that the pool votes on endorser blocks with. Dijkstra only, and optional
    /// there: `None` in every other era.
    pub bls_key: Option<PoolBlsKey>,
}

/// `BlsKey` of a pool registration (cardano-ledger-core 12.0.1 `State/StakePool.hs`): both
/// points uncompressed, as they are on the wire.
///
/// The decoder has checked that both are points of their curve and not the point at infinity.
/// It has NOT checked that they are in the prime-order subgroup, nor the proof itself: that is
/// the POOL rule's part.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PoolBlsKey {
    /// A point of G2, [`Self::PUBLIC_KEY_SIZE`] bytes.
    pub public_key: Vec<u8>,
    /// The proof of possession of the secret key: a point of G1,
    /// [`Self::POSSESSION_PROOF_SIZE`] bytes.
    pub possession_proof: Vec<u8>,
}

impl PoolBlsKey {
    pub const PUBLIC_KEY_SIZE: usize = 192;
    pub const POSSESSION_PROOF_SIZE: usize = 96;
}

/// Rational number (for margin)
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rational {
    pub numerator: u64,
    pub denominator: u64,
}

impl Default for Rational {
    fn default() -> Self {
        Rational {
            numerator: 0,
            denominator: 1,
        }
    }
}

impl Rational {
    /// Convert to f64 (for display/logging only — use exact comparison methods for decisions)
    pub fn as_f64(&self) -> f64 {
        if self.denominator == 0 {
            return 0.0;
        }
        self.numerator as f64 / self.denominator as f64
    }

    /// Check if `value_num / value_den >= self` using exact integer cross-multiplication.
    /// Returns false if either denominator is zero.
    ///
    /// Matches Haskell's exact rational comparison for governance thresholds.
    pub fn is_met_by(&self, value_num: u64, value_den: u128) -> bool {
        if self.denominator == 0 || value_den == 0 {
            return false;
        }
        // value_num / value_den >= numerator / denominator
        // ⟺ value_num * denominator >= numerator * value_den
        // The left side fits into a u128. Where the right one does not, it is the larger one.
        (value_num as u128) * (self.denominator as u128)
            >= (self.numerator as u128).saturating_mul(value_den)
    }

    /// Check if this rational is zero.
    pub fn is_zero(&self) -> bool {
        self.numerator == 0
    }

    /// Compare two Rationals: self >= other (exact).
    pub fn ge(&self, other: &Rational) -> bool {
        if self.denominator == 0 || other.denominator == 0 {
            return false;
        }
        (self.numerator as u128) * (other.denominator as u128)
            >= (other.numerator as u128) * (self.denominator as u128)
    }

    /// Compare two Rationals: self > other (exact).
    pub fn gt(&self, other: &Rational) -> bool {
        if self.denominator == 0 || other.denominator == 0 {
            return false;
        }
        (self.numerator as u128) * (other.denominator as u128)
            > (other.numerator as u128) * (self.denominator as u128)
    }
}

/// Pool relay
///
/// `ipv6` holds the SIXTEEN WIRE BYTES, which are not a network-order address:
/// cardano-ledger encodes an `IPv6` as its four `Word32`s in LITTLE-ENDIAN
/// order, so each 4-byte group arrives reversed. Storing them verbatim is
/// deliberate — the N2C re-encode has to round-trip them — so every consumer
/// that wants an ADDRESS must go through [`ipv6_from_ledger_bytes`] rather than
/// reinterpreting the array. Two consumers already got this wrong in different
/// ways (see its docs).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Relay {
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

/// Turn cardano-ledger's on-wire IPv6 bytes into an address.
///
/// cardano-ledger encodes an `IPv6` as its four `Word32`s LITTLE-ENDIAN, so the
/// wire form is the address with each 4-byte group reversed. cardano-node then
/// renders the DECODED value (`instance ToJSON IPv6 where toJSON = toJSON .
/// show`, cardano-ledger-core `Cardano/Ledger/Orphans.hs:44`).
///
/// This lives here, beside the type, because both known consumers got it wrong
/// independently and in opposite directions (#1078): `dump-snapshot` hex-dumped
/// the raw bytes, printing `f804012a2c4191010000000003000000` where
/// cardano-node prints `2a01:4f8:191:412c::3`; and ledger peer discovery
/// dropped IPv6 relays entirely, which was accidentally the safer bug — adding
/// them without this conversion would have dialled a completely different
/// address than the operator registered.
pub fn ipv6_from_ledger_bytes(b: &[u8; 16]) -> std::net::Ipv6Addr {
    let mut be = [0u8; 16];
    for i in 0..4 {
        let w = u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        be[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
    }
    std::net::Ipv6Addr::from(be)
}

/// Pool metadata reference
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PoolMetadata {
    pub url: String,
    /// The bytes on the wire, of any length: Haskell `pmHash :: ByteArray`. The POOL rule, not
    /// the decoder, refuses more than 32.
    pub hash: Vec<u8>,
}

/// Withdrawal from a reward account
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withdrawal {
    pub reward_account: Vec<u8>,
    pub amount: Lovelace,
}

/// Conway governance action
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GovAction {
    ParameterChange {
        prev_action_id: Option<GovActionId>,
        protocol_param_update: Box<ProtocolParamUpdate>,
        policy_hash: Option<ScriptHash>,
    },
    HardForkInitiation {
        prev_action_id: Option<GovActionId>,
        protocol_version: (u64, u64),
    },
    TreasuryWithdrawals {
        withdrawals: BTreeMap<Vec<u8>, Lovelace>,
        policy_hash: Option<ScriptHash>,
    },
    NoConfidence {
        prev_action_id: Option<GovActionId>,
    },
    UpdateCommittee {
        prev_action_id: Option<GovActionId>,
        members_to_remove: Vec<Credential>,
        members_to_add: BTreeMap<Credential, u64>,
        threshold: Rational,
    },
    NewConstitution {
        prev_action_id: Option<GovActionId>,
        constitution: Constitution,
    },
    InfoAction,
}

/// Governance action identifier
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GovActionId {
    pub transaction_id: TransactionHash,
    pub action_index: u32,
}

/// Constitution
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Constitution {
    pub anchor: Anchor,
    pub script_hash: Option<ScriptHash>,
}

/// Governance proposal
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProposalProcedure {
    pub deposit: Lovelace,
    pub return_addr: Vec<u8>,
    pub gov_action: GovAction,
    pub anchor: Anchor,
}

/// Voter
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Voter {
    ConstitutionalCommittee(Credential),
    DRep(Credential),
    StakePool(Hash32),
}

impl Voter {
    /// Order two voters in **ledger** order, matching the Haskell ledger
    /// `Voter` derived `Ord`:
    ///
    /// ```haskell
    /// data Voter
    ///   = CommitteeVoter !(Credential 'HotCommitteeRole)
    ///   | DRepVoter      !(Credential 'DRepRole)
    ///   | StakePoolVoter !(KeyHash 'StakePool)
    ///   deriving (... Ord ...)
    /// ```
    ///
    /// The variant order is the SAME as this enum's derived order
    /// (`CommitteeVoter < DRepVoter < StakePoolVoter`), so the discriminant
    /// rank is unchanged. The difference is the *inner* tie-break: the ledger
    /// `Credential` orders **Script < Key** (see [`Credential::cmp_ledger`]),
    /// whereas this enum's derived `Ord` orders Key < Script. Use this
    /// comparator wherever the ledger `Set Voter` / `Map Voter` `elemAt`
    /// order is observable (the phase-2 `txInfoVotes` map and the
    /// `ConwayVoting` `redeemerPointerInverse` index space). `StakePool`
    /// voters are key-only (no credential type), so they tie-break by the raw
    /// `Hash32` bytes — identical to the derived order.
    ///
    /// Note the wire CBOR tags interleave the credential type
    /// (CommitteeVoter+Key = 0, CommitteeVoter+Script = 1, …), so the CBOR
    /// tag order is NOT this ledger `Set`/`Map` order — the redeemer index
    /// space follows this `Ord`, not the wire tags.
    pub fn cmp_ledger(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        fn rank(v: &Voter) -> u8 {
            match v {
                Voter::ConstitutionalCommittee(_) => 0,
                Voter::DRep(_) => 1,
                Voter::StakePool(_) => 2,
            }
        }
        match rank(self).cmp(&rank(other)) {
            Ordering::Equal => match (self, other) {
                (Voter::ConstitutionalCommittee(a), Voter::ConstitutionalCommittee(b))
                | (Voter::DRep(a), Voter::DRep(b)) => a.cmp_ledger(b),
                (Voter::StakePool(a), Voter::StakePool(b)) => a.cmp(b),
                // Unreachable: equal rank ⇒ same variant.
                _ => Ordering::Equal,
            },
            other_ordering => other_ordering,
        }
    }
}

/// Vote
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Vote {
    No,
    Yes,
    Abstain,
}

/// Voting procedure
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VotingProcedure {
    pub vote: Vote,
    pub anchor: Option<Anchor>,
}

/// Protocol parameter update
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ProtocolParamUpdate {
    pub min_fee_a: Option<u64>,
    pub min_fee_b: Option<u64>,
    pub max_block_body_size: Option<u64>,
    pub max_tx_size: Option<u64>,
    pub max_block_header_size: Option<u64>,
    pub key_deposit: Option<Lovelace>,
    pub pool_deposit: Option<Lovelace>,
    pub e_max: Option<u64>,
    pub n_opt: Option<u64>,
    pub a0: Option<Rational>,
    pub rho: Option<Rational>,
    pub tau: Option<Rational>,
    pub min_pool_cost: Option<Lovelace>,
    pub ada_per_utxo_byte: Option<Lovelace>,
    /// Shelley/Allegra/Mary flat `minUTxOValue` (wire key 15). Alonzo+
    /// proposals never carry this key — see `ProtocolParameters::min_utxo_value`
    /// (issue #919).
    #[serde(default)]
    pub min_utxo_value: Option<Lovelace>,
    pub cost_models: Option<CostModels>,
    pub execution_costs: Option<ExUnitPrices>,
    pub max_tx_ex_units: Option<ExUnits>,
    pub max_block_ex_units: Option<ExUnits>,
    pub max_val_size: Option<u64>,
    pub collateral_percentage: Option<u64>,
    pub max_collateral_inputs: Option<u64>,
    /// Conway `minFeeRefScriptCostPerByte` — `StrictMaybe NonNegativeInterval`
    /// (rational), CBOR map key 33 encoded as tag-30 `[num, den]`.
    pub min_fee_ref_script_cost_per_byte: Option<Rational>,
    /// Decentralisation parameter (d). Deprecated since Babbage.
    pub d: Option<Rational>,
    /// Extra entropy (Shelley `ppExtraEntropy` / nonce, PParamUpdate key 13).
    /// Folded into the epoch nonce: η0 = ηc ⭒ ηh ⭒ extraEntropy. `None` = the
    /// field was absent from this update; `Some(Neutral)` = explicit NeutralNonce;
    /// `Some(Hash(h))` = a concrete entropy nonce. Mainnet set a one-time non-neutral
    /// value effective epoch 259. Removed as a parameter in Conway.
    pub extra_entropy: Option<crate::nonce::Nonce>,
    // Protocol version (used in pre-Conway hard fork proposals)
    pub protocol_version_major: Option<u64>,
    pub protocol_version_minor: Option<u64>,
    // Conway governance parameters
    pub drep_deposit: Option<Lovelace>,
    pub gov_action_deposit: Option<Lovelace>,
    pub gov_action_lifetime: Option<u64>,
    // Governance voting thresholds
    pub dvt_pp_network_group: Option<Rational>,
    pub dvt_pp_economic_group: Option<Rational>,
    pub dvt_pp_technical_group: Option<Rational>,
    pub dvt_pp_gov_group: Option<Rational>,
    pub dvt_hard_fork: Option<Rational>,
    pub dvt_no_confidence: Option<Rational>,
    pub dvt_committee_normal: Option<Rational>,
    pub dvt_committee_no_confidence: Option<Rational>,
    pub dvt_constitution: Option<Rational>,
    pub dvt_treasury_withdrawal: Option<Rational>,
    pub pvt_motion_no_confidence: Option<Rational>,
    pub pvt_committee_normal: Option<Rational>,
    pub pvt_committee_no_confidence: Option<Rational>,
    pub pvt_hard_fork: Option<Rational>,
    pub pvt_pp_security_group: Option<Rational>,
    pub min_committee_size: Option<u64>,
    pub committee_term_limit: Option<u64>,
    pub drep_activity: Option<u64>,

    /// The parameters only Dijkstra has (map keys 34-56).
    pub dijkstra: DijkstraParamUpdate,
}

/// Plutus cost models
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CostModels {
    pub plutus_v1: Option<Vec<i64>>,
    pub plutus_v2: Option<Vec<i64>>,
    pub plutus_v3: Option<Vec<i64>>,
    /// PlutusV4 cost model (CBOR map key 3). `upgradeDijkstraPParams` takes it from the Dijkstra
    /// genesis (cardano-ledger 12.0.1, `Dijkstra/PParams.hs`); no Conway chain has one.
    pub plutus_v4: Option<Vec<i64>>,
    /// Unknown-language cost models (#770): any cost-model map entry whose
    /// language key is not 0–3 (V1–V4). Haskell `CostModels` keeps these in
    /// `_costModelsUnknown :: Map Word8 [Int64]` and `flattenCostModels` folds
    /// the valid (typed) models on top of them, so they survive
    /// `EncCBOR CostModels` (on-chain PPU / active-params CBOR) and
    /// `ToPlutusData CostModels` (the `ChangedParameters` guardrail `Data` a
    /// governance script sees). Keyed by raw `Word8` so iteration is ascending,
    /// matching Haskell's `Map Word8` `toAscList` wire order; the decoders
    /// guarantee keys here are always ≥ 4 (0–3 land in the typed fields), so
    /// emitting the typed entries first then this map preserves the canonical
    /// ascending-key order. Latent today (no key ≥ 4 is on-chain at PV11) —
    /// carried for byte-exact completeness.
    pub unknown_cost_models: std::collections::BTreeMap<u8, Vec<i64>>,
}

impl CostModels {
    /// Encode cost models to CBOR bytes for the uplc evaluator.
    ///
    /// The encoding is a CBOR map keyed by Plutus language version:
    /// `{0: [v1_costs...], 1: [v2_costs...], 2: [v3_costs...], 3: [v4_costs...]}`.
    /// Absent versions are simply omitted from the map.
    pub fn to_cbor(&self) -> Option<Vec<u8>> {
        let has_any = self.plutus_v1.is_some()
            || self.plutus_v2.is_some()
            || self.plutus_v3.is_some()
            || self.plutus_v4.is_some()
            || !self.unknown_cost_models.is_empty();
        if !has_any {
            return None;
        }

        use minicbor::Encoder;
        let mut buf = Vec::with_capacity(4096);
        let mut enc = Encoder::new(&mut buf);

        // Safety: minicbor encoding to Vec<u8> is infallible (cannot fail on memory writes).
        // All expect() calls below use the same "infallible" message for this reason.
        let count = [
            &self.plutus_v1,
            &self.plutus_v2,
            &self.plutus_v3,
            &self.plutus_v4,
        ]
        .iter()
        .filter(|m| m.is_some())
        .count()
            + self.unknown_cost_models.len();
        enc.map(count as u64).expect("infallible: Vec<u8> write");

        if let Some(v1) = &self.plutus_v1 {
            enc.u32(0).expect("infallible: Vec<u8> write");
            enc.array(v1.len() as u64)
                .expect("infallible: Vec<u8> write");
            for cost in v1 {
                enc.i64(*cost).expect("infallible: Vec<u8> write");
            }
        }
        if let Some(v2) = &self.plutus_v2 {
            enc.u32(1).expect("infallible: Vec<u8> write");
            enc.array(v2.len() as u64)
                .expect("infallible: Vec<u8> write");
            for cost in v2 {
                enc.i64(*cost).expect("infallible: Vec<u8> write");
            }
        }
        if let Some(v3) = &self.plutus_v3 {
            enc.u32(2).expect("infallible: Vec<u8> write");
            enc.array(v3.len() as u64)
                .expect("infallible: Vec<u8> write");
            for cost in v3 {
                enc.i64(*cost).expect("infallible: Vec<u8> write");
            }
        }
        if let Some(v4) = &self.plutus_v4 {
            enc.u32(3).expect("infallible: Vec<u8> write");
            enc.array(v4.len() as u64)
                .expect("infallible: Vec<u8> write");
            for cost in v4 {
                enc.i64(*cost).expect("infallible: Vec<u8> write");
            }
        }
        // #770: unknown-language entries (keys ≥ 4), in ascending key order
        // (BTreeMap iteration). Mirrors Haskell `flattenCostModels` folding the
        // typed models on top of `_costModelsUnknown`.
        for (key, costs) in &self.unknown_cost_models {
            enc.u32(u32::from(*key)).expect("infallible: Vec<u8> write");
            enc.array(costs.len() as u64)
                .expect("infallible: Vec<u8> write");
            for cost in costs {
                enc.i64(*cost).expect("infallible: Vec<u8> write");
            }
        }

        Some(buf)
    }
}

/// Execution unit prices
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExUnitPrices {
    pub mem_price: Rational,
    pub step_price: Rational,
}

/// Returns `Era::Conway` as the default era for a transaction.
///
/// Used by `#[serde(default)]` so that deserialized transactions that pre-date
/// the `era` field are treated as Conway — preserving backwards compatibility
/// while still allowing the encoder to select the correct CBOR format.
fn default_era() -> Era {
    Era::Conway
}

/// A complete Cardano transaction (multi-era)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    /// The blake2b-256 hash of the serialized transaction body
    pub hash: crate::hash::TransactionHash,
    /// The ledger era this transaction belongs to.
    ///
    /// Drives era-specific encoding decisions (e.g. tag 258 for sets,
    /// Conway map format for redeemers). Defaults to [`Era::Conway`] so
    /// that legacy deserialized transactions are re-encoded correctly.
    #[serde(default = "default_era")]
    pub era: Era,
    pub body: TransactionBody,
    pub witness_set: TransactionWitnessSet,
    pub is_valid: bool,
    pub auxiliary_data: Option<AuxiliaryData>,
    /// Raw CBOR encoding of this transaction (for Plutus script evaluation)
    #[serde(skip)]
    pub raw_cbor: Option<Vec<u8>>,
    /// Raw CBOR encoding of the transaction body as received on the wire.
    ///
    /// Preserves the exact byte-level encoding of the body map so that the
    /// transaction hash (blake2b-256 of body CBOR) remains valid when the
    /// transaction is included in a forged block.  Without this, re-encoding
    /// from parsed fields may produce different CBOR (different map key
    /// ordering, definite vs indefinite lengths, etc.), invalidating witness
    /// signatures.
    #[serde(skip)]
    pub raw_body_cbor: Option<Vec<u8>>,
    /// Raw CBOR encoding of the transaction witness set as received on the wire.
    ///
    /// Preserves the exact byte-level encoding of the witness set so that it
    /// can be included verbatim in forged blocks.  Re-encoding witnesses from
    /// parsed fields risks producing different CBOR, which would change the
    /// block body hash and cause downstream validation failures.
    #[serde(skip)]
    pub raw_witness_cbor: Option<Vec<u8>>,
}

/// One level of a transaction: a Dijkstra sub-transaction, or the top level.
#[derive(Debug, Clone, Copy)]
pub struct TxLevel<'a> {
    /// The id its outputs are created under.
    pub tx_id: Hash32,
    pub inputs: &'a [TransactionInput],
    pub reference_inputs: &'a [TransactionInput],
    pub outputs: &'a [TransactionOutput],
    pub witness_set: &'a TransactionWitnessSet,
}

impl Transaction {
    /// The sub-transactions, in the order they are applied, then the top level. The top level
    /// alone before Dijkstra.
    pub fn levels(&self) -> impl Iterator<Item = TxLevel<'_>> {
        let subs = if self.era >= Era::Dijkstra {
            &self.body.sub_transactions[..]
        } else {
            &[]
        };
        let top = TxLevel {
            tx_id: self.hash,
            inputs: &self.body.inputs,
            reference_inputs: &self.body.reference_inputs,
            outputs: &self.body.outputs,
            witness_set: &self.witness_set,
        };
        subs.iter()
            .map(move |sub| TxLevel {
                tx_id: sub.tx_id,
                inputs: &sub.inputs,
                reference_inputs: &sub.reference_inputs,
                outputs: &sub.outputs,
                witness_set: &sub.witness_set,
            })
            .chain(std::iter::once(top))
    }

    /// Every input that has to be in the UTxO before the transaction: the spending, reference and
    /// collateral inputs of every level (`allInputsTxBodyF`, cardano-ledger 12.0.1
    /// `Dijkstra/Rules/Utxo.hs:362-370`; Babbage and Conway without the sub-transactions).
    pub fn all_inputs(&self) -> impl Iterator<Item = &TransactionInput> {
        let of_levels = self
            .levels()
            .flat_map(|level| level.inputs.iter().chain(level.reference_inputs));
        of_levels.chain(&self.body.collateral)
    }

    /// The inputs that are gone once the transaction is applied: the spending inputs of every
    /// level, or the collateral of a phase-2-invalid transaction.
    pub fn spent_inputs(&self) -> impl Iterator<Item = &TransactionInput> {
        let of_levels = self
            .levels()
            .filter(|_| self.is_valid)
            .flat_map(|l| l.inputs);
        let collateral = self.body.collateral.iter().filter(|_| !self.is_valid);
        of_levels.chain(collateral)
    }

    /// The outputs the transaction creates: those of every level, each under the id of its level,
    /// or for a phase-2-invalid transaction the collateral return, whose index is the number of
    /// top-level outputs (`mkCollateralTxIn`).
    pub fn created_outputs(&self) -> impl Iterator<Item = (TransactionInput, &TransactionOutput)> {
        let at = |transaction_id, index: usize| TransactionInput {
            transaction_id,
            index: index as u32,
        };
        let of_levels = self
            .levels()
            .filter(|_| self.is_valid)
            .flat_map(move |level| {
                let outputs = level.outputs.iter().enumerate();
                outputs.map(move |(index, output)| (at(level.tx_id, index), output))
            });
        let returned = self
            .body
            .collateral_return
            .iter()
            .filter(|_| !self.is_valid);
        let index = self.body.outputs.len();
        of_levels.chain(returned.map(move |output| (at(self.hash, index), output)))
    }

    /// Create a minimal transaction with only a hash set, used for mempool tracking
    pub fn empty_with_hash(hash: crate::hash::TransactionHash) -> Self {
        Transaction {
            hash,
            era: Era::Conway,
            body: TransactionBody {
                inputs: vec![],
                outputs: vec![],
                fee: crate::value::Lovelace(0),
                ttl: None,
                certificates: vec![],
                withdrawals: std::collections::BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: std::collections::BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: std::collections::BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: BTreeMap::new(),
                guards: vec![],
            },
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
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }
}

/// Transaction body
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionBody {
    pub inputs: Vec<TransactionInput>,
    pub outputs: Vec<TransactionOutput>,
    pub fee: Lovelace,
    pub ttl: Option<SlotNo>,
    pub certificates: Vec<Certificate>,
    pub withdrawals: BTreeMap<Vec<u8>, Lovelace>,
    pub auxiliary_data_hash: Option<AuxiliaryDataHash>,
    pub validity_interval_start: Option<SlotNo>,
    pub mint: BTreeMap<PolicyId, BTreeMap<AssetName, i64>>,
    pub script_data_hash: Option<Hash32>,
    pub collateral: Vec<TransactionInput>,
    pub required_signers: Vec<Hash32>,
    pub network_id: Option<u8>,
    pub collateral_return: Option<TransactionOutput>,
    pub total_collateral: Option<Lovelace>,
    pub reference_inputs: Vec<TransactionInput>,
    // Pre-Conway: update proposals (field 6 in CDDL)
    pub update: Option<UpdateProposal>,
    // Conway governance
    pub voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>>,
    pub proposal_procedures: Vec<ProposalProcedure>,
    pub treasury_value: Option<Lovelace>,
    pub donation: Option<Lovelace>,
    /// Dijkstra (PV12+) only: nested sub-transactions (TxBody key 23).
    ///
    /// Each [`SubTransaction`] is an OMap-keyed entry (TxId → SubTx in the
    /// upstream Haskell) and is applied through the SUBLEDGERS / SUBLEDGER
    /// rule hierarchy (`Cardano.Ledger.Dijkstra.Rules.SubLedgers`). For
    /// every pre-Dijkstra era this list is always empty; the field is
    /// `#[serde(default)]` so older snapshots / JSON without it keep
    /// round-tripping.
    ///
    /// See issue #475 Phase 3.1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sub_transactions: Vec<SubTransaction>,
    /// Dijkstra (PV12+) only: per-account balance interval predicates
    /// (TxBody key 26 — `account_balance_intervals`).
    ///
    /// Keyed by the raw 29-byte `AccountAddress` (`reward_account = bytes`),
    /// exactly like `withdrawals` and `direct_deposits`: Haskell holds
    /// `Map AccountAddress (AccountBalanceInterval era)` (cardano-ledger
    /// 95b369053fd3 `Dijkstra/Scripts.hs` L715-719), so the network is part of
    /// the key. Each entry asserts that the reward-account balance of the listed
    /// stake credential lies within the declared interval at the moment
    /// the tx is applied (UTXO predicate `AccountBalanceOutOfRange`). The
    /// interval is `[lower, upper)` — lower bound inclusive, upper bound
    /// exclusive — matching `Cardano.Ledger.Dijkstra.Scripts.AccountBalanceInterval`.
    /// At least one of `lower` / `upper` MUST be `Some`; the decoder rejects
    /// `[null, null]` and the encoder skips key 26 entirely when the list
    /// is empty (matching Haskell's `Omit null`).
    ///
    /// See issue #475 Phase 3.3 / cardano-ledger
    /// `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/TxBody.hs` (key 26).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account_balance_intervals: Vec<(Vec<u8>, AccountBalanceInterval)>,
    /// Dijkstra (PV12+) only, and only on a top-level transaction: the same predicates, held
    /// against the reward-account balances as they were BEFORE the transaction and its
    /// sub-transactions (TxBody key 27, `starting_account_balance_intervals`).
    ///
    /// cardano-ledger `8af7a3a915`: `dtbrStartingAccountBalanceIntervals ::
    /// AccountBalanceIntervals era` (`Dijkstra/TxBody.hs` L197), decoded at key 27 for `STopTx`
    /// only and refused when empty (L462-470), written after key 26 (L520). ENTITIES checks it
    /// with `validateStartingAccountBalanceIntervals network originalAccounts`
    /// (`Rules/Entities.hs` L288, L502-517).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub starting_account_balance_intervals: Vec<(Vec<u8>, AccountBalanceInterval)>,
    /// Dijkstra only: the guards that the top-level transaction must have, each with the data it
    /// is given (TxBody key 24, `required_top_level_guards`), in the order of the wire. The
    /// decoder refuses an empty map and a repeated credential (`Dijkstra/TxBody.hs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_top_level_guards: Vec<(Credential, Option<PlutusData>)>,
    /// Dijkstra (PV12+) only: direct ADA deposits into reward accounts
    /// (TxBody key 25 — `direct_deposits`).
    ///
    /// This is the **inverse of a withdrawal**: instead of a stake credential
    /// receiving rewards through the epoch-boundary reward distribution
    /// machinery, a Dijkstra tx may directly debit Lovelace from its inputs
    /// and credit it into the named stake credentials' reward-account
    /// balances. The sum of every deposit is consumed from the tx's net
    /// balance (alongside outputs, fees, treasury contributions, etc.).
    ///
    /// Map shape matches `withdrawals` (TxBody key 5):
    /// `BTreeMap<reward_account_bytes, Coin>` where `reward_account_bytes`
    /// is the 29-byte CBOR bstr `network_header | hash28` (`bit 4 of
    /// network_header` set ⇒ script credential).
    ///
    /// Predicate failures:
    /// - `DirectDepositToUnregisteredAccount`: the target credential isn't
    ///   currently in `reward_accounts`. The entire tx is rejected; no UTxO
    ///   or reward-account state has mutated.
    ///
    /// See issue #475 Phase 3.4 / cardano-ledger
    /// `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/TxBody.hs` (key 25)
    /// and `Cardano/Ledger/Dijkstra/Rules.hs` (UTXOS).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub direct_deposits: BTreeMap<Vec<u8>, Lovelace>,
    /// Dijkstra (PV12+) only: credential-based guards (TxBody key 14).
    ///
    /// In Conway, key 14 was `required_signers: set<addr_keyhash>` —
    /// 28-byte key hashes only. In Dijkstra the same key index is
    /// **semantically upgraded** to `guards: OSet (Credential Guard)` per
    /// `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/TxBody.hs`. Each
    /// guard is a stake [`Credential`] (key-hash or script-hash) that the
    /// tx must additionally satisfy, and is checked through the new
    /// Dijkstra witness rule (see `dugite_ledger::eras::dijkstra`).
    ///
    /// Backward compatibility: upstream's `decodeGuards` accepts BOTH the
    /// bare 28-byte key-hash form (legacy Conway shape) and the full
    /// `[type, hash28]` credential form. The bare form decodes to
    /// `Credential::VerificationKey`. Our decoder mirrors this so Dijkstra
    /// tx bodies that carry only key-hash guards round-trip cleanly.
    ///
    /// `required_signers` on this struct is preserved as the in-memory
    /// projection of the *legacy* key-hash subset — it stays populated on
    /// pre-Dijkstra era txs and on Dijkstra txs whose guards happen to be
    /// all key-hashes, so downstream consumers (CLI, mempool, witness
    /// builder) keep working without era branching.
    ///
    /// See issue #475 Phase 3.5.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guards: Vec<Credential>,
}

impl Default for TransactionBody {
    fn default() -> Self {
        TransactionBody {
            inputs: Vec::new(),
            outputs: Vec::new(),
            fee: Lovelace(0),
            ttl: None,
            certificates: Vec::new(),
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: Vec::new(),
            required_signers: Vec::new(),
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: Vec::new(),
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: Vec::new(),
            treasury_value: None,
            donation: None,
            sub_transactions: Vec::new(),
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: Vec::new(),
            direct_deposits: BTreeMap::new(),
            guards: Vec::new(),
        }
    }
}

/// Per-account balance predicate for Dijkstra TxBody key 26
/// (`account_balance_intervals`).
///
/// Wire shape (matches upstream `Cardano.Ledger.Dijkstra.Scripts.AccountBalanceInterval`):
/// a 2-element CBOR array `[lower, upper]` where each element is either a
/// `Coin` (uint) or CBOR `null`, or a bare `Coin` for an exact balance. The Haskell decoder
/// rejects `[null, null]`.
///
/// Semantics:
/// - `lower` is **inclusive** (`Inclusive Coin` in Haskell)
/// - `upper` is **exclusive** (`Exclusive Coin` in Haskell)
/// - `exact` is the whole predicate when it is set, and then both bounds are `None`
///
/// The UTXO predicate is `lower <= balance && balance < upper` (with each
/// half skipped when its bound is `None`). A balance that falls outside the
/// declared interval triggers `AccountBalanceOutOfRange` at apply time.
///
/// Haskell has four constructors (cardano-ledger `8af7a3a915`, `Dijkstra/Scripts.hs`
/// L670-674): `AccountBalanceLowerBound`, `AccountBalanceUpperBound`,
/// `AccountBalanceBothBounds` and `AccountBalanceExact !Coin`. The last is written as the coin
/// alone (L682) and holds when the balance equals it (`Rules/Entities.hs` L460). It is not the
/// same value as `[n, n + 1]`: the two are written differently, so it has a field of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub struct AccountBalanceInterval {
    /// Inclusive lower bound. `None` encodes as CBOR `null` (no floor).
    pub lower: Option<Lovelace>,
    /// Exclusive upper bound. `None` encodes as CBOR `null` (no ceiling).
    pub upper: Option<Lovelace>,
    /// `AccountBalanceExact`: the balance must be this. When set, `lower` and `upper` are
    /// `None` and the value is written as the coin alone.
    #[serde(default)]
    pub exact: Option<Lovelace>,
}

impl AccountBalanceInterval {
    /// Construct an interval with both bounds set.
    pub fn closed_open(lower: Lovelace, upper: Lovelace) -> Self {
        AccountBalanceInterval {
            lower: Some(lower),
            upper: Some(upper),
            exact: None,
        }
    }

    /// Construct an interval with only an inclusive lower bound.
    pub fn at_least(lower: Lovelace) -> Self {
        AccountBalanceInterval {
            lower: Some(lower),
            upper: None,
            exact: None,
        }
    }

    /// Construct an interval with only an exclusive upper bound.
    pub fn below(upper: Lovelace) -> Self {
        AccountBalanceInterval {
            lower: None,
            upper: Some(upper),
            exact: None,
        }
    }

    /// `AccountBalanceExact`: the balance must be exactly `coin`.
    pub fn exactly(coin: Lovelace) -> Self {
        AccountBalanceInterval {
            lower: None,
            upper: None,
            exact: Some(coin),
        }
    }

    /// Check whether the supplied account balance satisfies this interval.
    ///
    /// Returns `true` iff:
    ///   - `lower.is_none() || lower <= balance` AND
    ///   - `upper.is_none() || balance < upper`
    ///
    /// Mirrors the UTXO predicate in
    /// `Cardano.Ledger.Dijkstra.Rules.Utxo` (Phase 3.3 of issue #475).
    ///
    /// An exact balance holds iff the balance equals it (`accountBalanceIntervalContains`,
    /// `Rules/Entities.hs` L455-460: `AccountBalanceExact n -> bal == n`).
    pub fn contains(&self, balance: Lovelace) -> bool {
        if let Some(exact) = self.exact {
            return balance == exact;
        }
        if let Some(lo) = self.lower {
            if balance < lo {
                return false;
            }
        }
        if let Some(hi) = self.upper {
            if balance >= hi {
                return false;
            }
        }
        true
    }

    /// Whether the interval is degenerate (both bounds `None`, and no exact balance).
    ///
    /// The Haskell decoder rejects this case; provided here so callers
    /// constructing intervals in-memory can validate before serialising.
    pub fn is_degenerate(&self) -> bool {
        self.lower.is_none() && self.upper.is_none() && self.exact.is_none()
    }
}

/// Nested sub-transaction (Dijkstra TxBody key 23, `OMap TxId (Tx SubTx era)`).
///
/// Mirrors the FULL upstream `DijkstraSubTxBodyRaw` (18 of the 24
/// `DijkstraTxBodyRaw` fields; a sub-tx structurally cannot carry `fee` /
/// `collateralInputs` / `collateralReturn` / `totalCollateral` — no fee
/// field at all, the parent pays — or `subTransactions`, since sub-txs do
/// not nest) plus the wrapping `DijkstraSubTx`'s own independent witness
/// set and auxiliary data. Oracle-verified against `IntersectMBO/
/// cardano-ledger` pinned SHA `4849c13d6f70e5ab46add9af6e0ec5c537b61f69`
/// (#1010) — `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/TxBody.hs`
/// (key table) and `Tx.hs` lines 88-115 (`DijkstraSubTx { dstBody, dstWits,
/// dstAuxData }`). See the doc comment on
/// `crates::eras::dijkstra::apply_sub_transactions` for the full
/// SUBUTXOW/SUBCERTS/SUBGOV rule-chain context this unblocks.
///
/// **Wire placement**: NOT a block-segwit sibling of the top-level tx.
/// Lives embedded inside the PARENT's own body at TxBody key 23, each
/// entry a plain 3-element record `[body, wits, auxData]` — see
/// `decode_sub_transactions` in `dugite-serialization`.
///
/// Complete `DijkstraSubTxBodyRaw` key table (verbatim field names in
/// parens):
///   - 0  : inputs (`dstbrSpendInputs`) — required
///   - 1  : outputs (`dstbrOutputs`) — required
///   - 3  : ttl (`dstbrVldt` upper)
///   - 4  : certificates (`dstbrCerts`)
///   - 5  : withdrawals (`dstbrWithdrawals`)
///   - 7  : auxiliary_data_hash (`dstbrAuxDataHash`)
///   - 8  : validity_interval_start (`dstbrVldt` lower)
///   - 9  : mint (`dstbrMint`)
///   - 11 : script_data_hash (`dstbrScriptIntegrityHash`)
///   - 14 : guards (`dstbrGuards` — NOT required_signers; Dijkstra removes
///     the classic required-signers field entirely and reuses key 14 for
///     `OSet (Credential Guard)` instead)
///   - 15 : network_id (`dstbrNetworkId`)
///   - 18 : reference_inputs (`dstbrReferenceInputs`)
///   - 19 : voting_procedures (`dstbrVotingProcedures`)
///   - 20 : proposal_procedures (`dstbrProposalProcedures`)
///   - 21 : treasury_value (`dstbrCurrentTreasuryValue`)
///   - 22 : donation (`dstbrTreasuryDonation`)
///   - 24 : required_top_level_guards (`dstbrRequiredTopLevelGuards`)
///   - 25 : direct_deposits (`dstbrDirectDeposits`)
///   - 26 : account_balance_intervals (`dstbrAccountBalanceIntervals`)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SubTransaction {
    /// The TxId this sub-transaction is keyed under inside the parent
    /// TxBody's OMap. Computed as `blake2b_256(raw_sub_body_cbor)` — the
    /// BODY's hash only (never the wrapping `[body,wits,auxData]` record),
    /// matching Cardano's universal TxId-is-body-hash-only convention.
    ///
    /// Populated by the decoder; ignored by the encoder (the key is taken
    /// from this field on the way out, so a round-trip is byte-stable as
    /// long as the underlying body bytes are preserved).
    pub tx_id: Hash32,
    pub inputs: Vec<TransactionInput>,
    pub outputs: Vec<TransactionOutput>,
    pub ttl: Option<SlotNo>,
    #[serde(default)]
    pub certificates: Vec<Certificate>,
    #[serde(default)]
    pub withdrawals: BTreeMap<Vec<u8>, Lovelace>,
    pub validity_interval_start: Option<SlotNo>,
    #[serde(default)]
    pub mint: BTreeMap<PolicyId, BTreeMap<AssetName, i64>>,
    #[serde(default)]
    pub script_data_hash: Option<Hash32>,
    #[serde(default)]
    pub guards: Vec<Credential>,
    #[serde(default)]
    pub network_id: Option<u8>,
    pub reference_inputs: Vec<TransactionInput>,
    #[serde(default)]
    pub voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>>,
    #[serde(default)]
    pub proposal_procedures: Vec<ProposalProcedure>,
    #[serde(default)]
    pub treasury_value: Option<Lovelace>,
    #[serde(default)]
    pub donation: Option<Lovelace>,
    #[serde(default)]
    pub direct_deposits: BTreeMap<Vec<u8>, Lovelace>,
    #[serde(default)]
    pub account_balance_intervals: Vec<(Vec<u8>, AccountBalanceInterval)>,
    /// See [`TransactionBody::required_top_level_guards`].
    #[serde(default)]
    pub required_top_level_guards: Vec<(Credential, Option<PlutusData>)>,
    pub auxiliary_data_hash: Option<AuxiliaryDataHash>,
    /// The sub-tx's OWN independent witness set (`dstWits`) — settles its
    /// OWN spend authorization, never the parent's. Same TYPE as the
    /// top-level `Transaction::witness_set` (Haskell's `TxWits DijkstraEra`
    /// is unparameterized by TopTx/SubTx level), but a genuinely separate
    /// VALUE per sub-tx.
    #[serde(default)]
    pub witness_set: TransactionWitnessSet,
    /// The sub-tx's OWN auxiliary data (`dstAuxData`), independent of the
    /// parent's.
    #[serde(default)]
    pub auxiliary_data: Option<AuxiliaryData>,
    /// Raw CBOR bytes of the sub-tx BODY ONLY (not the wrapping
    /// `[body,wits,auxData]` record), captured at decode time, used for
    /// byte-exact re-encoding and TxId recomputation. `None` when the
    /// sub-tx was constructed in-memory.
    #[serde(default, skip_serializing)]
    pub raw_body_cbor: Option<Vec<u8>>,
    /// Raw CBOR bytes of the sub-tx's own WITNESS SET, captured at decode
    /// time. Haskell hashes a native script over its `originalBytes`
    /// (`hashScript`, `Core.hs`, cardano-ledger 95b369053fd3), so the
    /// witness-set native scripts must be hashed over their original spans
    /// (recovered from this field), never over a re-encode. `None` when the
    /// sub-tx was constructed in-memory; its scripts are then hashed over a
    /// re-encode, but only if the transaction around it has no wire bytes either.
    #[serde(default, skip_serializing)]
    pub raw_witness_cbor: Option<Vec<u8>>,
}

impl SubTransaction {
    /// The sub-transaction as a transaction of its own, with the validity tag of the transaction
    /// it is part of. What only the top level has is empty.
    pub fn as_transaction(&self, is_valid: bool) -> Transaction {
        // The decoder does the same for the top level: a guard that is a key has to sign.
        let signs = |guard: &Credential| match guard {
            Credential::VerificationKey(hash) => Some(hash.to_hash32_padded()),
            Credential::Script(_) => None,
        };
        Transaction {
            hash: self.tx_id,
            era: Era::Dijkstra,
            body: TransactionBody {
                inputs: self.inputs.clone(),
                outputs: self.outputs.clone(),
                ttl: self.ttl,
                certificates: self.certificates.clone(),
                withdrawals: self.withdrawals.clone(),
                auxiliary_data_hash: self.auxiliary_data_hash,
                validity_interval_start: self.validity_interval_start,
                mint: self.mint.clone(),
                script_data_hash: self.script_data_hash,
                required_signers: self.guards.iter().filter_map(signs).collect(),
                network_id: self.network_id,
                reference_inputs: self.reference_inputs.clone(),
                voting_procedures: self.voting_procedures.clone(),
                proposal_procedures: self.proposal_procedures.clone(),
                treasury_value: self.treasury_value,
                donation: self.donation,
                account_balance_intervals: self.account_balance_intervals.clone(),
                direct_deposits: self.direct_deposits.clone(),
                guards: self.guards.clone(),
                required_top_level_guards: self.required_top_level_guards.clone(),
                ..Default::default()
            },
            witness_set: self.witness_set.clone(),
            is_valid,
            auxiliary_data: self.auxiliary_data.clone(),
            raw_cbor: None,
            raw_body_cbor: self.raw_body_cbor.clone(),
            raw_witness_cbor: self.raw_witness_cbor.clone(),
        }
    }
}

/// Transaction witness set
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TransactionWitnessSet {
    pub vkey_witnesses: Vec<VKeyWitness>,
    pub native_scripts: Vec<NativeScript>,
    pub bootstrap_witnesses: Vec<BootstrapWitness>,
    pub plutus_v1_scripts: Vec<Vec<u8>>,
    pub plutus_v2_scripts: Vec<Vec<u8>>,
    pub plutus_v3_scripts: Vec<Vec<u8>>,
    /// Dijkstra only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plutus_v4_scripts: Vec<Vec<u8>>,
    pub plutus_data: Vec<PlutusData>,
    pub redeemers: Vec<Redeemer>,
    /// Raw CBOR bytes of the redeemers from the original transaction.
    /// Preserves the encoding format (map in Conway, array in Alonzo)
    /// which is essential for correct script_data_hash computation.
    /// Captured during deserialisation; None when constructing new
    /// transactions (which use our canonical encoding).
    #[serde(skip)]
    pub raw_redeemers_cbor: Option<Vec<u8>>,
    /// Raw CBOR bytes of the plutus datums from the original transaction.
    /// Preserves encoding details (definite/indefinite-length arrays, etc.)
    /// which affect the script_data_hash.
    #[serde(skip)]
    pub raw_plutus_data_cbor: Option<Vec<u8>>,
    /// Pre-computed script_data_hash captured from the wire-CBOR during
    /// deserialisation. Correctly handles all encoding variants (map/array
    /// redeemers, raw-preserved datums, etc.). When available, validation
    /// uses this instead of re-computing from the parsed structures.
    #[serde(skip)]
    pub original_script_data_hash: Option<crate::hash::Hash32>,
}

/// Verification key witness (signature)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VKeyWitness {
    pub vkey: Vec<u8>,
    pub signature: Vec<u8>,
}

/// Bootstrap witness (Byron)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapWitness {
    pub vkey: Vec<u8>,
    pub signature: Vec<u8>,
    pub chain_code: Vec<u8>,
    pub attributes: Vec<u8>,
}

impl BootstrapWitness {
    /// `bootstrapWitKeyHash`: the Byron address root this witness rebuilds, and
    /// the key `Ord BootstrapWitness` compares on.
    ///
    /// cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5,
    /// `libs/cardano-ledger-core/src/Cardano/Ledger/Keys/Bootstrap.hs`
    /// L108-109 (`compare = comparing bootstrapWitKeyHash`) and L112-140:
    /// `blake2b_224(sha3_256(prefix || key || chain code || attributes))` with
    /// the fixed `prefix = "\131\00\130\00\88\64"`. The chain code and the
    /// attributes are appended as they are, with no length check, exactly as
    /// there.
    pub fn key_hash(&self) -> Hash28 {
        use sha3::{Digest, Sha3_256};
        let mut bytes =
            Vec::with_capacity(6 + self.vkey.len() + self.chain_code.len() + self.attributes.len());
        bytes.extend_from_slice(&[0x83, 0x00, 0x82, 0x00, 0x58, 0x40]);
        bytes.extend_from_slice(&self.vkey);
        bytes.extend_from_slice(&self.chain_code);
        bytes.extend_from_slice(&self.attributes);
        let digest: [u8; 32] = Sha3_256::digest(&bytes).into();
        crate::hash::blake2b_224(&digest)
    }
}

/// Auxiliary data (metadata + scripts)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuxiliaryData {
    pub metadata: BTreeMap<u64, TransactionMetadatum>,
    pub native_scripts: Vec<NativeScript>,
    pub plutus_v1_scripts: Vec<Vec<u8>>,
    pub plutus_v2_scripts: Vec<Vec<u8>>,
    pub plutus_v3_scripts: Vec<Vec<u8>>,
    /// Dijkstra only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plutus_v4_scripts: Vec<Vec<u8>>,
    /// Verbatim CBOR bytes of this auxiliary data object as received on the wire.
    ///
    /// Used to verify the `auxiliary_data_hash` in the transaction body: the hash
    /// must equal `blake2b_256(raw_cbor)`.  When `None`, the hash content check is
    /// skipped (e.g. for locally-constructed transactions or older decoded data).
    ///
    /// Not serialized via bincode (ledger snapshot compatibility).
    #[serde(default, skip_serializing)]
    pub raw_cbor: Option<Vec<u8>>,
}

/// Transaction metadata value
///
/// Nesting is unbounded, as in Haskell's `decodeMetadatum`; see [`PlutusData`] and
/// [`crate::nested`] for how `Drop`, `Clone`, `PartialEq`, `Debug` and serde stay
/// stack-safe.
#[derive(Serialize, Deserialize)]
pub enum TransactionMetadatum {
    Map(
        #[serde(with = "crate::nested::grow_serde")]
        Vec<(TransactionMetadatum, TransactionMetadatum)>,
    ),
    List(#[serde(with = "crate::nested::grow_serde")] Vec<TransactionMetadatum>),
    Int(i128),
    Bytes(Vec<u8>),
    Text(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Hash;

    fn test_tx_hash() -> TransactionHash {
        Hash::from_bytes([0xab; 32])
    }

    // ========== BootstrapWitness::key_hash ==========

    fn bootstrap_witness(chain_code: &[u8], attributes: &[u8]) -> BootstrapWitness {
        BootstrapWitness {
            vkey: vec![0x44; 32],
            signature: vec![0x55; 64],
            chain_code: chain_code.to_vec(),
            attributes: attributes.to_vec(),
        }
    }

    /// Vectors from Python `hashlib`: `blake2b(sha3_256(0x83 00 82 00 58 40 ||
    /// vkey || chain code || attributes), digest_size=28)`.
    #[test]
    fn bootstrap_witness_key_hash_vector() {
        let bw = bootstrap_witness(&[0x66; 32], &[0xa0]);
        assert_eq!(
            bw.key_hash().to_hex(),
            "645598d30f838443b9be0522fa27d92c2a8c97b58419c1b1aacfe9fc"
        );
    }

    /// The key hash is over the plain concatenation (`Keys/Bootstrap.hs`
    /// `bootstrapWitKeyHash`): it does not see where the chain code ends, and
    /// it does not see the signature.
    #[test]
    fn bootstrap_witness_key_hash_is_the_plain_concatenation_and_ignores_the_signature() {
        let mut a = bootstrap_witness(&[0x66; 33], &[]);
        let b = bootstrap_witness(&[0x66; 32], &[0x66]);
        assert_eq!(a.key_hash(), b.key_hash());
        a.signature = vec![0x99; 64];
        assert_eq!(a.key_hash(), b.key_hash());
    }

    // ========== TransactionInput::Display ==========

    #[test]
    fn test_transaction_input_display() {
        let input = TransactionInput {
            transaction_id: test_tx_hash(),
            index: 3,
        };
        let s = input.to_string();
        // Format: "{tx_id}#{index}"
        assert!(s.ends_with("#3"));
        assert!(s.contains("abababab"));
    }

    #[test]
    fn test_transaction_input_display_index_zero() {
        let input = TransactionInput {
            transaction_id: test_tx_hash(),
            index: 0,
        };
        assert!(input.to_string().ends_with("#0"));
    }

    #[test]
    fn test_transaction_input_serde_roundtrip() {
        let input = TransactionInput {
            transaction_id: test_tx_hash(),
            index: 42,
        };
        let json = serde_json::to_string(&input).unwrap();
        let input2: TransactionInput = serde_json::from_str(&json).unwrap();
        assert_eq!(input, input2);
    }

    #[test]
    fn test_transaction_input_ord() {
        let i1 = TransactionInput {
            transaction_id: Hash::from_bytes([0x00; 32]),
            index: 0,
        };
        let i2 = TransactionInput {
            transaction_id: Hash::from_bytes([0x00; 32]),
            index: 1,
        };
        let i3 = TransactionInput {
            transaction_id: Hash::from_bytes([0xff; 32]),
            index: 0,
        };
        assert!(i1 < i2); // same tx_id, different index
        assert!(i1 < i3); // different tx_id
    }

    // ========== Rational ==========

    #[test]
    fn test_rational_default() {
        let r = Rational::default();
        assert_eq!(r.numerator, 0);
        assert_eq!(r.denominator, 1);
    }

    #[test]
    fn test_rational_as_f64_normal() {
        let r = Rational {
            numerator: 1,
            denominator: 2,
        };
        assert!((r.as_f64() - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn test_rational_as_f64_zero_denominator() {
        let r = Rational {
            numerator: 1,
            denominator: 0,
        };
        assert_eq!(r.as_f64(), 0.0);
    }

    #[test]
    fn test_rational_as_f64_zero_numerator() {
        let r = Rational {
            numerator: 0,
            denominator: 100,
        };
        assert_eq!(r.as_f64(), 0.0);
    }

    #[test]
    fn test_rational_is_zero() {
        assert!(Rational {
            numerator: 0,
            denominator: 1
        }
        .is_zero());
        assert!(Rational {
            numerator: 0,
            denominator: 0
        }
        .is_zero());
        assert!(!Rational {
            numerator: 1,
            denominator: 1
        }
        .is_zero());
    }

    #[test]
    fn test_rational_is_met_by_basic() {
        // Threshold: 2/3. Value: 3/4. 3/4 >= 2/3 → true
        let threshold = Rational {
            numerator: 2,
            denominator: 3,
        };
        assert!(threshold.is_met_by(3, 4));
    }

    #[test]
    fn test_rational_is_met_by_exact_equality() {
        // 2/3 >= 2/3 → true
        let threshold = Rational {
            numerator: 2,
            denominator: 3,
        };
        assert!(threshold.is_met_by(2, 3));
    }

    #[test]
    fn test_rational_is_met_by_below_threshold() {
        // Threshold: 2/3. Value: 1/2. 1/2 < 2/3 → false
        let threshold = Rational {
            numerator: 2,
            denominator: 3,
        };
        assert!(!threshold.is_met_by(1, 2));
    }

    #[test]
    fn test_rational_is_met_by_zero_threshold_denominator() {
        let threshold = Rational {
            numerator: 1,
            denominator: 0,
        };
        assert!(!threshold.is_met_by(1, 1));
    }

    #[test]
    fn test_rational_is_met_by_zero_value_denominator() {
        let threshold = Rational {
            numerator: 1,
            denominator: 2,
        };
        assert!(!threshold.is_met_by(1, 0));
    }

    #[test]
    fn test_rational_is_met_by_large_values() {
        // Use values near u64::MAX to exercise u128 cross-multiplication
        let threshold = Rational {
            numerator: u64::MAX,
            denominator: u64::MAX,
        };
        // u64::MAX/u64::MAX == 1/1, and u64::MAX/u64::MAX >= 1/1 → true
        assert!(threshold.is_met_by(u64::MAX, u64::MAX.into()));
        // 1/2 < 1/1 → false
        assert!(!threshold.is_met_by(1, 2));
    }

    #[test]
    fn test_rational_ge() {
        let a = Rational {
            numerator: 3,
            denominator: 4,
        };
        let b = Rational {
            numerator: 2,
            denominator: 3,
        };
        assert!(a.ge(&b)); // 3/4 >= 2/3
        assert!(!b.gt(&a)); // 2/3 is not > 3/4
    }

    #[test]
    fn test_rational_ge_equal() {
        let a = Rational {
            numerator: 1,
            denominator: 2,
        };
        let b = Rational {
            numerator: 2,
            denominator: 4,
        };
        assert!(a.ge(&b)); // 1/2 >= 2/4 (equal)
        assert!(b.ge(&a));
    }

    #[test]
    fn test_rational_gt() {
        let a = Rational {
            numerator: 3,
            denominator: 4,
        };
        let b = Rational {
            numerator: 2,
            denominator: 3,
        };
        assert!(a.gt(&b)); // 3/4 > 2/3
        assert!(!b.gt(&a));
    }

    #[test]
    fn test_rational_gt_equal_is_false() {
        let a = Rational {
            numerator: 1,
            denominator: 2,
        };
        let b = Rational {
            numerator: 1,
            denominator: 2,
        };
        assert!(!a.gt(&b)); // 1/2 is not > 1/2
    }

    #[test]
    fn test_rational_ge_gt_zero_denominator() {
        let a = Rational {
            numerator: 1,
            denominator: 0,
        };
        let b = Rational {
            numerator: 1,
            denominator: 2,
        };
        assert!(!a.ge(&b));
        assert!(!a.gt(&b));
        assert!(!b.ge(&a));
        assert!(!b.gt(&a));
    }

    // ========== CostModels::to_cbor ==========

    #[test]
    fn test_cost_models_to_cbor_all_none() {
        let cm = CostModels::default();
        assert!(cm.to_cbor().is_none());
    }

    #[test]
    fn test_cost_models_to_cbor_v1_only() {
        let cm = CostModels {
            plutus_v1: Some(vec![1, 2, 3]),
            ..Default::default()
        };
        let cbor = cm.to_cbor().expect("should produce CBOR");
        // Decode and verify: should be a map with key 0
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 1);
        assert_eq!(dec.u32().unwrap(), 0); // key for v1
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        assert_eq!(dec.i64().unwrap(), 1);
        assert_eq!(dec.i64().unwrap(), 2);
        assert_eq!(dec.i64().unwrap(), 3);
    }

    #[test]
    fn test_cost_models_to_cbor_all_versions() {
        let cm = CostModels {
            plutus_v1: Some(vec![10]),
            plutus_v2: Some(vec![20]),
            plutus_v3: Some(vec![30]),
            plutus_v4: Some(vec![40]),
            ..Default::default()
        };
        let cbor = cm.to_cbor().expect("should produce CBOR");
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 4);
    }

    #[test]
    fn test_cost_models_to_cbor_v3_only() {
        let cm = CostModels {
            plutus_v3: Some(vec![-1, 0, 100]),
            ..Default::default()
        };
        let cbor = cm.to_cbor().expect("should produce CBOR");
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 1);
        assert_eq!(dec.u32().unwrap(), 2); // key for v3
    }

    /// PlutusV4 cost-model slot encodes at key 3 (Dijkstra; issue #475 Phase 5).
    #[test]
    fn test_cost_models_to_cbor_v4_only() {
        let cm = CostModels {
            plutus_v4: Some(vec![1, 2, 3]),
            ..Default::default()
        };
        let cbor = cm
            .to_cbor()
            .expect("V4-only cost model should produce CBOR");
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 1, "V4-only encoding is map(1)");
        assert_eq!(dec.u32().unwrap(), 3, "PlutusV4 occupies cost-model slot 3");
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        assert_eq!(dec.i64().unwrap(), 1);
        assert_eq!(dec.i64().unwrap(), 2);
        assert_eq!(dec.i64().unwrap(), 3);
    }

    /// All four versions present: map(4) ordered by key 0/1/2/3.
    #[test]
    fn test_cost_models_to_cbor_v1_v2_v3_v4_ordering() {
        let cm = CostModels {
            plutus_v1: Some(vec![1]),
            plutus_v2: Some(vec![2]),
            plutus_v3: Some(vec![3]),
            plutus_v4: Some(vec![4]),
            ..Default::default()
        };
        let cbor = cm.to_cbor().expect("4-version cost model");
        let mut dec = minicbor::Decoder::new(&cbor);
        assert_eq!(dec.map().unwrap().unwrap(), 4);
        // Keys appear in 0, 1, 2, 3 order because `to_cbor` writes them
        // in source order; the V4 slot occupies the last entry.
        for expected_key in 0..=3u32 {
            assert_eq!(dec.u32().unwrap(), expected_key);
            assert_eq!(dec.array().unwrap().unwrap(), 1);
            assert_eq!(dec.i64().unwrap(), (expected_key as i64) + 1);
        }
    }

    /// #770: `to_cbor` includes unknown-language entries (keys ≥ 4) after the
    /// typed keys, in ascending order, preserving signed values — mirroring
    /// Haskell `flattenCostModels`.
    #[test]
    fn test_cost_models_to_cbor_includes_unknown() {
        let cm = CostModels {
            plutus_v1: Some(vec![1]),
            unknown_cost_models: [(7u8, vec![999i64, -1])].into_iter().collect(),
            ..Default::default()
        };
        let cbor = cm.to_cbor().expect("cost models with unknown entry encode");
        let mut dec = minicbor::Decoder::new(&cbor);
        assert_eq!(dec.map().unwrap().unwrap(), 2, "V1 + one unknown lang");
        // key 0 (V1) first.
        assert_eq!(dec.u32().unwrap(), 0);
        assert_eq!(dec.array().unwrap().unwrap(), 1);
        assert_eq!(dec.i64().unwrap(), 1);
        // key 7 (unknown) next, with a negative value preserved.
        assert_eq!(dec.u32().unwrap(), 7);
        assert_eq!(dec.array().unwrap().unwrap(), 2);
        assert_eq!(dec.i64().unwrap(), 999);
        assert_eq!(dec.i64().unwrap(), -1);
    }

    /// #770: a CostModels carrying ONLY unknown entries still encodes (the
    /// `has_any` guard must account for the unknown map).
    #[test]
    fn test_cost_models_to_cbor_unknown_only() {
        let cm = CostModels {
            unknown_cost_models: [(4u8, vec![5i64])].into_iter().collect(),
            ..Default::default()
        };
        let cbor = cm.to_cbor().expect("unknown-only cost models still encode");
        let mut dec = minicbor::Decoder::new(&cbor);
        assert_eq!(dec.map().unwrap().unwrap(), 1);
        assert_eq!(dec.u32().unwrap(), 4);
    }

    // ========== DRep::credential_hash32 ==========

    #[test]
    fn drep_credential_hash32_keyhash_matches_credential_typed_form() {
        use crate::credentials::Credential;
        let raw = [0xaau8; 28];
        let cred = Credential::VerificationKey(crate::hash::Hash28::from_bytes(raw));
        let typed = cred.to_typed_hash32();
        let drep = DRep::KeyHash(crate::hash::Hash28::from_bytes(raw).to_hash32_padded());
        assert_eq!(drep.credential_hash32(), Some(typed));
    }

    #[test]
    fn drep_credential_hash32_scripthash_matches_credential_typed_form() {
        use crate::credentials::Credential;
        let raw = [0xbbu8; 28];
        let cred = Credential::Script(crate::hash::Hash28::from_bytes(raw));
        let typed = cred.to_typed_hash32();
        let drep = DRep::ScriptHash(crate::hash::Hash28::from_bytes(raw));
        // The exact mismatch the bug introduced: padded form omits the
        // discriminator byte.  credential_hash32 must include it.
        let padded = crate::hash::Hash28::from_bytes(raw).to_hash32_padded();
        assert_ne!(typed, padded, "typed and padded must differ for script");
        assert_eq!(drep.credential_hash32(), Some(typed));
        assert_ne!(drep.credential_hash32(), Some(padded));
    }

    #[test]
    fn drep_credential_hash32_distinguishes_key_from_script_with_same_hash() {
        let raw = [0xccu8; 28];
        let key = DRep::KeyHash(crate::hash::Hash28::from_bytes(raw).to_hash32_padded());
        let script = DRep::ScriptHash(crate::hash::Hash28::from_bytes(raw));
        assert_ne!(key.credential_hash32(), script.credential_hash32());
    }

    #[test]
    fn drep_credential_hash32_pseudo_dreps_return_none() {
        assert_eq!(DRep::Abstain.credential_hash32(), None);
        assert_eq!(DRep::NoConfidence.credential_hash32(), None);
    }

    // ========== Transaction::empty_with_hash ==========

    #[test]
    fn test_empty_with_hash() {
        let hash = test_tx_hash();
        let tx = Transaction::empty_with_hash(hash);
        assert_eq!(tx.hash, test_tx_hash());
        assert_eq!(tx.era, Era::Conway);
        assert!(tx.is_valid);
        assert_eq!(tx.body.fee, Lovelace(0));
        assert!(tx.body.inputs.is_empty());
        assert!(tx.body.outputs.is_empty());
        assert!(tx.body.certificates.is_empty());
        assert!(tx.body.withdrawals.is_empty());
        assert!(tx.body.mint.is_empty());
        assert!(tx.body.collateral.is_empty());
        assert!(tx.body.required_signers.is_empty());
        assert!(tx.body.reference_inputs.is_empty());
        assert!(tx.body.voting_procedures.is_empty());
        assert!(tx.body.proposal_procedures.is_empty());
        assert!(tx.auxiliary_data.is_none());
        assert!(tx.raw_cbor.is_none());
        assert!(tx.raw_body_cbor.is_none());
        assert!(tx.raw_witness_cbor.is_none());
        assert!(tx.witness_set.vkey_witnesses.is_empty());
        assert!(tx.witness_set.redeemers.is_empty());
    }

    // ── AccountBalanceInterval (Dijkstra TxBody key 26) ────────────────────

    #[test]
    fn account_balance_interval_closed_open_contains_lower_excludes_upper() {
        let iv = AccountBalanceInterval::closed_open(Lovelace(100), Lovelace(200));
        // Lower bound is inclusive.
        assert!(iv.contains(Lovelace(100)), "lower bound is inclusive");
        // Interior.
        assert!(iv.contains(Lovelace(150)));
        assert!(iv.contains(Lovelace(199)));
        // Upper bound is EXCLUSIVE — matches Haskell `Exclusive Coin`.
        assert!(!iv.contains(Lovelace(200)), "upper bound is exclusive");
        assert!(!iv.contains(Lovelace(99)));
        assert!(!iv.contains(Lovelace(201)));
    }

    #[test]
    fn account_balance_interval_at_least_unbounded_above() {
        let iv = AccountBalanceInterval::at_least(Lovelace(100));
        assert!(iv.contains(Lovelace(100)));
        assert!(iv.contains(Lovelace(u64::MAX)));
        assert!(!iv.contains(Lovelace(99)));
    }

    #[test]
    fn account_balance_interval_below_unbounded_below() {
        let iv = AccountBalanceInterval::below(Lovelace(100));
        assert!(iv.contains(Lovelace(0)));
        assert!(iv.contains(Lovelace(99)));
        assert!(!iv.contains(Lovelace(100)), "100 is excluded by upper");
    }

    #[test]
    fn account_balance_interval_is_degenerate_detects_double_null() {
        // The Haskell decoder rejects [null, null] — we surface it via
        // `is_degenerate` so encoders / validators can catch it before
        // emitting wire bytes that would round-trip to a decode failure.
        let degenerate = AccountBalanceInterval {
            lower: None,
            upper: None,
            exact: None,
        };
        assert!(degenerate.is_degenerate());
        assert!(!AccountBalanceInterval::exactly(Lovelace(0)).is_degenerate());
    }

    /// `AccountBalanceExact n -> bal == n`: only that balance, and zero is a balance.
    #[test]
    fn an_exact_account_balance_holds_for_that_balance_only() {
        let five = AccountBalanceInterval::exactly(Lovelace(5));
        assert!(five.contains(Lovelace(5)));
        assert!(!five.contains(Lovelace(4)));
        assert!(!five.contains(Lovelace(6)));
        let zero = AccountBalanceInterval::exactly(Lovelace(0));
        assert!(zero.contains(Lovelace(0)));
        assert!(!zero.contains(Lovelace(1)));
        // Not the same value as the interval that holds for the same balance.
        assert_ne!(
            five,
            AccountBalanceInterval::closed_open(Lovelace(5), Lovelace(6))
        );
        assert!(!AccountBalanceInterval::at_least(Lovelace(1)).is_degenerate());
        assert!(!AccountBalanceInterval::below(Lovelace(1)).is_degenerate());
        assert!(!AccountBalanceInterval::closed_open(Lovelace(1), Lovelace(2)).is_degenerate());
    }

    #[test]
    fn account_balance_interval_serde_roundtrip() {
        let cases = vec![
            AccountBalanceInterval::closed_open(Lovelace(1), Lovelace(2)),
            AccountBalanceInterval::at_least(Lovelace(123)),
            AccountBalanceInterval::below(Lovelace(456)),
        ];
        for iv in cases {
            let j = serde_json::to_string(&iv).unwrap();
            let round: AccountBalanceInterval = serde_json::from_str(&j).unwrap();
            assert_eq!(iv, round);
        }
    }

    /// cardano-ledger encodes an `IPv6` as four LITTLE-ENDIAN `Word32`s, so the
    /// wire bytes are the address with each 4-byte group reversed.
    ///
    /// The vector is a REAL mainnet relay — the fifth entry of pool
    /// `bcc34d3c45cd3b8770c75c91c3023a9146aa505c4bd5cf094dae9acc` at epoch 212,
    /// which cardano-streamer renders as `2a01:4f8:191:412c::3`. A synthetic
    /// address would not catch this: the bug is a byte ORDER, and a palindromic
    /// or all-zero value is invariant under it.
    #[test]
    fn ipv6_renders_ledger_little_endian_words_as_an_address() {
        let wire: [u8; 16] = [
            0xf8, 0x04, 0x01, 0x2a, 0x2c, 0x41, 0x91, 0x01, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x00,
        ];
        let addr = ipv6_from_ledger_bytes(&wire);
        assert_eq!(addr.to_string(), "2a01:4f8:191:412c::3");

        // Reading the wire bytes as a network-order address must NOT agree, or
        // the vector is order-invariant and the assertion above proves nothing.
        assert_ne!(
            std::net::Ipv6Addr::from(wire).to_string(),
            "2a01:4f8:191:412c::3"
        );

        // Ledger peer discovery builds `"{host}:{port}"` and hands it to
        // `lookup_host`, so a v6 host MUST be bracketed. Unbracketed it does not
        // parse, and the relay is dropped again — the same outcome as the bug,
        // reached a different way, and just as silent.
        let hostport = format!("[{addr}]:3001");
        let sa: std::net::SocketAddr = hostport.parse().expect("bracketed v6 host:port must parse");
        assert_eq!(sa.ip(), std::net::IpAddr::V6(addr));
        assert!(format!("{addr}:3001")
            .parse::<std::net::SocketAddr>()
            .is_err());
    }

    #[test]
    fn a_transaction_of_dijkstra_is_its_sub_transactions_and_then_itself() {
        let id = |b| Hash32::from_bytes([b; 32]);
        let at = |b, index| TransactionInput {
            transaction_id: id(b),
            index,
        };
        let mut tx = Transaction::empty_with_hash(id(9));
        tx.era = Era::Dijkstra;
        let output = TransactionOutput {
            address: crate::address::Address::Byron(crate::address::ByronAddress {
                payload: vec![],
            }),
            value: Value::lovelace(1),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let sub = |n: u8| SubTransaction {
            tx_id: id(n),
            inputs: vec![at(n, 1)],
            reference_inputs: vec![at(n, 2)],
            outputs: vec![output.clone(), output.clone()],
            ..Default::default()
        };
        tx.body.sub_transactions = vec![sub(1), sub(2)];
        tx.body.inputs = vec![at(3, 1)];
        tx.body.collateral = vec![at(3, 3)];
        tx.body.outputs = vec![output.clone()];
        tx.body.collateral_return = Some(output.clone());
        let created = |tx: &Transaction| tx.created_outputs().map(|(at, _)| at).collect::<Vec<_>>();
        let spent = |tx: &Transaction| tx.spent_inputs().cloned().collect::<Vec<_>>();

        assert_eq!(spent(&tx), [at(1, 1), at(2, 1), at(3, 1)]);
        let of_subs = [at(1, 0), at(1, 1), at(2, 0), at(2, 1)];
        assert_eq!(created(&tx), [&of_subs[..], &[at(9, 0)]].concat());
        let all: Vec<_> = tx.all_inputs().cloned().collect();
        let of_subs = [at(1, 1), at(1, 2), at(2, 1), at(2, 2)];
        assert_eq!(all, [&of_subs[..], &[at(3, 1), at(3, 3)]].concat());

        tx.is_valid = false;
        assert_eq!(spent(&tx), [at(3, 3)]);
        assert_eq!(created(&tx), [at(9, 1)]);

        tx.is_valid = true;
        tx.era = Era::Conway;
        assert_eq!(spent(&tx), [at(3, 1)]);
        assert_eq!(created(&tx), [at(9, 0)]);
    }
}
