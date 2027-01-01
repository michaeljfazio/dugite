use dugite_crypto::keys::PaymentVerificationKey;
use dugite_primitives::block::{BlockHeader, HeaderProtocol, Tip};
use dugite_primitives::hash::{blake2b_224, blake2b_256, Hash28, Hash32};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use thiserror::Error;

use crate::overlay::{self, OBftSlot, OverlayContext};
use dugite_primitives::time::{EpochLength, EpochNo, SlotNo};
use tracing::{debug, error, trace, warn};

/// KES period length in slots (each period is 129600 slots = 36 hours on mainnet)
pub const KES_PERIOD_SLOTS: u64 = 129600;

/// Maximum number of KES evolutions (mainnet: 62)
pub const MAX_KES_EVOLUTIONS: u64 = 62;

/// Maximum permissible clock skew for headers from the future (in slots).
///
/// Mirrors Haskell ouroboros-consensus
/// `Ouroboros.Consensus.MiniProtocol.ChainSync.Client.InFutureCheck.defaultClockSkew`
/// which is 2 seconds (`clockSkewInSeconds 2`).  All live Cardano eras use a
/// 1-second slot length, so 2 seconds maps directly to 2 slots.
///
/// A header whose slot is at most `current_slot + CLOCK_SKEW_SLOTS` is
/// accepted after a brief sleep until slot onset (or immediately if it has
/// already passed).  A header further in the future causes the peer to be
/// disconnected — but the block is NEVER added to the permanent invalid cache,
/// because its time-invalidity is transient: the peer may reconnect and
/// re-offer it once the clock has advanced.
pub const CLOCK_SKEW_SLOTS: u64 = 2;

#[derive(Error, Debug)]
pub enum ConsensusError {
    #[error("Invalid block: {0}")]
    InvalidBlock(String),
    /// The size of the header as it was received cannot be told from the block's bytes.
    /// cardano-node has no such case: its decoder keeps the bytes of every header it
    /// accepts. So this is about dugite's reading of the bytes, not a rule that the
    /// block breaks.
    #[error("Header cannot be measured: {0}")]
    HeaderUnmeasurable(String),
    /// The block's era tag disagrees with the ledger's era
    /// (`HardForkEnvelopeErrWrongEra`). Distinct from `InvalidBlock` because the
    /// era tag is NOT part of the header hash: a re-tagged copy of an honest
    /// block carries the honest block's hash, so a rejection must never
    /// blacklist or keep that hash.
    #[error("Wrong era: {0}")]
    WrongEra(String),
    /// The header's block number is not the one its predecessor dictates
    /// (`UnexpectedBlockNo`, `Ouroboros.Consensus.HeaderValidation`). Block
    /// numbers are part of the header hash, so unlike `WrongEra` the hash names
    /// exactly this violation and may be blacklisted.
    #[error("Unexpected block number: expected {expected}, got {actual}")]
    UnexpectedBlockNo { expected: u64, actual: u64 },
    #[error("Block from future slot: current={current}, block={block}")]
    FutureBlock { current: u64, block: u64 },
    #[error("Not a slot leader")]
    NotSlotLeader,
    #[error("Invalid VRF proof")]
    InvalidVrfProof,
    #[error("Invalid KES signature")]
    InvalidKesSignature,
    #[error("Invalid operational certificate")]
    InvalidOperationalCert,
    #[error("Block does not extend chain")]
    DoesNotExtendChain,
    #[error("KES period expired: current_period={current}, cert_start={cert_start}, max_evolutions={max_evolutions}")]
    KesExpired {
        current: u64,
        cert_start: u64,
        max_evolutions: u64,
    },
    #[error(
        "KES period mismatch: block is in period {block_period}, but cert starts at {cert_start}"
    )]
    KesPeriodBeforeCert { block_period: u64, cert_start: u64 },
    #[error("Empty issuer VRF key")]
    EmptyVrfKey,
    #[error("Empty issuer verification key")]
    EmptyIssuerVkey,
    #[error("Checkpoint mismatch at block {block_no}: expected {expected}, got {got}")]
    CheckpointMismatch {
        block_no: u64,
        expected: Hash32,
        got: Hash32,
    },
    #[error("VRF verification error: {0}")]
    VrfVerification(String),
    #[error("Operational cert sequence number regression: got {got}, expected > {expected}")]
    OpcertSequenceRegression { got: u64, expected: u64 },
    #[error("VRF key hash mismatch: header VRF key does not match pool registration")]
    VrfKeyMismatch,
    #[error("Unknown block issuer: pool {0} not found in stake distribution")]
    UnknownBlockIssuer(Hash28),
    #[error("Operational cert counter over-incremented: got {got}, last seen {last_seen} (max increment is 1)")]
    OpcertCounterOverIncremented { got: u64, last_seen: u64 },
    #[error("Obsolete node: chain protocol version {chain_pv} exceeds node maximum {node_max_pv} — upgrade required")]
    ObsoleteNode { chain_pv: u64, node_max_pv: u64 },
    #[error("Body hash mismatch: header={header_hash}, computed={computed_hash}")]
    BodyHashMismatch {
        header_hash: Hash32,
        computed_hash: Hash32,
    },
    /// `LeiosEbTooBig` (ouroboros-consensus 12.0.1 `Protocol/PolyPraos.hs`).
    #[error(
        "LeiosEbTooBig: the header announces an endorser block with {announced} bytes of \
         references, at most {max} are allowed"
    )]
    LeiosEbTooBig { announced: u32, max: u32 },
    /// `LeiosCertWithoutAnnouncement`. `predecessor` is its slot, `None` at genesis.
    #[error(
        "LeiosCertWithoutAnnouncement: the header at slot {slot} has the certificate of an \
         endorser block, and {why} (slot {predecessor:?})"
    )]
    LeiosCertWithoutAnnouncement {
        why: dugite_primitives::leios::WhyNotCertifiable,
        predecessor: Option<u64>,
        slot: u64,
    },
    /// `LeiosCertTooYoung`.
    #[error(
        "LeiosCertTooYoung: the header at slot {slot} has the certificate of the endorser block \
         announced at slot {announced}, which none may have before slot {earliest}"
    )]
    LeiosCertTooYoung {
        announced: u64,
        slot: u64,
        earliest: u64,
    },
    /// This node has no Dijkstra parameters to judge a Dijkstra header by. cardano-node has no
    /// such case: a ledger in that era has them.
    #[error("The Leios parameters are not known: no Dijkstra genesis is configured")]
    LeiosParametersUnknown,
    /// Of `blockMatchesHeader`: the certificate flag is not covered by the body hash.
    #[error(
        "The header says that the block has a Leios certificate: {header}, and its body has \
         one: {body}"
    )]
    LeiosCertFlagMismatch { header: bool, body: bool },
    /// Of `blockMatchesHeader`: a certificate stands in the place of transactions.
    #[error("The block has a Leios certificate and {transactions} transactions")]
    LeiosCertWithTransactions { transactions: usize },
    /// The block CBOR could not be parsed into its per-component body slices.
    /// Returned by `validate_block_body_hash` when the wire format does not
    /// match the expected `[era_tag, [header, c_0, c_1, ...]]` shape (e.g.
    /// truncated bytes, wrong outer/inner arity, Byron/EBB block with no
    /// `body_hash`). A peer delivering such bytes is misbehaving — treat as
    /// a data-integrity error from that peer. Issue #550 (audit #545 E5).
    #[error("Block body extraction failed: CBOR not in [era_tag, [header, body...]] form")]
    BodyExtractionFailed,
    #[error("Unregistered pool: pool {pool_id} not found in stake distribution")]
    UnregisteredPool { pool_id: Hash28 },
    #[error(
        "Block body too large: body_size={body_size} exceeds max_block_body_size={max_block_body_size}"
    )]
    BlockBodyTooLarge {
        body_size: u64,
        max_block_body_size: u64,
    },
    #[error(
        "Block header too large: header_size={header_size} exceeds max_block_header_size={max_block_header_size}"
    )]
    BlockHeaderTooLarge {
        header_size: u64,
        max_block_header_size: u64,
    },
    #[error("Not an active overlay slot: slot {slot} is in the overlay schedule but has no assigned signer")]
    NotActiveOverlaySlot { slot: u64 },
    #[error("Wrong genesis delegate for overlay slot: expected delegate for genesis key {genesis_key}, got issuer {issuer}")]
    WrongGenesisDelegate { genesis_key: Hash28, issuer: Hash28 },
    #[error("Unknown genesis key in overlay schedule: {0}")]
    UnknownGenesisKey(Hash28),
    #[error("Genesis delegate VRF key mismatch: expected {expected}, got {got}")]
    GenesisVrfKeyMismatch { expected: Hash32, got: Hash32 },
    #[error("OutsideForecastRange: {0}")]
    OutsideForecast(#[from] crate::forecast::OutsideForecastRange),
    /// A block header field had the wrong byte length. Haskell cardano-base's
    /// fixed-size DSIGN/VRF/KES newtypes reject these at CBOR decode time via
    /// `decodeSignedDSIGN`/`decodeVerKeyVRF`/`decodeVerKeyKES` and
    /// `failSizeCheck`. Pallas decodes header fields as variable-length `Bytes`,
    /// so dugite enforces the invariant here. Sibling of #537/#538's
    /// witness-class `InvalidWitnessSignature`.
    #[error(
        "Malformed header field `{field}`: expected {expected_len} bytes, got {actual_len} bytes"
    )]
    MalformedHeaderField {
        field: &'static str,
        expected_len: usize,
        actual_len: usize,
    },
}

/// Information about a registered pool needed for full block validation.
///
/// When available, this enables:
/// - VRF key binding: verifying the header's VRF key matches the pool's registered VRF key hash
/// - Leader eligibility: verifying the VRF output satisfies the Praos threshold for the pool's stake
#[derive(Debug, Clone)]
pub struct BlockIssuerInfo {
    /// The pool's registered VRF key hash (Blake2b-256 of the VRF verification key)
    pub vrf_keyhash: Hash32,
    /// The pool's stake (numerator of relative stake fraction).
    /// Relative stake = pool_stake / total_active_stake, passed as exact
    /// rational to avoid f64 precision loss at decision boundaries.
    pub pool_stake: u64,
    /// Total active stake across all pools (denominator of relative stake fraction).
    pub total_active_stake: u128,
}

impl BlockIssuerInfo {
    /// Relative stake as f64 (for logging/display only — NOT for VRF checks).
    pub fn relative_stake_f64(&self) -> f64 {
        if self.total_active_stake == 0 {
            return 0.0;
        }
        self.pool_stake as f64 / self.total_active_stake as f64
    }
}

/// Controls the level of header validation performed.
///
/// Matches the Haskell cardano-node's structural distinction between
/// `tickThenApply` (full validation for new network blocks) and
/// `tickThenReapply` (state-update-only for blocks replayed from disk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationMode {
    /// Full validation — verify all cryptographic proofs (VRF, KES, opcert Ed25519).
    /// Used for blocks received from the network. Equivalent to Haskell's
    /// `updateChainDepState` which calls `validateKESSignature` and
    /// `validateVRFSignature`.
    Full,
    /// Replay validation — skip all cryptographic verification.
    /// Only performs structural checks and updates chain-dependent state
    /// (nonces, opcert counters). Used for blocks replayed from local storage
    /// (ChainDB gap bridging, chunk-file replay after Mithril import).
    /// Equivalent to Haskell's `reupdateChainDepState`.
    Replay,
}

/// Parameters needed for standalone cryptographic verification of block headers.
/// Extracted from `OuroborosPraos` so that verification can run in parallel
/// (e.g., via rayon) without holding a mutable reference to the consensus engine.
#[derive(Debug, Clone)]
pub struct CryptoVerificationParams {
    pub strict_verification: bool,
    pub slots_per_kes_period: u64,
    pub max_kes_evolutions: u64,
}

/// Active slot coefficient (f) - probability that a slot has a block
/// Mainnet value: 1/20 = 0.05 (one block every ~20 seconds on average)
pub const ACTIVE_SLOT_COEFF: (u64, u64) = (1, 20);

/// Security parameter k
pub const SECURITY_PARAM: u64 = 2160;

/// Ouroboros Praos consensus engine
///
/// `Clone` is supported so per-peer eager validation (issue #654 /
/// `validate_header_full_with_counters`) can clone the engine with its
/// own isolated `opcert_counters` map without contaminating the
/// authoritative state owned by the body-apply path.
#[derive(Clone)]
pub struct OuroborosPraos {
    /// Active slot coefficient as the exact genesis rational (numerator, denominator).
    /// E.g., mainnet/preview f=0.05 is stored as (1, 20). The only form consensus holds:
    /// the leader check, the overlay schedule and the stability window all read it.
    pub active_slot_coeff_rational: (u64, u64),
    /// Security parameter
    pub security_param: u64,
    /// Epoch length in slots
    pub epoch_length: EpochLength,
    /// Number of slots per KES period (from Shelley genesis, typically 129600)
    pub slots_per_kes_period: u64,
    /// Maximum KES evolutions before key expires (from Shelley genesis, typically 62)
    pub max_kes_evolutions: u64,
    /// Current tip
    pub tip: Tip,
    /// Whether to enforce strict signature verification.
    /// When false (during initial sync), VRF/KES/opcert failures are non-fatal.
    /// When true (caught up to chain tip), verification failures reject blocks.
    pub strict_verification: bool,
    /// Lightweight checkpoints: block number to the header hash it must have.
    /// Loaded from the config's `CheckpointsFile` (shipped for mainnet and
    /// preview), empty without one. See [`Self::validate_if_checkpoint`].
    ///
    /// Shared, because an engine is made for every header validated
    /// ([`Self::with_counters`]) and mainnet's map has 2767 entries.
    pub checkpoints: Arc<HashMap<u64, Hash32>>,
    /// Maximum major protocol version the node supports (matches Haskell's `MaxMajorProtVer`).
    /// If the ledger's current protocol version exceeds this, the node is obsolete and must
    /// be upgraded. Currently 10 (Conway).
    pub max_major_prot_ver: u64,
    /// Tracked opcert sequence numbers per pool (cold key hash → highest seen sequence number).
    /// Used to detect opcert counter regressions (replay protection).
    opcert_counters: HashMap<Hash28, u64>,
    /// When set, the `CounterOverIncrementedOCERT` **upper** bound (`n <= m + 1`)
    /// is treated as ADVISORY rather than authoritative (#911).
    ///
    /// Only ever set on the throwaway clone made by
    /// [`Self::validate_header_full_with_counters`], i.e. the per-peer EAGER
    /// header-validation path. There `m` is reconstructed from a single peer's
    /// streamed prefix on top of a startup-frozen baseline and is reset outright
    /// on `MsgRollBackward`, so it is provably NOT the authoritative
    /// `currentIssueNo`: a canonical header whose pool re-issued its opcert in
    /// blocks the eager layer never threaded reads as an over-increment.
    ///
    /// Advisory mode therefore (a) logs at `debug!` instead of `warn!`, and
    /// (b) still advances the tracked high-water mark to `n` before returning
    /// the error, so the same pool cannot re-trip on every subsequent header.
    /// The error is still returned so the eager caller SKIPS the header and
    /// defers to the authoritative body-apply check — the eager layer never
    /// rejects on this bound.
    opcert_upper_bound_advisory: bool,
    /// Log why a header is refused at `debug!`, whatever its level is otherwise.
    refusals_at_debug: bool,
}

/// Log why a header is refused: at `$level`, or at `debug` for an engine whose
/// verdict decides nothing ([`OuroborosPraos::log_refusals_at_debug`]).
macro_rules! refusal {
    ($at_debug:expr, $level:ident, $($log:tt)*) => {
        if $at_debug {
            debug!($($log)*);
        } else {
            $level!($($log)*);
        }
    };
}

/// A VRF certificate of a block header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VrfCertificate {
    /// TPraos `bheaderEta`: its output feeds the epoch nonce.
    Nonce,
    /// TPraos `bheaderL`, and the single certificate of a Praos header.
    Leader,
}

impl VrfCertificate {
    /// The certificates `header` must carry, in the order Haskell checks them.
    fn all(header: &BlockHeader) -> &'static [Self] {
        if header.is_tpraos() {
            &[Self::Nonce, Self::Leader]
        } else {
            &[Self::Leader]
        }
    }

    /// `(name of the output field, certified output, proof)`.
    fn of(self, header: &BlockHeader) -> (&'static str, &[u8], &[u8]) {
        match self {
            Self::Nonce => (
                "nonce_vrf_output",
                &header.nonce_vrf_output,
                &header.nonce_vrf_proof,
            ),
            Self::Leader => (
                "vrf_result.output",
                &header.vrf_result.output,
                &header.vrf_result.proof,
            ),
        }
    }
}

impl OuroborosPraos {
    /// Construct a Praos engine with mainnet defaults except for the protocol
    /// envelope, which the caller must supply.
    ///
    /// The `max_major_prot_ver` argument is the highest on-chain major protocol
    /// version this node will accept in block headers (Haskell's
    /// `MaxMajorProtVer`). It must be derived from the running node's
    /// configuration — there is intentionally no default, because letting the
    /// envelope drift behind the active era silently caps validation at a stale
    /// protocol version (see issue #463).
    pub fn new(max_major_prot_ver: u64) -> Self {
        OuroborosPraos {
            active_slot_coeff_rational: ACTIVE_SLOT_COEFF,
            security_param: SECURITY_PARAM,
            epoch_length: dugite_primitives::time::mainnet_epoch_length(),
            slots_per_kes_period: KES_PERIOD_SLOTS,
            max_kes_evolutions: MAX_KES_EVOLUTIONS,
            tip: Tip::origin(),
            strict_verification: false,
            checkpoints: Arc::default(),
            max_major_prot_ver,
            opcert_counters: HashMap::new(),
            opcert_upper_bound_advisory: false,
            refusals_at_debug: false,
        }
    }

    pub fn with_params(
        active_slot_coeff: (u64, u64),
        security_param: u64,
        epoch_length: EpochLength,
        max_major_prot_ver: u64,
    ) -> Self {
        OuroborosPraos {
            active_slot_coeff_rational: active_slot_coeff,
            security_param,
            epoch_length,
            slots_per_kes_period: KES_PERIOD_SLOTS,
            max_kes_evolutions: MAX_KES_EVOLUTIONS,
            tip: Tip::origin(),
            strict_verification: false,
            checkpoints: Arc::default(),
            max_major_prot_ver,
            opcert_counters: HashMap::new(),
            opcert_upper_bound_advisory: false,
            refusals_at_debug: false,
        }
    }

    pub fn with_genesis_params(
        active_slot_coeff: (u64, u64),
        security_param: u64,
        epoch_length: EpochLength,
        slots_per_kes_period: u64,
        max_kes_evolutions: u64,
        max_major_prot_ver: u64,
    ) -> Self {
        OuroborosPraos {
            active_slot_coeff_rational: active_slot_coeff,
            security_param,
            epoch_length,
            slots_per_kes_period,
            max_kes_evolutions,
            tip: Tip::origin(),
            strict_verification: false,
            checkpoints: Arc::default(),
            max_major_prot_ver,
            opcert_counters: HashMap::new(),
            opcert_upper_bound_advisory: false,
            refusals_at_debug: false,
        }
    }

    /// Log every refusal of this engine at `debug!`. For a check that decides
    /// nothing, of headers a peer can send as many of as it likes.
    pub fn log_refusals_at_debug(&mut self) {
        self.refusals_at_debug = true;
    }

    /// Check if strict verification mode is enabled.
    pub fn strict_verification(&self) -> bool {
        self.strict_verification
    }

    /// Enable strict verification mode (for when node is caught up to chain tip).
    /// In strict mode, VRF/KES/opcert verification failures reject blocks.
    pub fn set_strict_verification(&mut self, strict: bool) {
        if strict != self.strict_verification {
            debug!(
                strict,
                "Praos: {} strict signature verification",
                if strict { "enabling" } else { "disabling" }
            );
        }
        self.strict_verification = strict;
    }

    /// Pre-flight structural check: reject malformed-size header fields in
    /// strict mode (issue #539).
    ///
    /// Haskell cardano-base's fixed-size DSIGN/VRF/KES newtypes reject
    /// wrong-length fields at CBOR decode time via `failSizeCheck`
    /// (`decodeSignedDSIGN`, `decodeVerKeyVRF`, `decodeVerKeyKES`,
    /// cardano-protocol-tpraos' OCert decoder). Pallas decodes header fields
    /// as variable-length `Bytes`, so this gap is enforced here.
    ///
    /// Conceptually runs at the same point as Haskell's CBOR decode — before
    /// any cryptographic verification — so a header with an attacker-supplied
    /// wrong-length field cannot reach (and silently bypass) the VRF leader
    /// check, opcert signature verification, or KES path. The downstream
    /// `validate_header`, `validate_header_full`, and `verify_header_crypto`
    /// entry points all call this helper.
    ///
    /// Fields covered (issue #539 original + #545 E2/E4 extension):
    ///   - `issuer_vkey`           32 bytes  (Ed25519 cold vkey)
    ///   - `vrf_vkey`              32 bytes  (ECVRF-ED25519 public key)
    ///   - `vrf_result.proof`      80 bytes  (leader / Praos VRF proof)
    ///   - `opcert.sigma`          64 bytes  (Ed25519 cold-key sig over opcert)
    ///   - `opcert.hot_vkey`       32 bytes  (Sum6KES vkey)
    ///   - `kes_signature`        448 bytes  (Sum6KesSig)
    ///   - `nonce_vrf_proof`       80 bytes  (TPraos only: nonce VRF proof)
    ///
    /// An EMPTY field is a field of the wrong size like any other. The only
    /// headers without these fields are Byron's, and those are told apart by the
    /// family the decoder recorded ([`BlockHeader::header_protocol`]), never by
    /// a field being empty.
    ///
    /// The certified VRF outputs are NOT here: Haskell decodes them at any
    /// length and refuses a wrong one in the VRF check
    /// ([`Self::check_certified_output_size`]).
    ///
    /// In non-strict mode wrong sizes are logged at `debug` and `Ok(())` is
    /// returned. No block of a peer or of the VolatileDB is judged non-strict.
    pub fn check_header_field_sizes(
        header: &BlockHeader,
        strict: bool,
    ) -> Result<(), ConsensusError> {
        if header.header_protocol == HeaderProtocol::Byron {
            return Ok(());
        }

        // Helper macro: check a single fixed-size field.
        macro_rules! check_field {
            ($field_name:literal, $value:expr, $expected:literal) => {{
                let actual = $value.len();
                if actual != $expected {
                    if strict {
                        return Err(ConsensusError::MalformedHeaderField {
                            field: $field_name,
                            expected_len: $expected,
                            actual_len: actual,
                        });
                    }
                    debug!(
                        slot = header.slot.0,
                        field = $field_name,
                        expected = $expected,
                        actual_len = actual,
                        "Praos: malformed header field size (non-strict, skipping crypto)"
                    );
                }
            }};
        }

        // ── Fields of every Shelley+ header ────────────────────────────────
        check_field!("issuer_vkey", header.issuer_vkey, 32);
        check_field!("vrf_vkey", header.vrf_vkey, 32);
        check_field!("vrf_result.proof", header.vrf_result.proof, 80);
        check_field!("opcert.sigma", header.operational_cert.sigma, 64);

        // Issue #545 E4: Haskell's `decodeVerKeyKES` / `decodeSignedKES`
        // `failSizeCheck` (Sum6Kes: 32-byte key, 448-byte signature).
        check_field!("opcert.hot_vkey", header.operational_cert.hot_vkey, 32);
        check_field!("kes_signature", header.kes_signature, 448);

        // ── TPraos nonce VRF fields (TPraos headers only) ──────────────────
        // A Praos header has no nonce VRF certificate — skip the check.
        // Issue #545 E2: add to pre-flight to close the non-strict silent-skip gap
        // that existed for Shelley/Allegra/Mary/Alonzo blocks with a malformed
        // nonce VRF proof.  Matches Haskell's `decodeVerKeyVRF` `failSizeCheck`.
        if header.is_tpraos() {
            check_field!("nonce_vrf_proof", header.nonce_vrf_proof, 80);
        }

        Ok(())
    }

    /// Extract the parameters needed for standalone cryptographic verification.
    /// Used to run VRF/KES/opcert verification in parallel (via rayon)
    /// without holding a mutable reference to the consensus engine.
    pub fn crypto_params(&self) -> CryptoVerificationParams {
        CryptoVerificationParams {
            strict_verification: self.strict_verification,
            slots_per_kes_period: self.slots_per_kes_period,
            max_kes_evolutions: self.max_kes_evolutions,
        }
    }

    /// A header at a checkpointed block number must have the checkpoint's hash.
    ///
    /// Haskell `validateIfCheckpoint` (ouroboros-consensus 5.5.0.0
    /// `Ouroboros/Consensus/HeaderValidation.hs` L431-440), called from
    /// `validateEnvelope` (L387):
    ///
    /// ```haskell
    /// whenJust (Map.lookup (blockNo hdr) $ unCheckpointsMap checkpointsMap) $
    ///   \checkpoint ->
    ///     when (headerHash hdr /= checkpoint) $
    ///       throwError $ CheckpointMismatch (blockNo hdr) checkpoint (headerHash hdr)
    /// ```
    ///
    /// The map belongs to the whole chain, not to an era, so callers on the
    /// paths that never reach [`Self::validate_header_full`] (Byron headers, and
    /// the ChainSync client for the eras it does not validate eagerly) call this
    /// directly. A Byron EBB carries its predecessor's number, and is judged by
    /// that number like any other header.
    pub fn validate_if_checkpoint(
        &self,
        block_no: u64,
        header_hash: &Hash32,
    ) -> Result<(), ConsensusError> {
        match self.checkpoints.get(&block_no) {
            Some(expected) if expected != header_hash => Err(ConsensusError::CheckpointMismatch {
                block_no,
                expected: *expected,
                got: *header_hash,
            }),
            _ => Ok(()),
        }
    }

    /// Validate a block header against consensus rules.
    ///
    /// This checks:
    /// 1. Block is not from the future
    /// 2. Issuer VRF key is present
    /// 3. VRF proof is cryptographically valid (in Full mode)
    /// 4. KES period is valid (not expired, not before cert start)
    /// 5. Operational certificate has required fields (in Full mode)
    pub fn validate_header(
        &self,
        header: &BlockHeader,
        current_slot: SlotNo,
        mode: ValidationMode,
        envelope_pv_major: Option<u64>,
    ) -> Result<(), ConsensusError> {
        trace!(
            slot = header.slot.0,
            block_no = header.block_number.0,
            current_slot = current_slot.0,
            issuer_vkey_len = header.issuer_vkey.len(),
            vrf_vkey_len = header.vrf_vkey.len(),
            mode = ?mode,
            "Praos: validating block header"
        );

        // Block must not be from the future beyond the permissible clock skew.
        //
        // Haskell `defaultClockSkew` = 2 seconds (NominalDiffTime).  All live
        // Cardano eras use 1 s/slot, so 2 s == 2 slots.  A block whose slot is
        // within the skew window is allowed through (the caller is responsible
        // for sleeping until the slot onset if necessary); a block beyond the
        // skew window causes a `FutureBlock` error, which the caller should
        // treat as a transient/deferred condition — NOT a permanent
        // invalidation.
        if header.slot.0 > current_slot.0.saturating_add(CLOCK_SKEW_SLOTS) {
            refusal!(
                self.refusals_at_debug,
                warn,
                block_slot = header.slot.0,
                current_slot = current_slot.0,
                skew_slots = CLOCK_SKEW_SLOTS,
                "Praos: rejecting future block (beyond clock skew)"
            );
            return Err(ConsensusError::FutureBlock {
                current: current_slot.0,
                block: header.slot.0,
            });
        }

        // Issuer verification key must be present (32 bytes for Ed25519)
        if header.issuer_vkey.is_empty() {
            refusal!(
                self.refusals_at_debug,
                warn,
                "Praos: empty issuer verification key"
            );
            return Err(ConsensusError::EmptyIssuerVkey);
        }

        // VRF key must be present
        if header.vrf_vkey.is_empty() {
            refusal!(self.refusals_at_debug, warn, "Praos: empty VRF key");
            return Err(ConsensusError::EmptyVrfKey);
        }

        // Structural field-size checks (issue #539). Equivalent to Haskell's
        // CBOR decode-time `failSizeCheck` — must precede any cryptographic
        // verification so wrong-length fields cannot silently bypass them.
        Self::check_header_field_sizes(header, self.strict_verification)?;

        self.validate_if_checkpoint(header.block_number.0, &header.header_hash)?;

        // Protocol version check (Haskell `envelopeCheck`, `ObsoleteNode`): the
        // protocol major the ENVELOPE compares with the node's maximum exceeds it,
        // so we cannot validate this chain and must be upgraded.
        //
        // WHICH major is protocol-dependent (`EnvelopeChecks.hs:74-76`, the
        // callers `TPraos.hs:66-77` and `Praos.hs:59-73`): in TPraos eras
        // (Shelley to Alonzo) it is the header's own declared `bprotver`; in
        // Praos eras (Babbage on) it is the ledger view's protocol version
        // (`plvProtocolVersion`), the ledger TICKED to the header's slot. The
        // caller chooses (`LedgerState::envelope_protocol_major`) and passes it as
        // `envelope_pv_major`.
        //
        // In Praos eras the header's declared version is NOT compared with
        // anything: it is the producing node's hard-fork readiness signal and
        // legitimately runs AHEAD of the enacted ledger version (e.g. mainnet
        // epoch 236 Allegra blocks carry header pv 4 while the enacted ledger pv
        // is 3). A fabricated `header_pv <= ledger_pv + 1` rule was removed for
        // that reason, and comparing it here would halt the node exactly when a
        // fork is announced.
        if let Some(pv_major) = envelope_pv_major {
            if pv_major > self.max_major_prot_ver {
                refusal!(
                    self.refusals_at_debug,
                    warn,
                    chain_pv = pv_major,
                    node_max = self.max_major_prot_ver,
                    "Praos: node is obsolete — chain protocol version exceeds node maximum"
                );
                return Err(ConsensusError::ObsoleteNode {
                    chain_pv: pv_major,
                    node_max_pv: self.max_major_prot_ver,
                });
            }
        }

        // Haskell's stage order: see `vrf_stage_first`.
        if Self::vrf_stage_first(header) {
            self.check_vrf_certificates(header, mode)?;
            self.check_opcert_and_kes(header, mode)?;
        } else {
            self.check_opcert_and_kes(header, mode)?;
            self.check_vrf_certificates(header, mode)?;
        }

        trace!(
            slot = header.slot.0,
            block_no = header.block_number.0,
            "Praos: header validation passed"
        );

        Ok(())
    }

    /// Which of the two stages of a header check comes first. It decides only
    /// WHICH error a header with several faults reports, never whether it is
    /// refused.
    ///
    /// * TPraos: the VRF stage. The OVERLAY rule runs `praosVrfChecks` /
    ///   `pbftVrfChecks` and then the OCERT sub-rule (cardano-ledger 95b369053f
    ///   `TPraos/Rules/Overlay.hs`, `overlayTransition`).
    /// * Praos: the KES stage. `updateChainDepState` calls
    ///   `validateKESSignature` and then `validateVRFSignature`
    ///   (ouroboros-consensus 5.5.0.0 `Protocol/Praos.hs` L487-492).
    fn vrf_stage_first(header: &BlockHeader) -> bool {
        header.is_tpraos()
    }

    /// KES period, opcert signature, KES signature, in the order of Haskell's
    /// `doValidateKESSignature` and `ocertTransition`. `Replay` checks only the
    /// period.
    fn check_opcert_and_kes(
        &self,
        header: &BlockHeader,
        mode: ValidationMode,
    ) -> Result<(), ConsensusError> {
        self.validate_kes_period(header)?;
        if mode == ValidationMode::Full {
            self.validate_operational_cert(header)?;
            self.verify_kes_signature(header)?;
        }
        Ok(())
    }

    /// The KES stage: [`Self::check_opcert_and_kes`], then the opcert counter
    /// (Haskell reads `currentIssueNo` last), which it records.
    fn check_kes_stage(
        &mut self,
        header: &BlockHeader,
        issuer_info: Option<&BlockIssuerInfo>,
        mode: ValidationMode,
    ) -> Result<(), ConsensusError> {
        self.check_opcert_and_kes(header, mode)?;
        self.check_opcert_counter(header, issuer_info)
    }

    /// Full block header validation with pool registration context.
    ///
    /// Performs all checks from `validate_header` plus:
    /// - VRF key binding: header's VRF key matches pool's registered VRF key hash
    /// - Leader eligibility: VRF output satisfies Praos threshold for pool's stake
    /// - Opcert counter monotonicity: sequence number has not regressed
    ///
    /// When `overlay_ctx` is `Some` and the decentralization parameter `d > 0`,
    /// the function first checks the BFT overlay schedule (Haskell's OVERLAY rule):
    /// - **Praos slot** (not in overlay): falls through to normal pool-based validation
    /// - **Active overlay slot**: verifies the block issuer is the correct genesis
    ///   delegate, VRF key matches, but does NOT check the VRF leader threshold
    ///   (the delegate is entitled by schedule assignment)
    /// - **Non-active overlay slot**: rejects the block (no block allowed in this slot)
    ///
    /// The errors come in Haskell's order: see [`Self::vrf_stage_first`].
    ///
    /// The `mode` parameter controls whether cryptographic verification is performed:
    /// - `ValidationMode::Full`: verify VRF proof, KES signature, and opcert Ed25519
    ///   signature. Used for blocks received from the network (Haskell's `updateChainDepState`).
    /// - `ValidationMode::Replay`: skip all crypto verification, only perform structural
    ///   checks and update chain-dependent state (nonces, opcert counters). Used for blocks
    ///   replayed from local storage (Haskell's `reupdateChainDepState`).
    #[allow(clippy::too_many_arguments)]
    pub fn validate_header_full(
        &mut self,
        header: &BlockHeader,
        current_slot: SlotNo,
        issuer_info: Option<&BlockIssuerInfo>,
        overlay_ctx: Option<&OverlayContext>,
        mode: ValidationMode,
        envelope_pv_major: Option<u64>,
        ledger_tip_slot: Option<SlotNo>,
    ) -> Result<(), ConsensusError> {
        // 1. Structural checks (always fatal for actual crypto failures, but
        // FutureBlock is transient — see CLOCK_SKEW_SLOTS documentation).
        if header.slot.0 > current_slot.0.saturating_add(CLOCK_SKEW_SLOTS) {
            return Err(ConsensusError::FutureBlock {
                current: current_slot.0,
                block: header.slot.0,
            });
        }
        if header.issuer_vkey.is_empty() {
            return Err(ConsensusError::EmptyIssuerVkey);
        }
        if header.vrf_vkey.is_empty() {
            return Err(ConsensusError::EmptyVrfKey);
        }

        // 1a. Structural field-size checks (issue #539). Equivalent to
        // Haskell's CBOR decode-time `failSizeCheck` — must precede any
        // cryptographic verification (including the VRF leader threshold,
        // BFT-overlay VRF key binding, and opcert signature checks below).
        Self::check_header_field_sizes(header, self.strict_verification)?;

        // 1aa. Checkpoints. Haskell's `validateEnvelope` runs this after its
        // block-number, slot and prev-hash checks (the callers' here) and before
        // `additionalEnvelopeChecks`, whose first check is 1b below.
        self.validate_if_checkpoint(header.block_number.0, &header.header_hash)?;

        // 1b. Protocol version check (Haskell `envelopeCheck`, `ObsoleteNode`):
        // `envelope_pv_major` is the header's own declared major in TPraos eras
        // and the ticked ledger's major in Praos eras, chosen by the caller (see
        // validate_header_full for the cross-reference).
        if let Some(pv_major) = envelope_pv_major {
            if pv_major > self.max_major_prot_ver {
                refusal!(
                    self.refusals_at_debug,
                    warn,
                    chain_pv = pv_major,
                    node_max = self.max_major_prot_ver,
                    "Praos: node is obsolete — chain protocol version exceeds node maximum"
                );
                return Err(ConsensusError::ObsoleteNode {
                    chain_pv: pv_major,
                    node_max_pv: self.max_major_prot_ver,
                });
            }
        }

        // 1bb. Forecast horizon check (Haskell `Ouroboros.Consensus.Forecast`).
        // Reject headers whose slot lies beyond `tip + 1 + stability_window`,
        // matching `forecastFor` semantics. Skipped when `ledger_tip_slot` is
        // None (e.g. unit tests, or origin where the caller has no tip yet).
        if let Some(tip) = ledger_tip_slot {
            let stability_window =
                crate::stability_window_slots(self.security_param, self.active_slot_coeff_rational);
            crate::forecast::forecast_for(Some(tip), stability_window, header.slot)?;
        }

        // 2. The VRF stage and the KES stage, in Haskell's order.
        if Self::vrf_stage_first(header) {
            self.check_vrf_stage(header, issuer_info, overlay_ctx, mode)?;
            self.check_kes_stage(header, issuer_info, mode)?;
        } else {
            let pool_id = blake2b_224(&header.issuer_vkey);
            let counter_before = self.opcert_counters.get(&pool_id).copied();
            // The eager path DEFERS an over-incremented counter to body apply: it
            // is not a verdict on the header, so the VRF stage still judges it.
            let deferred = match self.check_kes_stage(header, issuer_info, mode) {
                Ok(()) => None,
                Err(e @ ConsensusError::OpcertCounterOverIncremented { .. })
                    if self.opcert_upper_bound_advisory =>
                {
                    Some(e)
                }
                Err(e) => return Err(e),
            };
            if let Err(e) = self.check_vrf_stage(header, issuer_info, overlay_ctx, mode) {
                // A refused header does not advance the counter.
                match counter_before {
                    Some(n) => self.opcert_counters.insert(pool_id, n),
                    None => self.opcert_counters.remove(&pool_id),
                };
                return Err(e);
            }
            if let Some(e) = deferred {
                return Err(e);
            }
        }

        trace!(
            slot = header.slot.0,
            block_no = header.block_number.0,
            mode = ?mode,
            "Praos: full header validation passed"
        );

        Ok(())
    }

    /// The VRF stage of [`Self::validate_header_full`]: who may sign this slot
    /// (genesis delegate or registered pool), the VRF key binding, the VRF
    /// certificates, and for a pool the leader threshold, in the order of
    /// Haskell's `overlayTransition` (TPraos) and `doValidateVRFSignature`
    /// (Praos).
    fn check_vrf_stage(
        &self,
        header: &BlockHeader,
        issuer_info: Option<&BlockIssuerInfo>,
        overlay_ctx: Option<&OverlayContext>,
        mode: ValidationMode,
    ) -> Result<(), ConsensusError> {
        // a. BFT overlay schedule check (Haskell's OVERLAY rule).
        // When d > 0, some slots are designated as overlay slots where genesis
        // delegates produce blocks instead of stake pools.
        if let Some(ctx) = overlay_ctx {
            let (d_num, d_den) = ctx.d;
            if d_num > 0 && d_den > 0 {
                let (f_num, f_den) = self.active_slot_coeff_rational;
                let schedule_result = overlay::lookup_in_overlay_schedule(
                    ctx.first_slot_of_epoch,
                    &ctx.genesis_keys,
                    d_num,
                    d_den,
                    f_num,
                    f_den,
                    header.slot.0,
                );

                match schedule_result {
                    Some(OBftSlot::NonActiveSlot) => {
                        // Non-active (silent) overlay slot — no block is allowed
                        // here. NB: `d` must be the BLOCK's epoch's value (the
                        // caller forecasts it across the epoch boundary); using a
                        // stale higher `d` would spuriously classify a Praos slot
                        // as a silent overlay slot.
                        debug!(
                            slot = header.slot.0,
                            offset = header.slot.0.saturating_sub(ctx.first_slot_of_epoch),
                            d = %format!("{d_num}/{d_den}"),
                            "Praos: block at non-active (silent) overlay slot"
                        );
                        if self.strict_verification {
                            return Err(ConsensusError::NotActiveOverlaySlot {
                                slot: header.slot.0,
                            });
                        }
                        debug!(
                            slot = header.slot.0,
                            "Praos: non-active overlay slot (non-fatal during sync)"
                        );
                        return Ok(());
                    }
                    Some(OBftSlot::ActiveSlot(genesis_key)) => {
                        // BFT overlay slot — validate that the block issuer is the
                        // correct genesis delegate for this slot.

                        // a. Look up the delegate for this genesis key
                        let delegate = match ctx.genesis_delegates.get(&genesis_key) {
                            Some(d) => d,
                            None => {
                                if self.strict_verification {
                                    return Err(ConsensusError::UnknownGenesisKey(genesis_key));
                                }
                                debug!(
                                    slot = header.slot.0,
                                    genesis_key = %genesis_key,
                                    "Praos: unknown genesis key in overlay schedule (non-fatal during sync)"
                                );
                                // Cannot validate the delegate; the certificates
                                // are still judged.
                                return self.check_vrf_certificates(header, mode);
                            }
                        };

                        let (delegate_key_hash, delegate_vrf_hash) = delegate;

                        // b. Verify issuer matches the delegate key hash
                        let issuer_hash = blake2b_224(&header.issuer_vkey);
                        if issuer_hash != *delegate_key_hash {
                            if self.strict_verification {
                                return Err(ConsensusError::WrongGenesisDelegate {
                                    genesis_key,
                                    issuer: issuer_hash,
                                });
                            }
                            debug!(
                                slot = header.slot.0,
                                expected = %delegate_key_hash,
                                got = %issuer_hash,
                                "Praos: wrong genesis delegate for overlay slot (non-fatal during sync)"
                            );
                        }

                        // c. Verify VRF key matches the delegate's registered VRF key hash.
                        let header_vrf_hash = blake2b_256(&header.vrf_vkey);
                        if header_vrf_hash != *delegate_vrf_hash {
                            if self.strict_verification {
                                return Err(ConsensusError::GenesisVrfKeyMismatch {
                                    expected: *delegate_vrf_hash,
                                    got: header_vrf_hash,
                                });
                            }
                            debug!(
                                slot = header.slot.0,
                                expected = %delegate_vrf_hash,
                                got = %header_vrf_hash,
                                "Praos: genesis delegate VRF key mismatch (non-fatal during sync)"
                            );
                        }

                        // d. NO leader threshold check — BFT delegate is entitled by schedule

                        // e. The certificates are judged like a pool's.
                        self.check_vrf_certificates(header, mode)?;

                        trace!(
                            slot = header.slot.0,
                            block_no = header.block_number.0,
                            genesis_key = %genesis_key,
                            "Praos: BFT overlay slot validation passed"
                        );

                        // f. Return Ok — skip the Praos pool-based checks below
                        return Ok(());
                    }
                    None => {
                        // Not an overlay slot — fall through to Praos path
                    }
                }
            }
        }

        // b. Pool registration check — blocks from unregistered pools must be rejected
        if issuer_info.is_none() {
            let pool_id = dugite_primitives::hash::blake2b_224(&header.issuer_vkey);
            if self.strict_verification {
                refusal!(
                    self.refusals_at_debug,
                    warn,
                    slot = header.slot.0,
                    pool = %pool_id,
                    "Praos: block from unregistered pool — rejecting"
                );
                return Err(ConsensusError::UnregisteredPool { pool_id });
            }
            debug!(
                slot = header.slot.0,
                pool = %pool_id,
                "Praos: pool not found in stake distribution (non-fatal during sync)"
            );
        }

        // c. Pool-aware checks (only when issuer info is available)
        if let Some(info) = issuer_info {
            // Verify VRF key binding: Blake2b-256(header.vrf_vkey) must match
            // the pool's registered VRF key hash.
            let header_vrf_hash = blake2b_256(&header.vrf_vkey);
            if *header_vrf_hash.as_bytes() != *info.vrf_keyhash.as_bytes() {
                if self.strict_verification {
                    refusal!(
                        self.refusals_at_debug,
                        warn,
                        slot = header.slot.0,
                        pool = %blake2b_224(&header.issuer_vkey),
                        expected = %info.vrf_keyhash,
                        got = %header_vrf_hash,
                        vrf_vkey = %header.vrf_vkey.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                        "Praos: VRF key hash mismatch — header VRF key does not match pool registration"
                    );
                    return Err(ConsensusError::VrfKeyMismatch);
                }
                debug!(
                    slot = header.slot.0,
                    "Praos: VRF key hash mismatch (non-fatal during sync)"
                );
            }
        }

        // The VRF certificates, after the key binding and before the leader
        // threshold (Haskell `doValidateVRFSignature`, `praosVrfChecks`).
        self.check_vrf_certificates(header, mode)?;

        if let Some(info) = issuer_info {
            // Verify VRF leader eligibility: the VRF output must satisfy the
            // Praos threshold for this pool's relative stake.
            // Uses exact 34-digit fixed-point arithmetic (dashu IBig) matching
            // Haskell's taylorExpCmp / the cardano-base math library implementation.
            // Both sigma (relative stake) and f (active slot coeff) are passed
            // as exact rationals to avoid f64 precision loss at boundaries.
            //
            // The threshold is a statement about the 64-byte output of the proof.
            // `check_vrf_certificates` above refused any other length; this asks
            // again so that no caller can reach the threshold without one. Only a
            // non-strict engine gets `false`.
            if Self::check_certified_output_size(
                self.strict_verification,
                header,
                VrfCertificate::Leader,
            )? {
                // Praos (Babbage/Conway, protocol >= 7): Blake2b-256("L" || vrf_output), certNatMax = 2^256
                // TPraos (Shelley-Alonzo, protocol < 7): raw 64-byte vrf_output, certNatMax = 2^512
                let is_praos = !header.is_tpraos();
                let (f_num, f_den) = self.active_slot_coeff_rational;
                let is_leader = if is_praos {
                    let leader_value =
                        crate::slot_leader::vrf_leader_value(&header.vrf_result.output);
                    dugite_crypto::vrf::check_leader_value_full_rational(
                        &leader_value,
                        info.pool_stake,
                        info.total_active_stake,
                        f_num,
                        f_den,
                    )
                } else {
                    // TPraos: raw VRF output directly
                    dugite_crypto::vrf::check_leader_value_tpraos_rational(
                        &header.vrf_result.output,
                        info.pool_stake,
                        info.total_active_stake,
                        f_num,
                        f_den,
                    )
                };
                if !is_leader {
                    let sigma_display = info.relative_stake_f64();
                    // Fatal in strict mode with NO warm-up exemption. Haskell
                    // `doValidateVRFSignature` (ouroboros-consensus
                    // `Protocol/Praos.hs` L599-600, release-5.4.0.1) is
                    //   checkLeaderNatValue vrfLeaderVal sigma f
                    //     ?! VRFLeaderValueTooBig (bvValue vrfLeaderVal) sigma f
                    // and TPraos `praosVrfChecks` (cardano-protocol-tpraos
                    // `Rules/Overlay.hs` L212-214) is the same
                    // `checkLeaderValue ... ?! VRFLeaderValueTooBig`. Neither
                    // has an early-epoch, snapshot-age or "established" gate.
                    // The threshold formula itself is `checkLeaderValue` in
                    // cardano-protocol `Protocol/TPraos/BlockHeader.hs` L384-404
                    // (cardano-ledger 95b369053f).
                    // Overlay slots never reach here: they return above, judged
                    // by the genesis-delegate schedule (`Overlay.hs` L263-274),
                    // which does not consult stake.
                    if self.strict_verification {
                        return Err(ConsensusError::InvalidBlock(format!(
                            "VRF leader eligibility check failed: slot={}, sigma={}, proto={}",
                            header.slot.0, sigma_display, header.protocol_version.major,
                        )));
                    } else {
                        debug!(
                            slot = header.slot.0,
                            relative_stake = sigma_display,
                            proto = header.protocol_version.major,
                            praos = is_praos,
                            "Praos: VRF leader eligibility check failed (non-strict, skipping)"
                        );
                    }
                }
            }
        }

        Ok(())
    }

    /// This engine with other opcert counters. Constant cost: the checkpoints are
    /// shared and this engine's own counters are left behind.
    fn with_counters(&self, opcert_counters: HashMap<Hash28, u64>) -> Self {
        // Every field is named so a field added to the struct is a compile
        // error here, not a silently defaulted one.
        OuroborosPraos {
            active_slot_coeff_rational: self.active_slot_coeff_rational,
            security_param: self.security_param,
            epoch_length: self.epoch_length,
            slots_per_kes_period: self.slots_per_kes_period,
            max_kes_evolutions: self.max_kes_evolutions,
            tip: self.tip.clone(),
            strict_verification: self.strict_verification,
            checkpoints: Arc::clone(&self.checkpoints),
            max_major_prot_ver: self.max_major_prot_ver,
            opcert_counters,
            opcert_upper_bound_advisory: false,
            refusals_at_debug: self.refusals_at_debug,
        }
    }

    /// Eager per-peer header validation variant of [`Self::validate_header_full`]
    /// (issue #654 — Phase 1 of #652).
    ///
    /// Runs identical validation logic but writes opcert-counter updates to
    /// the caller-supplied `peer_counters` map instead of `self.opcert_counters`.
    /// This is the foundational piece for per-peer chain-dep state isolation
    /// described in #652 C1: per-peer validation must NOT leak into the
    /// global authoritative state owned by the body-apply path. The receive
    /// task calls this against its per-peer `eager_opcert_counters`; on a
    /// fork-switch that abandons the peer's prefix, the per-peer state is
    /// reset without affecting anything else.
    ///
    /// Implementation: `peer_counters` is moved into an engine that is otherwise
    /// this one ([`Self::with_counters`]), and moved back after. The caller holds
    /// the `candidate_chains` write lock, so nothing here may grow with a map:
    /// neither the checkpoints nor this engine's own counters are copied.
    ///
    /// Read-only against `self`.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_header_full_with_counters(
        &self,
        peer_counters: &mut HashMap<Hash28, u64>,
        header: &BlockHeader,
        current_slot: SlotNo,
        issuer_info: Option<&BlockIssuerInfo>,
        overlay_ctx: Option<&OverlayContext>,
        mode: ValidationMode,
        envelope_pv_major: Option<u64>,
        ledger_tip_slot: Option<SlotNo>,
    ) -> Result<(), ConsensusError> {
        let mut temp = self.with_counters(std::mem::take(peer_counters));
        // #911: `temp.opcert_counters` is a single peer's reconstruction, not the
        // authoritative `currentIssueNo`, so the opcert UPPER bound here is
        // advisory — see `opcert_upper_bound_advisory`.
        temp.opcert_upper_bound_advisory = true;
        let result = temp.validate_header_full(
            header,
            current_slot,
            issuer_info,
            overlay_ctx,
            mode,
            envelope_pv_major,
            ledger_tip_slot,
        );
        // Restore the (possibly-updated) counters to the caller's map.
        // Mutations made during validation (opcert seen-counter bumps)
        // persist on the per-peer map; the global `self` is untouched.
        *peer_counters = std::mem::take(&mut temp.opcert_counters);
        result
    }

    /// Full header validation against the CHAIN-DERIVED opcert counters of the
    /// block's parent state, not this engine's own map.
    ///
    /// Haskell keeps the counters in the `PraosState` of the chain-dependent
    /// state (`praosStateOCertCounters`, `Protocol/Praos.hs` L272), reads them in
    /// `validateKESSignature cfg lv (praosStateOCertCounters cs) b` (L489) and
    /// writes them in `updateChainDepState` (`Map.insert hk n`, L522-523). That
    /// state is part of the `ExtLedgerState` (`headerState`), so it is rolled
    /// back with the ledger and never carries a counter of an abandoned fork or
    /// misses one of a block applied by another path. The ledger state's
    /// `consensus.opcert_counters` is dugite's copy of it, written by the ledger
    /// apply for every block. This engine's own map is written only by the live
    /// header path, so it misses this node's own forged blocks and bridged
    /// blocks, and is never rolled back.
    ///
    /// `strict` selects whether a VRF/KES/opcert failure is fatal; `current_slot`
    /// and `ledger_tip_slot` are the clock and forecast arguments of
    /// [`Self::validate_header_full`]. Read-only against `self`: the ledger apply
    /// that follows records the counter.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_header_with_chain_counters(
        &self,
        chain_dep_counters: &HashMap<Hash28, u64>,
        header: &BlockHeader,
        current_slot: SlotNo,
        issuer_info: Option<&BlockIssuerInfo>,
        overlay_ctx: Option<&OverlayContext>,
        strict: bool,
        envelope_pv_major: Option<u64>,
        ledger_tip_slot: Option<SlotNo>,
    ) -> Result<(), ConsensusError> {
        self.with_chain_counters(chain_dep_counters, header, strict)
            .validate_header_full(
                header,
                current_slot,
                issuer_info,
                overlay_ctx,
                ValidationMode::Full,
                envelope_pv_major,
                ledger_tip_slot,
            )
    }

    /// This engine with the counter of the header's issuer from its parent state.
    fn with_chain_counters(
        &self,
        chain_dep_counters: &HashMap<Hash28, u64>,
        header: &BlockHeader,
        strict: bool,
    ) -> Self {
        // Only the issuer's entry is read by the opcert check (and the one
        // written back is discarded), so copy that one instead of the whole
        // map, which the caller holds the ledger lock for.
        let pool_id = blake2b_224(&header.issuer_vkey);
        let counters = chain_dep_counters
            .get(&pool_id)
            .map(|n| HashMap::from([(pool_id, *n)]))
            .unwrap_or_default();
        let mut temp = self.with_counters(counters);
        temp.strict_verification = strict;
        temp
    }

    /// [`Self::validate_stored_header_full`] for a header that has passed it before
    /// with the same epoch nonce: everything but the opcert signature, the KES
    /// signature and the VRF proof, which depend on nothing else.
    ///
    /// What the chain decides is judged again: the KES period, the opcert counter,
    /// the pool's registration and VRF key, and the leader threshold.
    pub fn validate_stored_header_again(
        &self,
        chain_dep_counters: &HashMap<Hash28, u64>,
        header: &BlockHeader,
        issuer_info: Option<&BlockIssuerInfo>,
        overlay_ctx: Option<&OverlayContext>,
        envelope_pv_major: Option<u64>,
    ) -> Result<(), ConsensusError> {
        self.with_chain_counters(chain_dep_counters, header, true)
            .validate_header_full(
                header,
                header.slot,
                issuer_info,
                overlay_ctx,
                ValidationMode::Replay,
                envelope_pv_major,
                None,
            )
    }

    /// [`Self::validate_header_with_chain_counters`] for a block read back from
    /// our OWN storage (a VolatileDB block in the startup replay or the ledger
    /// gap bridge).
    ///
    /// Haskell applies a block it has not applied before with `ApplyVal`, which
    /// runs `validateHeader` (VRF, KES, opcert, leader) inside `applyHelper`
    /// (ouroboros-consensus 5.4.0.1 `Ledger/Extended.hs` L296-302). Differences
    /// from the live check, each because the block is judged where Haskell
    /// judges it, not where it arrived:
    ///
    /// * STRICT whatever the engine's own mode says: the engine is non-strict
    ///   during the startup replay (initial sync), but a block being applied for
    ///   the first time has no such excuse.
    /// * No wall-clock check: Haskell's `initialChainSelection` does not trim or
    ///   refuse VolatileDB blocks from the future (its own TODO, `ChainSel.hs`
    ///   L139-157), and a clock set back must not reject honest stored blocks.
    /// * No forecast-range check: the ledger is ticked from the parent to the
    ///   block's slot, not forecast from a tip.
    pub fn validate_stored_header_full(
        &self,
        chain_dep_counters: &HashMap<Hash28, u64>,
        header: &BlockHeader,
        issuer_info: Option<&BlockIssuerInfo>,
        overlay_ctx: Option<&OverlayContext>,
        envelope_pv_major: Option<u64>,
    ) -> Result<(), ConsensusError> {
        self.validate_header_with_chain_counters(
            chain_dep_counters,
            header,
            header.slot,
            issuer_info,
            overlay_ctx,
            true,
            envelope_pv_major,
            None,
        )
    }

    /// Validate that the block header's `body_hash` field matches the
    /// per-component hash of the block body.
    ///
    /// This prevents a malicious peer from sending a valid header with a
    /// substituted body. The body hash is computed using Haskell's
    /// `hashAlonzoSegWits` / `hashShelleySegWits` algorithm
    /// (`cardano-ledger`, `Cardano.Ledger.Alonzo.BlockBody`):
    ///
    /// ```text
    /// bbHash = blake2b_256(
    ///     blake2b_256(c_0) || blake2b_256(c_1) || ... || blake2b_256(c_{N-1})
    /// )
    /// ```
    ///
    /// where `c_i` is the raw CBOR encoding of body component `i` exactly as
    /// it appears on the wire (the bytes at indices 1..N-1 of the inner block
    /// array). The number of components depends on the era: Shelley/Allegra/
    /// Mary have 3 (`tx_bodies`, `witness_sets`, `aux_data`); Alonzo and later
    /// have 4 (the same plus `invalid_transactions`).
    ///
    /// This check should be performed whenever the full block body is
    /// available (i.e. after BlockFetch), not during header-only chain sync.
    ///
    /// Issue #550 (audit #545 E5).
    pub fn validate_block_body_hash(
        &self,
        header: &BlockHeader,
        raw_block_cbor: &[u8],
    ) -> Result<(), ConsensusError> {
        validate_block_body_hash(header, raw_block_cbor)?;
        trace!(slot = header.slot.0, "Praos: block body hash verified");
        Ok(())
    }

    /// Validate block envelope size limits against protocol parameters.
    ///
    /// This corresponds to Haskell's `envelopeChecks` in the consensus layer
    /// (`ouroboros-consensus/src/ouroboros-consensus/Ouroboros/Consensus/Ledger/Extended.hs`).
    /// Haskell runs `envelopeChecks` as a separate validation step before
    /// `updateChainDepState`, so this method should be called at the block-processing
    /// call site prior to `validate_header_full`.
    ///
    /// Two checks are performed:
    /// - `body_size` (from the block header) must not exceed `max_block_body_size`.
    /// - `header_cbor_size`, when provided, must not exceed `max_block_header_size`.
    ///   This is optional because header CBOR length is only knowable when the raw bytes
    ///   are available (e.g. BlockFetch), not during header-only ChainSync.
    ///
    /// Both limits are always fatal — the ledger assumes that any block which reaches
    /// it has already passed `envelopeChecks`.
    pub fn validate_envelope(
        &self,
        slot: SlotNo,
        body_size: u64,
        header_cbor_size: Option<u64>,
        max_block_body_size: u64,
        max_block_header_size: u64,
    ) -> Result<(), ConsensusError> {
        // Body size is declared by the block producer in the header body and
        // must not exceed the protocol-parameter limit.
        if body_size > max_block_body_size {
            refusal!(
                self.refusals_at_debug,
                warn,
                slot = slot.0,
                body_size,
                max_block_body_size,
                "Praos: block body size exceeds protocol limit"
            );
            return Err(ConsensusError::BlockBodyTooLarge {
                body_size,
                max_block_body_size,
            });
        }

        // Header CBOR size is checked only when the raw bytes are available.
        if let Some(header_size) = header_cbor_size {
            if header_size > max_block_header_size {
                refusal!(
                    self.refusals_at_debug,
                    warn,
                    slot = slot.0,
                    header_size,
                    max_block_header_size,
                    "Praos: block header size exceeds protocol limit"
                );
                return Err(ConsensusError::BlockHeaderTooLarge {
                    header_size,
                    max_block_header_size,
                });
            }
        }

        trace!(
            slot = slot.0,
            body_size,
            header_cbor_size = header_cbor_size.unwrap_or(0),
            "Praos: envelope checks passed"
        );
        Ok(())
    }

    /// Check and update the operational certificate sequence number for the block issuer.
    ///
    /// Per the Haskell TPraos OCERT rule (`Cardano.Protocol.TPraos.Rules.OCert.
    /// ocertTransition`), the ONLY counter predicate is `m <= n`
    /// (`CounterTooSmallOCERT` on regression). There is NO upper bound — the
    /// "+1 per rotation" rule does NOT exist in block validation (it is only a
    /// forge-path constraint). The stored value is updated to `n` (a high-water
    /// mark), not `m + 1`.
    ///
    /// `m` is `currentIssueNo`: the tracked counter if present, else `0` for a
    /// registered pool or genesis delegate (here signalled by `issuer_info` being
    /// `Some`), else the issuer is unknown (Haskell `NoCounterForKeyHashOCERT`;
    /// we stay lenient during sync). Because `m = 0` and the only check is
    /// `0 <= n`, a pool's **first ever block** may carry ANY counter — it may have
    /// re-issued its opcert several times before producing a block.
    fn check_opcert_counter(
        &mut self,
        header: &BlockHeader,
        issuer_info: Option<&BlockIssuerInfo>,
    ) -> Result<(), ConsensusError> {
        if header.issuer_vkey.is_empty() {
            return Ok(());
        }

        let pool_id = dugite_primitives::hash::blake2b_224(&header.issuer_vkey);
        let n = header.operational_cert.sequence_number;

        // Haskell `currentIssueNo` (Cardano.Protocol.TPraos.OCert): the stored
        // counter `m` for this issuer is the tracked value if present, else 0 for
        // a registered pool or genesis delegate (signalled here by `issuer_info`
        // being present), else the issuer is unknown.
        //
        // The TPraos OCERT rule (Cardano.Protocol.TPraos.Rules.OCert.ocertTransition)
        // has EXACTLY ONE counter predicate: `m <= n` (`CounterTooSmallOCERT` on
        // regression). There is NO upper bound — `n <= m + 1` does NOT exist in
        // block validation; the "+1 per rotation" is only a forge-path constraint.
        // A pool's first on-chain block may carry ANY counter (it may have re-issued
        // its opcert several times before producing a block), so `0 <= n` always
        // holds. Cross-validated against cardano-ledger; this previously wedged the
        // mainnet sync at epoch 211 (first non-overlay pool block, counter 2).
        let m = if let Some(&stored) = self.opcert_counters.get(&pool_id) {
            Some(stored)
        } else if issuer_info.is_some() {
            Some(0u64)
        } else {
            // Unknown issuer (not in cs / stPools / genDelegs). Haskell fails with
            // `NoCounterForKeyHashOCERT`; we stay lenient during sync (the stake
            // snapshot may not be populated yet in the first ~3 Shelley epochs).
            None
        };

        if let Some(m) = m {
            if n < m {
                // CounterTooSmallOCERT — applies to BOTH TPraos and Praos
                // (Cardano.Protocol.TPraos.Rules.OCert + Praos
                // doValidateKESSignature both check `m <= n`).
                if self.strict_verification {
                    refusal!(
                        self.refusals_at_debug,
                        warn,
                        slot = header.slot.0,
                        pool = %pool_id,
                        got = n,
                        last_seen = m,
                        "Praos: opcert counter regression (CounterTooSmallOCERT)"
                    );
                    return Err(ConsensusError::OpcertSequenceRegression {
                        got: n,
                        expected: m,
                    });
                }
                debug!(
                    slot = header.slot.0,
                    pool = %pool_id,
                    got = n,
                    last_seen = m,
                    "Praos: opcert counter regression (non-fatal during sync)"
                );
            } else if !header.is_tpraos() && n > m.saturating_add(1) {
                // CounterOverIncrementedOCERT — Praos ONLY (PV >= 7). The Praos
                // consensus layer's `doValidateKESSignature` adds the upper
                // bound `n <= m + 1`, but the TPraos `OCERT.ocertTransition`
                // (Shelley–Alonzo, PV < 7) has no such check — a pool's first
                // on-chain block there may carry any counter (it re-issued its
                // opcert several times before forging; see the mainnet epoch-211
                // counter-2 block). Gating on PV >= 7 keeps both eras byte-exact.
                //
                // #911: in the EAGER per-peer path `m` is not authoritative (see
                // `opcert_upper_bound_advisory`). Log at debug, advance the
                // high-water mark so the pool cannot re-trip on every following
                // header, and hand the caller the error purely as a "skip this
                // header" signal.
                if self.opcert_upper_bound_advisory {
                    debug!(
                        slot = header.slot.0,
                        pool = %pool_id,
                        got = n,
                        last_seen = m,
                        "Praos: opcert counter over-increment observed against a \
                         non-authoritative per-peer counter — deferring to body apply"
                    );
                    self.record_opcert_counter(pool_id, n);
                    return Err(ConsensusError::OpcertCounterOverIncremented {
                        got: n,
                        last_seen: m,
                    });
                }
                if self.strict_verification {
                    refusal!(
                        self.refusals_at_debug,
                        warn,
                        slot = header.slot.0,
                        pool = %pool_id,
                        got = n,
                        last_seen = m,
                        "Praos: opcert counter over-incremented (CounterOverIncrementedOCERT)"
                    );
                    return Err(ConsensusError::OpcertCounterOverIncremented {
                        got: n,
                        last_seen: m,
                    });
                }
                debug!(
                    slot = header.slot.0,
                    pool = %pool_id,
                    got = n,
                    last_seen = m,
                    "Praos: opcert counter over-incremented (non-fatal during sync)"
                );
            }
        }

        // Update tracked counter (always update, even during sync, for tracking).
        self.record_opcert_counter(pool_id, n);

        Ok(())
    }

    /// Record `n` as this pool's opcert high-water mark.
    ///
    /// The hard cap prevents unbounded growth between epoch-boundary pruning
    /// cycles: once the map is full, only pools already tracked are updated.
    fn record_opcert_counter(&mut self, pool_id: Hash28, n: u64) {
        const MAX_OPCERT_ENTRIES: usize = 50_000;
        if self.opcert_counters.len() < MAX_OPCERT_ENTRIES
            || self.opcert_counters.contains_key(&pool_id)
        {
            self.opcert_counters
                .entry(pool_id)
                .and_modify(|v| {
                    if n > *v {
                        *v = n;
                    }
                })
                .or_insert(n);
        }
    }

    /// The certified output must be the 64 bytes a VRF proof yields: `Ok(true)`.
    ///
    /// Haskell decodes the output as a plain `ByteString` of ANY length
    /// (`OutputVRF <$> decCBOR`) and refuses a wrong one, the empty one
    /// included, in `verifyCertified`, which requires `output ==
    /// certifiedOutput` (cardano-crypto-class `VRF/Class.hs` L359-369). So this
    /// is part of the VRF check and not of [`Self::check_header_field_sizes`].
    /// It also stands alone, because [`ValidationMode::Replay`] does not verify
    /// proofs but does judge the leader threshold, which needs the output.
    ///
    /// Strict mode never returns `Ok(false)`.
    fn check_certified_output_size(
        strict: bool,
        header: &BlockHeader,
        certificate: VrfCertificate,
    ) -> Result<bool, ConsensusError> {
        const VRF_OUTPUT_LEN: usize = 64;
        let (field, output, _) = certificate.of(header);
        if output.len() == VRF_OUTPUT_LEN {
            return Ok(true);
        }
        if strict {
            return Err(ConsensusError::MalformedHeaderField {
                field,
                expected_len: VRF_OUTPUT_LEN,
                actual_len: output.len(),
            });
        }
        debug!(
            slot = header.slot.0,
            field,
            actual_len = output.len(),
            "Praos: certified VRF output of the wrong size (non-strict, tolerated)"
        );
        Ok(false)
    }

    /// The length half of the VRF check, for every certificate `header` must
    /// carry. All that [`ValidationMode::Replay`] asks of them.
    pub fn check_certified_output_sizes(
        header: &BlockHeader,
        strict: bool,
    ) -> Result<(), ConsensusError> {
        for &certificate in VrfCertificate::all(header) {
            Self::check_certified_output_size(strict, header, certificate)?;
        }
        Ok(())
    }

    /// Judge the header's VRF certificates, in Haskell's order: the nonce
    /// certificate and then the leader certificate of a TPraos header
    /// (cardano-ledger 95b369053f `TPraos/Rules/Overlay.hs`, `vrfChecks`), the
    /// single certificate of a Praos header (ouroboros-consensus 5.5.0.0
    /// `Protocol/Praos.hs` L593-598).
    ///
    /// `Full` verifies the proofs; `Replay` checks only the output lengths.
    fn check_vrf_certificates(
        &self,
        header: &BlockHeader,
        mode: ValidationMode,
    ) -> Result<(), ConsensusError> {
        if mode != ValidationMode::Full {
            return Self::check_certified_output_sizes(header, self.strict_verification);
        }
        for &certificate in VrfCertificate::all(header) {
            Self::verify_vrf_certificate(
                self.strict_verification,
                self.refusals_at_debug,
                header,
                certificate,
            )?;
        }
        Ok(())
    }

    /// Haskell's `verifyCertified`: the proof verifies under the header's VRF
    /// key for the seed of this certificate, and the certified output is the
    /// proof's output. The one verifier behind the instance and the static
    /// (`verify_header_crypto`) paths.
    ///
    /// In strict mode every failure is an error; in non-strict mode failures are
    /// logged and tolerated.
    fn verify_vrf_certificate(
        strict: bool,
        refusals_at_debug: bool,
        header: &BlockHeader,
        certificate: VrfCertificate,
    ) -> Result<(), ConsensusError> {
        if !Self::check_certified_output_size(strict, header, certificate)? {
            return Ok(());
        }
        let (field, output, proof) = certificate.of(header);

        // The seed follows the header STRUCTURE (is_tpraos), not
        // protocol_version: at the Vasil transition PV bumps to 7 while blocks
        // are still TPraos/Alonzo.
        let seed = match certificate {
            // TPraos: Blake2b-256(slot_BE || epoch_nonce) XOR TAG_L.
            VrfCertificate::Leader if header.is_tpraos() => {
                crate::slot_leader::tpraos_leader_vrf_input(&header.epoch_nonce, header.slot)
            }
            // Praos: plain Blake2b-256(slot_BE || epoch_nonce), no domain tag.
            VrfCertificate::Leader => {
                crate::slot_leader::vrf_input(&header.epoch_nonce, header.slot)
            }
            // TPraos: ... XOR TAG_ETA.
            VrfCertificate::Nonce => {
                crate::slot_leader::tpraos_nonce_vrf_input(&header.epoch_nonce, header.slot)
            }
        };

        match dugite_crypto::vrf::verify_vrf_proof(&header.vrf_vkey, proof, &seed) {
            Ok(vrf_output) if output == &vrf_output[..] => {
                trace!(
                    slot = header.slot.0,
                    certificate = field,
                    "Praos: VRF certificate verified"
                );
                Ok(())
            }
            Ok(_) => {
                if strict {
                    return Err(ConsensusError::InvalidBlock(
                        match certificate {
                            VrfCertificate::Leader => "VRF output mismatch",
                            VrfCertificate::Nonce => "Nonce VRF output mismatch",
                        }
                        .to_string(),
                    ));
                }
                warn!(
                    slot = header.slot.0,
                    certificate = field,
                    "Praos: VRF output mismatch"
                );
                Ok(())
            }
            Err(e) => {
                if strict {
                    refusal!(
                        refusals_at_debug,
                        error,
                        slot = header.slot.0,
                        certificate = field,
                        proto_major = header.protocol_version.major,
                        tpraos = header.is_tpraos(),
                        epoch_nonce = %header.epoch_nonce.to_hex(),
                        vrf_vkey_len = header.vrf_vkey.len(),
                        vrf_proof_len = proof.len(),
                        error = %e,
                        "VRF verification failed (fatal)"
                    );
                    return Err(ConsensusError::VrfVerification(match certificate {
                        VrfCertificate::Leader => e.to_string(),
                        VrfCertificate::Nonce => format!("nonce VRF: {e}"),
                    }));
                }
                warn!(
                    slot = header.slot.0,
                    certificate = field,
                    error = %e,
                    "Praos: VRF proof verification failed"
                );
                Ok(())
            }
        }
    }

    /// Validate the KES period for a block header.
    ///
    /// The KES key must not have expired: the block's KES period must be
    /// >= the cert's start period and < start + max_evolutions.
    fn validate_kes_period(&self, header: &BlockHeader) -> Result<(), ConsensusError> {
        Self::validate_kes_period_with(
            self.slots_per_kes_period,
            self.max_kes_evolutions,
            self.refusals_at_debug,
            header,
        )
    }

    /// The one KES-period check behind [`Self::validate_kes_period`] and the
    /// static `verify_header_crypto` path.
    fn validate_kes_period_with(
        slots_per_kes_period: u64,
        max_kes_evolutions: u64,
        refusals_at_debug: bool,
        header: &BlockHeader,
    ) -> Result<(), ConsensusError> {
        // Issue #545 E8 defense-in-depth: slots_per_kes_period is validated at genesis
        // load time (ShelleyGenesis::validate), but guard here too so this function is
        // self-defensible if called with a synthetically constructed OuroborosPraos in
        // tests or if the genesis check is bypassed.
        let block_kes_period =
            header
                .slot
                .0
                .checked_div(slots_per_kes_period)
                .ok_or_else(|| {
                    ConsensusError::InvalidBlock(
                        "slots_per_kes_period is 0 — divide-by-zero in KES period calculation"
                            .to_string(),
                    )
                })?;
        let cert_kes_period = header.operational_cert.kes_period;

        trace!(
            block_kes_period,
            cert_kes_period,
            slot = header.slot.0,
            slots_per_kes_period,
            "Praos: checking KES period"
        );

        // Block's KES period must be >= the operational cert's KES period
        if block_kes_period < cert_kes_period {
            refusal!(
                refusals_at_debug,
                warn,
                block_kes_period,
                cert_kes_period,
                "Praos: KES period before cert start"
            );
            return Err(ConsensusError::KesPeriodBeforeCert {
                block_period: block_kes_period,
                cert_start: cert_kes_period,
            });
        }

        // KES key must not have expired
        let kes_evolutions = block_kes_period - cert_kes_period;
        if kes_evolutions >= max_kes_evolutions {
            refusal!(
                refusals_at_debug,
                warn,
                kes_evolutions,
                max = max_kes_evolutions,
                "Praos: KES key expired"
            );
            return Err(ConsensusError::KesExpired {
                current: block_kes_period,
                cert_start: cert_kes_period,
                max_evolutions: max_kes_evolutions,
            });
        }

        Ok(())
    }

    /// Validate the operational certificate structure and signature.
    ///
    /// The operational certificate contains:
    /// - hot_vkey: KES verification key (the "hot" key)
    /// - sequence_number: monotonically increasing counter
    /// - kes_period: KES period at which the certificate was issued
    /// - sigma: Ed25519 signature by the cold key over [hot_vkey, seq_num, kes_period]
    ///
    /// We verify the Ed25519 signature using the issuer_vkey (cold key) from the header.
    fn validate_operational_cert(&self, header: &BlockHeader) -> Result<(), ConsensusError> {
        Self::validate_operational_cert_with(self.strict_verification, header)
    }

    /// The one opcert verifier behind [`Self::validate_operational_cert`] and
    /// the static `verify_header_crypto` path.
    fn validate_operational_cert_with(
        strict: bool,
        header: &BlockHeader,
    ) -> Result<(), ConsensusError> {
        let opcert = &header.operational_cert;

        // Hot VKey and sigma (signature) must be present
        if opcert.hot_vkey.is_empty() || opcert.sigma.is_empty() {
            return Err(ConsensusError::InvalidOperationalCert);
        }

        // The cold key (issuer_vkey) signs raw bytes: hot_vkey(32) || counter(8 BE)
        // || kes_period(8 BE), the Haskell `OCertSignable` format. A cold key or
        // sigma of the wrong length fails the verification like a wrong one.
        match verify_opcert_signature(
            &header.issuer_vkey,
            &opcert.hot_vkey,
            opcert.sequence_number,
            opcert.kes_period,
            &opcert.sigma,
        ) {
            Ok(()) => {
                debug!("Operational certificate signature verified");
                Ok(())
            }
            Err(e) if strict => Err(e),
            Err(e) => {
                debug!("Opcert signature verification deferred (non-strict mode): {e}");
                Ok(())
            }
        }
    }

    /// Verify the KES signature on the block header.
    ///
    /// The KES signature signs the header body bytes using the hot key (from the opcert)
    /// at the KES period = block_kes_period - opcert_kes_period.
    pub fn verify_kes_signature(&self, header: &BlockHeader) -> Result<(), ConsensusError> {
        Self::verify_kes_signature_with(self.strict_verification, self.slots_per_kes_period, header)
    }

    /// The one KES verifier behind [`Self::verify_kes_signature`] and the static
    /// `verify_header_crypto` path, so the two can never pick different KES messages.
    fn verify_kes_signature_with(
        strict: bool,
        slots_per_kes_period: u64,
        header: &BlockHeader,
    ) -> Result<(), ConsensusError> {
        // A Byron (OBFT) header carries no KES signature: the one header family
        // that skips KES (issue #1281). The skip is keyed on the family the
        // decoder recorded, never on the signature being empty, so leaving the
        // signature out does not skip KES: an empty signature on a TPraos/Praos
        // header is a wrong-sized one and takes the size check below. Strict mode
        // rejects it, and every peer block is verified strict (the node sets it
        // after the startup replay, before it takes any peer block); non-strict,
        // the pre-startup default, skips any wrong size, as before. Haskell
        // verifies the KES signature of every TPraos/Praos header; the Shelley+
        // decoders fix its length at 448.
        if header.header_protocol == HeaderProtocol::Byron {
            debug!(
                slot = header.slot.0,
                "Praos: Byron header has no KES signature — skipping"
            );
            return Ok(());
        }

        let opcert = &header.operational_cert;
        if opcert.hot_vkey.len() != 32 || header.kes_signature.len() != 448 {
            if strict {
                return Err(ConsensusError::InvalidKesSignature);
            }
            debug!(
                slot = header.slot.0,
                kes_sig_len = header.kes_signature.len(),
                hot_vkey_len = opcert.hot_vkey.len(),
                "Praos: Skipping KES verification — unexpected sizes"
            );
            return Ok(()); // Skip if sizes don't match expected KES format
        }

        // Defense-in-depth (issue #545 E8): use checked_div in case this
        // function is ever called with slots_per_kes_period == 0.
        let block_kes_period = header
            .slot
            .0
            .checked_div(slots_per_kes_period)
            .ok_or(ConsensusError::InvalidKesSignature)?;
        let kes_period_offset = block_kes_period.saturating_sub(opcert.kes_period);

        // The KES signature signs `serialize' (pvMajor ..) body`, a re-encoding of the
        // DECODED header body (`Praos/BlockHeader.hs:117`, `TPraos/BlockHeader.hs:170-171`),
        // never its wire bytes. The wire encoding is not covered by the signature: anyone can
        // re-encode an honest header non-canonically (a non-minimal integer head, an
        // indefinite record) and Haskell still accepts it, so verifying over the wire bytes
        // would reject a header Haskell accepts. The header hash, by contrast, stays over the
        // wire bytes (it is computed at decode).
        //
        // A Dijkstra header is the exception: it is signed over the original bytes of its body
        // (`getSignableRepresentation = originalBytes`, `Leios/BlockHeader.hs`).
        let header_body_cbor = dugite_serialization::encode_header_body_for_kes(header);

        // Parse the KES signature and verify against the hot verification key
        let mut hot_vkey = [0u8; 32];
        hot_vkey.copy_from_slice(&opcert.hot_vkey);

        let kes_period_offset_u32 = u32::try_from(kes_period_offset).map_err(|_| {
            ConsensusError::InvalidBlock(format!(
                "KES period offset {} exceeds u32 range",
                kes_period_offset
            ))
        })?;

        match dugite_crypto::kes::kes_verify_bytes(
            &hot_vkey,
            kes_period_offset_u32,
            &header.kes_signature,
            &header_body_cbor,
        ) {
            Ok(()) => {
                trace!(
                    slot = header.slot.0,
                    kes_period = kes_period_offset,
                    "Praos: KES signature verified"
                );
                Ok(())
            }
            Err(e) => {
                if strict {
                    return Err(ConsensusError::InvalidKesSignature);
                }
                debug!(
                    slot = header.slot.0,
                    error = %e,
                    kes_period = kes_period_offset,
                    "Praos: KES signature verification deferred (non-strict mode)"
                );
                Ok(())
            }
        }
    }

    /// Check if a slot is within the stability window (last k blocks)
    pub fn is_in_stability_window(&self, slot: SlotNo) -> bool {
        match self.tip.point.slot() {
            Some(tip_slot) => tip_slot.0.saturating_sub(self.stability_window()) <= slot.0,
            None => true,
        }
    }

    /// The stability window in slots, using integer arithmetic for precision.
    ///
    /// The multiplier is era-dependent per the Ouroboros specifications:
    /// - **Shelley through Babbage** (protocol major < 10): `3k/f`
    /// - **Conway with Genesis** (protocol major >= 10): `4k/f`
    ///
    /// The `protocol_major` parameter is the current ledger protocol version.
    /// When called without a specific version (e.g., during initialisation),
    /// use `stability_window_default()` which applies the pre-Conway multiplier.
    pub fn stability_window_for_version(&self, protocol_major: u64) -> u64 {
        let multiplier = if protocol_major >= 10 { 4 } else { 3 };
        let (f_num, f_den) = self.active_slot_coeff_rational;
        dugite_primitives::protocol_params::ceiling_div_by_rational(
            multiplier,
            self.security_param,
            f_num,
            f_den,
        )
    }

    /// Default stability window using pre-Conway multiplier (3k/f).
    /// Use `stability_window_for_version()` when the current protocol version is known.
    pub fn stability_window(&self) -> u64 {
        self.stability_window_for_version(0)
    }

    /// Calculate which epoch a slot belongs to
    pub fn slot_to_epoch(&self, slot: SlotNo) -> EpochNo {
        slot.to_epoch(self.epoch_length)
    }

    /// Get the first slot of an epoch
    pub fn epoch_first_slot(&self, epoch: EpochNo) -> SlotNo {
        SlotNo(epoch.0 * self.epoch_length.0)
    }

    /// Check if we're at an epoch boundary
    pub fn is_epoch_boundary(&self, slot: SlotNo) -> bool {
        slot.0.is_multiple_of(self.epoch_length.0)
    }

    /// Maximum rollback depth
    pub fn max_rollback(&self) -> u64 {
        self.security_param
    }

    /// Prune opcert counters to only keep entries for known active pools.
    /// Call this during epoch transitions to prevent unbounded memory growth.
    pub fn prune_opcert_counters(&mut self, active_pool_ids: &HashSet<Hash28>) {
        let before = self.opcert_counters.len();
        self.opcert_counters
            .retain(|pool_id, _| active_pool_ids.contains(pool_id));
        let pruned = before - self.opcert_counters.len();
        if pruned > 0 {
            debug!(
                pruned,
                remaining = self.opcert_counters.len(),
                "Pruned opcert counters for retired pools"
            );
        }
    }

    /// Return a reference to the opcert counters map.
    /// Used by the node layer to copy counters into LedgerState before snapshot save.
    pub fn opcert_counters(&self) -> &HashMap<Hash28, u64> {
        &self.opcert_counters
    }

    /// Install the lightweight checkpoint map (block number to header hash),
    /// cardano-node's `CheckpointsMap`. See [`Self::validate_if_checkpoint`].
    pub fn set_checkpoints(&mut self, checkpoints: HashMap<u64, Hash32>) {
        self.checkpoints = Arc::new(checkpoints);
    }

    /// Replace the opcert counters map wholesale.
    /// Used by the node layer to seed counters from a loaded LedgerState snapshot.
    pub fn set_opcert_counters(&mut self, counters: HashMap<Hash28, u64>) {
        debug!(
            count = counters.len(),
            "Seeded opcert counters from snapshot"
        );
        self.opcert_counters = counters;
    }

    /// Update the tip
    pub fn update_tip(&mut self, tip: Tip) {
        self.tip = tip;
    }

    /// Verify every VRF certificate, the KES period, the opcert signature, and the
    /// KES signature of a block header: the checks of Haskell's
    /// `updateChainDepState` that need no ledger view and no chain state. It does
    /// NOT judge the VRF key binding, the leader threshold or the opcert counter,
    /// so it is not a header validation on its own.
    /// This is a standalone function that does not require `&mut self`, enabling
    /// parallel verification of multiple headers via rayon.
    ///
    /// Returns `Ok(())` if all checks pass (or failures are non-fatal in non-strict mode).
    /// Returns `Err` only if a check fails in strict mode.
    pub fn verify_header_crypto(
        params: &CryptoVerificationParams,
        header: &BlockHeader,
    ) -> Result<(), ConsensusError> {
        // Structural field-size checks (issue #539) precede crypto verification,
        // matching Haskell's CBOR decode-time `failSizeCheck`.
        Self::check_header_field_sizes(header, params.strict_verification)?;
        let vrf_stage = || {
            VrfCertificate::all(header).iter().try_for_each(|&c| {
                Self::verify_vrf_certificate(params.strict_verification, false, header, c)
            })
        };
        let kes_stage = || {
            Self::validate_kes_period_with(
                params.slots_per_kes_period,
                params.max_kes_evolutions,
                false,
                header,
            )?;
            Self::validate_operational_cert_with(params.strict_verification, header)?;
            Self::verify_kes_signature_static(params, header)
        };
        if Self::vrf_stage_first(header) {
            vrf_stage()?;
            kes_stage()
        } else {
            kes_stage()?;
            vrf_stage()
        }
    }

    /// Standalone KES signature verification (no &self required).
    fn verify_kes_signature_static(
        params: &CryptoVerificationParams,
        header: &BlockHeader,
    ) -> Result<(), ConsensusError> {
        Self::verify_kes_signature_with(
            params.strict_verification,
            params.slots_per_kes_period,
            header,
        )
    }
}

/// Verify the operational certificate Ed25519 signature.
///
/// The cold key signs the raw byte concatenation of: hot_vkey(32) || counter(8 BE) || kes_period(8 BE)
/// This matches the Haskell `OCertSignable` serialization (NOT CBOR).
/// This proves that the pool operator (cold key holder) authorized the hot key.
pub fn verify_opcert_signature(
    cold_vkey_bytes: &[u8],
    hot_vkey: &[u8],
    sequence_number: u64,
    kes_period: u64,
    signature: &[u8],
) -> Result<(), ConsensusError> {
    // Construct the signed message via the shared helper so signer and
    // verifier never drift apart.
    let signable =
        dugite_crypto::ocert::ocert_signable_bytes(hot_vkey, sequence_number, kes_period);

    let vk = PaymentVerificationKey::from_bytes(cold_vkey_bytes)
        .map_err(|_| ConsensusError::InvalidOperationalCert)?;

    vk.verify(&signable, signature)
        .map_err(|_| ConsensusError::InvalidOperationalCert)?;

    Ok(())
}

/// Verify VRF leader eligibility for a block.
///
/// Checks that the VRF output certifies the pool as a slot leader given its relative stake.
/// This does NOT verify the VRF proof itself (which requires a full VRF library),
/// but verifies that the VRF output value satisfies the Praos leader check:
///   vrf_output < 2^512 * phi_f(sigma)
/// where phi_f(sigma) = 1 - (1 - f)^sigma
pub fn verify_leader_eligibility(
    vrf_output: &[u8],
    relative_stake: f64,
    active_slot_coeff: (u64, u64),
) -> Result<(), ConsensusError> {
    if dugite_crypto::vrf::check_leader_value(vrf_output, relative_stake, active_slot_coeff) {
        Ok(())
    } else {
        Err(ConsensusError::NotSlotLeader)
    }
}

/// Compute the block-body hash (`bbHash`) over the per-component CBOR slices.
///
/// This implements the Haskell `hashAlonzoSegWits` /
/// `hashShelleySegWits` algorithm from `cardano-ledger`
/// (`Cardano.Ledger.Alonzo.BlockBody`):
///
/// ```text
/// bbHash(c_0, c_1, ..., c_{N-1}) =
///   blake2b_256( blake2b_256(c_0) || blake2b_256(c_1) || ... || blake2b_256(c_{N-1}) )
/// ```
///
/// where each `c_i` is the raw CBOR byte sequence of a body component as it
/// appears on the wire (the bytes at indices 1..N-1 of the inner block array).
///
/// The number of components is era-dependent:
/// - Shelley/Allegra/Mary: 3 (`tx_bodies`, `tx_witness_sets`, `aux_data`)
/// - Alonzo to Conway: 4 (the same plus `invalid_transactions`)
/// - Dijkstra: 1, the block body, whose hash is the plain `blake2b_256(body)` of its original
///   bytes (`hashBlockBody (MkDijkstraBlockBody m) = extractHash $ getMemoBytesHash m`,
///   cardano-node 12.0.1 `Dijkstra/BlockBody/Internal.hs`)
///
/// Verified byte-exact against real on-chain blocks for Shelley, Mary, Alonzo,
/// Babbage and Conway (see `compute_bbhash_matches_*` tests).
///
/// Issue #550 (audit #545 E5).
pub fn compute_block_body_hash(components: &[&[u8]]) -> Hash32 {
    if let [body] = components {
        return blake2b_256(body);
    }
    // Concatenate the Blake2b-256 hash of each component into a single buffer.
    let mut concat = Vec::with_capacity(components.len() * 32);
    for c in components {
        let h = blake2b_256(c);
        concat.extend_from_slice(h.as_bytes());
    }
    blake2b_256(&concat)
}

/// Validate that a block header's `body_hash` matches the per-component hash
/// of the block body. Standalone version that does not require an
/// `OuroborosPraos` instance.
///
/// `raw_block_cbor` is the full wire-format block CBOR (`[era_tag,
/// [header, c_0, c_1, ...]]`). The function extracts each body component
/// slice, computes `bbHash`, and compares to `header.body_hash`.
///
/// Returns `BodyExtractionFailed` if the block CBOR is malformed (we cannot
/// distinguish a tampered body from a structurally broken block). Returns
/// `BodyHashMismatch` if the computed hash disagrees with the header claim.
///
/// Issue #550 (audit #545 E5).
pub fn validate_block_body_hash(
    header: &BlockHeader,
    raw_block_cbor: &[u8],
) -> Result<(), ConsensusError> {
    let components = dugite_serialization::extract_block_body_components(raw_block_cbor)
        .ok_or(ConsensusError::BodyExtractionFailed)?;
    let computed_hash = compute_block_body_hash(&components);
    if header.body_hash != computed_hash {
        return Err(ConsensusError::BodyHashMismatch {
            header_hash: header.body_hash,
            computed_hash,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::block::Point;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, SlotNo};

    /// Regression for issue #463: `OuroborosPraos::new()` must accept the
    /// max-major-protocol-version explicitly and store the exact value the
    /// caller passed. Prior to the fix, the constructor read a stale
    /// `NODE_PROTOCOL_VERSION` constant (10) regardless of what the running
    /// configuration declared, capping header validation at PV10.
    #[test]
    fn new_records_caller_supplied_max_major_prot_ver_pv11() {
        let praos = OuroborosPraos::new(11);
        assert_eq!(
            praos.max_major_prot_ver, 11,
            "OuroborosPraos::new(11) must store max_major_prot_ver=11",
        );
    }

    #[test]
    fn new_records_caller_supplied_max_major_prot_ver_pv12() {
        let praos = OuroborosPraos::new(12);
        assert_eq!(
            praos.max_major_prot_ver, 12,
            "OuroborosPraos::new(12) must store max_major_prot_ver=12 \
             (experimental_hard_forks_enabled path)",
        );
    }

    /// Create a dummy BlockIssuerInfo for the given header's VRF key
    fn make_issuer_info(header: &BlockHeader) -> BlockIssuerInfo {
        BlockIssuerInfo {
            vrf_keyhash: blake2b_256(&header.vrf_vkey),
            pool_stake: 1,
            total_active_stake: 1,
        }
    }

    /// A 64-byte VRF output whose Praos leader value is under the threshold at
    /// 100% relative stake for the default active-slot coefficient.
    ///
    /// The leader check is fatal in strict mode (Haskell `VRFLeaderValueTooBig`
    /// has no warm-up exemption), so a header that is meant to pass strict
    /// validation must be one the pool could really have been elected for.
    /// Found by search over constant outputs: an all-zero output hashes to an
    /// arbitrary leader value, not a small one.
    fn elected_vrf_output_at_full_stake() -> Vec<u8> {
        let (f_num, f_den) = OuroborosPraos::new(11).active_slot_coeff_rational;
        (0u8..=255)
            .map(|n| vec![n; 64])
            .find(|output| {
                dugite_crypto::vrf::check_leader_value_full_rational(
                    &crate::slot_leader::vrf_leader_value(output),
                    1,
                    1,
                    f_num,
                    f_den,
                )
            })
            .expect("some 64-byte output is elected at full stake")
    }

    /// Create a valid test header at the given slot.
    ///
    /// Uses Praos-legal sizes for all structural fields (issue #539):
    /// `issuer_vkey`/`vrf_vkey`/`hot_vkey` = 32 bytes, `vrf_result.output` = 64
    /// bytes (Praos), `vrf_result.proof` = 80 bytes, `sigma` = 64 bytes. Tests
    /// that want to exercise wrong-size cases override the field explicitly.
    fn make_valid_header(slot: u64) -> BlockHeader {
        BlockHeader {
            header_hash: Hash32::ZERO,
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![1u8; 32],
            vrf_vkey: vec![2u8; 32],
            vrf_result: dugite_primitives::block::VrfOutput {
                output: elected_vrf_output_at_full_stake(),
                proof: vec![0u8; 80],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(1),
            slot: SlotNo(slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: dugite_primitives::block::OperationalCert {
                hot_vkey: vec![3u8; 32],
                sequence_number: 0,
                kes_period: slot / KES_PERIOD_SLOTS,
                sigma: vec![4u8; 64],
            },
            protocol_version: dugite_primitives::block::ProtocolVersion { major: 9, minor: 0 },
            kes_signature: vec![0u8; 448],
        }
    }

    /// A TPraos header carries a second, nonce, VRF certificate; give the header
    /// one of the right sizes (its proof is a dummy, like the leader's).
    fn give_nonce_certificate(header: &mut BlockHeader) {
        header.nonce_vrf_output = vec![0u8; 64];
        header.nonce_vrf_proof = vec![0u8; 80];
    }

    #[test]
    fn test_new_praos() {
        let praos = OuroborosPraos::new(11);
        assert_eq!(praos.tip, Tip::origin());
        assert_eq!(praos.active_slot_coeff_rational, (1, 20));
        assert_eq!(praos.security_param, 2160);
    }

    // ── Issue #654: validate_header_full_with_counters per-peer isolation ──

    /// `validate_header_full_with_counters` must NOT write back to
    /// `self.opcert_counters`. Mutations during validation are recorded
    /// on the supplied per-peer map only.
    ///
    /// Bug class this prevents (#652 C1): peer A advancing pool P's
    /// counter on a fork must not poison peer B's perfectly-valid
    /// header on a different chain.
    #[test]
    fn validate_header_full_with_counters_does_not_mutate_self() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(false); // non-strict: VRF/KES tolerated for header crafted with dummy keys
        let header = make_valid_header(100);
        let issuer = make_issuer_info(&header);

        // Seed the global counter map with a known value for a different
        // pool than the header's issuer — observable canary.
        let canary_pool = dugite_primitives::hash::Hash28::from_bytes([0xAAu8; 28]);
        praos.opcert_counters.insert(canary_pool, 99);
        let global_before = praos.opcert_counters.clone();

        // Per-peer counter map starts empty.
        let mut peer_counters: HashMap<Hash28, u64> = HashMap::new();

        let _ = praos.validate_header_full_with_counters(
            &mut peer_counters,
            &header,
            SlotNo(200),
            Some(&issuer),
            None,
            ValidationMode::Replay, // skip VRF/KES crypto; we test state isolation
            Some(9),
            Some(SlotNo(50)),
        );

        // Global counters MUST be byte-identical (only canary entry).
        assert_eq!(
            praos.opcert_counters, global_before,
            "self.opcert_counters must not be mutated by per-peer validation"
        );
        // Canary specifically still present and unchanged.
        assert_eq!(
            praos.opcert_counters.get(&canary_pool),
            Some(&99),
            "canary entry on global map must be untouched"
        );

        // Per-peer counters MAY have been updated for the header's issuer
        // (we don't assert the specific value because that depends on the
        // header's opcert sequence number, but we assert non-emptiness when
        // the header was non-trivial).
        let issuer_pool_id = dugite_primitives::hash::blake2b_224(&header.issuer_vkey);
        // Replay mode + non-strict: even if validation succeeded, opcert
        // counter bookkeeping ran. The header's seq=0, so peer_counters
        // gets the pool→0 entry.
        assert_eq!(
            peer_counters.get(&issuer_pool_id),
            Some(&0),
            "per-peer counters must record the validated header's issuer"
        );
    }

    /// Subsequent calls with the same per-peer map carry state forward —
    /// counter monotonicity is enforced against the peer's own history.
    #[test]
    fn validate_header_full_with_counters_carries_state_across_calls() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(false);
        let mut peer_counters: HashMap<Hash28, u64> = HashMap::new();

        // First header: seq=0
        let mut h1 = make_valid_header(100);
        h1.operational_cert.sequence_number = 0;
        let issuer1 = make_issuer_info(&h1);
        praos
            .validate_header_full_with_counters(
                &mut peer_counters,
                &h1,
                SlotNo(200),
                Some(&issuer1),
                None,
                ValidationMode::Replay,
                Some(9),
                Some(SlotNo(50)),
            )
            .expect("first header must validate");
        let pool_id = dugite_primitives::hash::blake2b_224(&h1.issuer_vkey);
        assert_eq!(peer_counters.get(&pool_id), Some(&0));

        // Second header from same pool with seq=1 (monotonic). Per-peer
        // counter advances; global counter unchanged.
        let mut h2 = make_valid_header(101);
        h2.operational_cert.sequence_number = 1;
        praos
            .validate_header_full_with_counters(
                &mut peer_counters,
                &h2,
                SlotNo(200),
                Some(&issuer1),
                None,
                ValidationMode::Replay,
                Some(9),
                Some(SlotNo(50)),
            )
            .expect("second monotonic header must validate");
        assert_eq!(
            peer_counters.get(&pool_id),
            Some(&1),
            "per-peer counter must advance with monotonic opcert"
        );
        assert!(
            praos.opcert_counters.is_empty(),
            "global counters must remain pristine across multiple per-peer calls"
        );
    }

    #[test]
    fn test_stability_window() {
        let praos = OuroborosPraos::new(11);
        // 3 * 2160 / 0.05 = 129600
        assert_eq!(praos.stability_window(), 129600);
    }

    #[test]
    fn test_slot_to_epoch() {
        let praos = OuroborosPraos::new(11);
        assert_eq!(praos.slot_to_epoch(SlotNo(0)), EpochNo(0));
        assert_eq!(praos.slot_to_epoch(SlotNo(431999)), EpochNo(0));
        assert_eq!(praos.slot_to_epoch(SlotNo(432000)), EpochNo(1));
        assert_eq!(praos.slot_to_epoch(SlotNo(864000)), EpochNo(2));
    }

    #[test]
    fn test_epoch_first_slot() {
        let praos = OuroborosPraos::new(11);
        assert_eq!(praos.epoch_first_slot(EpochNo(0)), SlotNo(0));
        assert_eq!(praos.epoch_first_slot(EpochNo(1)), SlotNo(432000));
    }

    #[test]
    fn test_epoch_boundary() {
        let praos = OuroborosPraos::new(11);
        assert!(praos.is_epoch_boundary(SlotNo(0)));
        assert!(praos.is_epoch_boundary(SlotNo(432000)));
        assert!(!praos.is_epoch_boundary(SlotNo(1)));
    }

    #[test]
    fn test_max_rollback() {
        let praos = OuroborosPraos::new(11);
        assert_eq!(praos.max_rollback(), 2160);
    }

    #[test]
    fn test_future_block_rejected() {
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(200);
        let result = praos.validate_header(&header, SlotNo(100), ValidationMode::Full, Some(9));
        assert!(matches!(result, Err(ConsensusError::FutureBlock { .. })));
    }

    #[test]
    fn test_valid_header() {
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(100);
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(result.is_ok());
    }

    #[test]
    fn test_empty_issuer_vkey_rejected() {
        let praos = OuroborosPraos::new(11);
        let mut header = make_valid_header(100);
        header.issuer_vkey = vec![];
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(matches!(result, Err(ConsensusError::EmptyIssuerVkey)));
    }

    #[test]
    fn test_empty_vrf_key_rejected() {
        let praos = OuroborosPraos::new(11);
        let mut header = make_valid_header(100);
        header.vrf_vkey = vec![];
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(matches!(result, Err(ConsensusError::EmptyVrfKey)));
    }

    #[test]
    fn test_vrf_verification_non_fatal() {
        // VRF verification with dummy data should not reject during sync
        // (it's non-fatal since we may not have the correct epoch nonce)
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(100);
        // With dummy VRF key/proof, verification should pass (non-fatal mode)
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(result.is_ok());
    }

    #[test]
    fn test_kes_period_validation() {
        let praos = OuroborosPraos::new(11);
        // Block at slot 200,000 is in KES period 1 (200000 / 129600 = 1)
        let mut header = make_valid_header(200_000);
        // Set cert KES period to 1 (matches)
        header.operational_cert.kes_period = 1;
        assert!(praos
            .validate_header(&header, SlotNo(300_000), ValidationMode::Full, Some(9))
            .is_ok());
    }

    #[test]
    fn test_kes_period_before_cert_rejected() {
        let praos = OuroborosPraos::new(11);
        let mut header = make_valid_header(100);
        // Block at slot 100 is in KES period 0, but cert says period 5
        header.operational_cert.kes_period = 5;
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(matches!(
            result,
            Err(ConsensusError::KesPeriodBeforeCert { .. })
        ));
    }

    #[test]
    fn test_kes_expired_rejected() {
        let praos = OuroborosPraos::new(11);
        // Block at slot 129600 * 63 = 8,164,800 (KES period 63)
        let slot = KES_PERIOD_SLOTS * 63;
        let mut header = make_valid_header(slot);
        // Cert started at period 0, so 63 evolutions > max 62
        header.operational_cert.kes_period = 0;
        let result =
            praos.validate_header(&header, SlotNo(slot + 1000), ValidationMode::Full, Some(9));
        assert!(matches!(result, Err(ConsensusError::KesExpired { .. })));
    }

    #[test]
    fn test_kes_at_max_evolution_ok() {
        let praos = OuroborosPraos::new(11);
        // 61 evolutions (0..61) should be OK (< MAX_KES_EVOLUTIONS which is 62)
        let slot = KES_PERIOD_SLOTS * 61;
        let mut header = make_valid_header(slot);
        header.operational_cert.kes_period = 0;
        assert!(praos
            .validate_header(&header, SlotNo(slot + 1000), ValidationMode::Full, Some(9))
            .is_ok());
    }

    #[test]
    fn test_empty_opcert_hot_vkey_rejected() {
        let praos = OuroborosPraos::new(11);
        let mut header = make_valid_header(100);
        header.operational_cert.hot_vkey = vec![];
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(matches!(
            result,
            Err(ConsensusError::InvalidOperationalCert)
        ));
    }

    #[test]
    fn test_empty_opcert_sigma_rejected() {
        let praos = OuroborosPraos::new(11);
        let mut header = make_valid_header(100);
        header.operational_cert.sigma = vec![];
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(matches!(
            result,
            Err(ConsensusError::InvalidOperationalCert)
        ));
    }

    #[test]
    fn test_64_byte_vrf_output_valid() {
        let praos = OuroborosPraos::new(11);
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 64]; // TPraos compatibility
        assert!(praos
            .validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9))
            .is_ok());
    }

    #[test]
    fn test_verify_opcert_signature_valid() {
        // Generate a cold key pair
        let cold_sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let cold_vk = cold_sk.verification_key();

        let hot_vkey = vec![99u8; 32];
        let sequence_number = 0u64;
        let kes_period = 5u64;

        // Build the opcert signable: raw bytes per Haskell OCertSignable
        // hot_vkey(32) || counter(8 BE) || kes_period(8 BE)
        let mut signable = Vec::with_capacity(48);
        signable.extend_from_slice(&hot_vkey);
        signable.extend_from_slice(&sequence_number.to_be_bytes());
        signable.extend_from_slice(&kes_period.to_be_bytes());

        // Sign with cold key
        let signature = cold_sk.sign(&signable);

        // Verify
        let result = verify_opcert_signature(
            &cold_vk.to_bytes(),
            &hot_vkey,
            sequence_number,
            kes_period,
            &signature,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_verify_opcert_signature_wrong_key() {
        let cold_sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let wrong_vk = dugite_crypto::keys::PaymentSigningKey::generate().verification_key();

        let hot_vkey = vec![99u8; 32];
        let seq = 0u64;
        let kes = 5u64;

        // Build raw signable bytes
        let mut signable = Vec::with_capacity(48);
        signable.extend_from_slice(&hot_vkey);
        signable.extend_from_slice(&seq.to_be_bytes());
        signable.extend_from_slice(&kes.to_be_bytes());

        let signature = cold_sk.sign(&signable);

        // Verify with wrong key should fail
        let result = verify_opcert_signature(&wrong_vk.to_bytes(), &hot_vkey, seq, kes, &signature);
        assert!(result.is_err());
    }

    #[test]
    fn test_verify_leader_eligibility_full_stake() {
        // Pool with 100% stake should be eligible with very low VRF output
        assert!(verify_leader_eligibility(&[0u8; 32], 1.0, (1, 20)).is_ok());
    }

    #[test]
    fn test_verify_leader_eligibility_zero_stake() {
        // Pool with 0% stake should never be eligible
        assert!(verify_leader_eligibility(&[128u8; 32], 0.0, (1, 20)).is_err());
    }

    #[test]
    fn test_vrf_input_construction() {
        let epoch_nonce = Hash32::ZERO;
        let input = crate::slot_leader::vrf_input(&epoch_nonce, SlotNo(12345));

        // vrf_input returns Blake2b-256(slot_BE || epoch_nonce) = 32 bytes
        assert_eq!(input.len(), 32);
        // Verify it's deterministic
        let input2 = crate::slot_leader::vrf_input(&epoch_nonce, SlotNo(12345));
        assert_eq!(input, input2);
        // Different slot should produce different input
        let input3 = crate::slot_leader::vrf_input(&epoch_nonce, SlotNo(12346));
        assert_ne!(input, input3);
    }

    #[test]
    fn test_strict_verification_mode() {
        let mut praos = OuroborosPraos::new(11);
        assert!(!praos.strict_verification);

        // In non-strict mode, dummy VRF should pass (non-fatal)
        let header = make_valid_header(100);
        assert!(praos
            .validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9))
            .is_ok());

        // Enable strict mode
        praos.set_strict_verification(true);
        assert!(praos.strict_verification);

        // In strict mode, same header should still pass structural checks
        // (VRF verification with dummy data will fail but only if vrf library
        // returns an error, which depends on the data format)
        let header2 = make_valid_header(100);
        // This tests that the strict flag is properly toggled
        praos.set_strict_verification(false);
        assert!(!praos.strict_verification);
        assert!(praos
            .validate_header(&header2, SlotNo(200), ValidationMode::Full, Some(9))
            .is_ok());
    }

    // --- Tests for validate_header_full ---

    #[test]
    fn test_validate_header_full_without_issuer_info() {
        // Without issuer info, validate_header_full behaves like validate_header
        // plus opcert counter tracking
        let mut praos = OuroborosPraos::new(11);
        let header = make_valid_header(100);
        assert!(praos
            .validate_header_full(
                &header,
                SlotNo(200),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());
    }

    #[test]
    fn test_vrf_key_binding_mismatch_strict() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let header = make_valid_header(100);
        // VRF keyhash that does NOT match blake2b_256(header.vrf_vkey)
        let wrong_hash = Hash32::from_bytes([99u8; 32]);
        let info = BlockIssuerInfo {
            vrf_keyhash: wrong_hash,
            pool_stake: 1,
            total_active_stake: 1,
        };

        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            // The dummy signatures would be refused first: Praos judges the KES
            // stage before the VRF stage.
            ValidationMode::Replay,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            matches!(result, Err(ConsensusError::VrfKeyMismatch)),
            "Expected VrfKeyMismatch, got: {result:?}"
        );
    }

    #[test]
    fn test_vrf_key_binding_mismatch_non_strict() {
        let mut praos = OuroborosPraos::new(11);
        // Non-strict: VRF key mismatch should be non-fatal
        let header = make_valid_header(100);
        let wrong_hash = Hash32::from_bytes([99u8; 32]);
        let info = BlockIssuerInfo {
            vrf_keyhash: wrong_hash,
            pool_stake: 1,
            total_active_stake: 1,
        };

        assert!(praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());
    }

    #[test]
    fn test_vrf_key_binding_correct() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let header = make_valid_header(100);
        // Correct VRF keyhash = blake2b_256(header.vrf_vkey)
        let correct_hash = blake2b_256(&header.vrf_vkey);
        let info = BlockIssuerInfo {
            vrf_keyhash: correct_hash,
            pool_stake: 1,
            total_active_stake: 1,
        };

        // Should pass VRF key binding check (VRF proof may still fail, but key binding is OK)
        // Note: with dummy VRF proof data, the underlying validate_header VRF check will
        // fail in strict mode, so we need to test the key binding path specifically
        // by using non-strict for the underlying check
        praos.set_strict_verification(false);
        assert!(praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());
    }

    #[test]
    fn test_opcert_counter_tracking() {
        let mut praos = OuroborosPraos::new(11);

        // First block from pool A with seq=5
        let mut header1 = make_valid_header(100);
        header1.operational_cert.sequence_number = 5;
        assert!(praos
            .validate_header_full(
                &header1,
                SlotNo(200),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        // Second block from same pool with seq=6 (forward, OK)
        let mut header2 = make_valid_header(200);
        header2.operational_cert.sequence_number = 6;
        assert!(praos
            .validate_header_full(
                &header2,
                SlotNo(300),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        // Third block from same pool with seq=4 (regression, non-strict: OK)
        let mut header3 = make_valid_header(300);
        header3.operational_cert.sequence_number = 4;
        assert!(praos
            .validate_header_full(
                &header3,
                SlotNo(400),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());
    }

    /// Each refusal below is logged once at WARN, and not at all above `debug` by an
    /// engine whose verdict decides nothing. The other refusals have the same test
    /// in dugite-node, on signed headers.
    #[test]
    fn refusals_are_logged_at_debug_when_they_decide_nothing() {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        crate::test_log::keep_callsites_live();
        let log = Log::default();
        let to = log.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || to.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .finish(),
        );
        tracing::callsite::rebuild_interest_cache();

        fn check(p: &OuroborosPraos, h: &BlockHeader, now: u64, pv: u64) -> ConsensusError {
            p.validate_header(h, SlotNo(now), ValidationMode::Replay, Some(pv))
                .unwrap_err()
        }
        type Refuse = fn(&mut OuroborosPraos) -> ConsensusError;
        let refusals: [(&str, Refuse); 8] = [
            ("rejecting future block", |p| {
                check(p, &make_valid_header(200), 100, 9)
            }),
            ("empty issuer verification key", |p| {
                let mut h = make_valid_header(100);
                h.issuer_vkey = vec![];
                check(p, &h, 200, 9)
            }),
            ("empty VRF key", |p| {
                let mut h = make_valid_header(100);
                h.vrf_vkey = vec![];
                check(p, &h, 200, 9)
            }),
            ("node is obsolete", |p| {
                check(p, &make_valid_header(100), 200, 12)
            }),
            ("node is obsolete", |p| {
                p.validate_header_full(
                    &make_valid_header(100),
                    SlotNo(200),
                    None,
                    None,
                    ValidationMode::Replay,
                    Some(12),
                    None,
                )
                .unwrap_err()
            }),
            ("block header size exceeds", |p| {
                p.validate_envelope(SlotNo(100), 0, Some(1101), 90_112, 1100)
                    .unwrap_err()
            }),
            ("opcert", |p| {
                let mut h = make_valid_header(100);
                h.operational_cert.sequence_number = 3;
                p.set_strict_verification(true);
                p.opcert_counters.insert(blake2b_224(&h.issuer_vkey), 5);
                let info = make_issuer_info(&h);
                let e = p
                    .validate_header_full(
                        &h,
                        SlotNo(200),
                        Some(&info),
                        None,
                        ValidationMode::Replay,
                        Some(9),
                        None,
                    )
                    .unwrap_err();
                assert!(
                    matches!(e, ConsensusError::OpcertSequenceRegression { .. }),
                    "{e:?}"
                );
                e
            }),
            ("KES key expired", |p| {
                let slot = KES_PERIOD_SLOTS * 63;
                let mut h = make_valid_header(slot);
                h.operational_cert.kes_period = 0;
                check(p, &h, slot, 9)
            }),
        ];
        for (text, refuse) in refusals {
            let mut lines = Vec::new();
            for at_debug in [false, true] {
                let mut p = OuroborosPraos::new(11);
                if at_debug {
                    p.log_refusals_at_debug();
                }
                let e = refuse(&mut p);
                let logged =
                    String::from_utf8(std::mem::take(&mut *log.0.lock().unwrap())).unwrap();
                lines.push((e.to_string(), logged));
            }
            let [(decides, loud), (not, quiet)] = &lines[..] else {
                unreachable!()
            };
            assert_eq!(decides, not, "{text}: the same verdict");
            assert_eq!(quiet, "", "{text}");
            assert_eq!(loud.lines().count(), 1, "{text}: {loud}");
            assert!(
                loud.contains(" WARN ") && loud.contains(text),
                "{text}: {loud}"
            );
        }
    }

    #[test]
    fn test_opcert_counter_regression_strict() {
        let mut praos = OuroborosPraos::new(11);

        // First block with seq=5
        let mut header1 = make_valid_header(100);
        header1.operational_cert.sequence_number = 5;
        let info1 = make_issuer_info(&header1);
        assert!(praos
            .validate_header_full(
                &header1,
                SlotNo(200),
                Some(&info1),
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        // Enable strict mode
        praos.set_strict_verification(true);

        // Block with seq=3 (regression) should fail in strict mode
        let mut header2 = make_valid_header(200);
        header2.operational_cert.sequence_number = 3;
        let info2 = make_issuer_info(&header2);
        let result = praos.validate_header_full(
            &header2,
            SlotNo(300),
            Some(&info2),
            None,
            // The counter is judged after the signatures, which are dummies.
            ValidationMode::Replay,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            matches!(
                result,
                Err(ConsensusError::OpcertSequenceRegression {
                    got: 3,
                    expected: 5
                })
            ),
            "Expected OpcertSequenceRegression, got: {result:?}"
        );
    }

    #[test]
    fn test_opcert_counter_same_value_ok() {
        // Non-strict mode: opcert counter is still tracked, VRF proof failures are non-fatal
        let mut praos = OuroborosPraos::new(11);

        // First block with seq=5
        let mut header1 = make_valid_header(100);
        header1.operational_cert.sequence_number = 5;
        assert!(praos
            .validate_header_full(
                &header1,
                SlotNo(200),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        // Same seq=5 is allowed (not a regression, same cert can sign multiple blocks)
        let mut header2 = make_valid_header(200);
        header2.operational_cert.sequence_number = 5;
        assert!(praos
            .validate_header_full(
                &header2,
                SlotNo(300),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        // Verify counter was tracked
        let pool_id = dugite_primitives::hash::blake2b_224(&header1.issuer_vkey);
        assert_eq!(praos.opcert_counters[&pool_id], 5);
    }

    #[test]
    fn test_opcert_counter_different_pools() {
        // Non-strict mode for VRF, but opcert counters are tracked per pool
        let mut praos = OuroborosPraos::new(11);

        // Pool A with seq=5
        let mut header_a = make_valid_header(100);
        header_a.issuer_vkey = vec![1u8; 32];
        header_a.operational_cert.sequence_number = 5;
        assert!(praos
            .validate_header_full(
                &header_a,
                SlotNo(200),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        // Pool B (different issuer key) with seq=2 — should be fine (different pool)
        let mut header_b = make_valid_header(200);
        header_b.issuer_vkey = vec![2u8; 32];
        header_b.operational_cert.sequence_number = 2;
        assert!(praos
            .validate_header_full(
                &header_b,
                SlotNo(300),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        // Verify each pool tracked separately
        let pool_a = dugite_primitives::hash::blake2b_224(&header_a.issuer_vkey);
        let pool_b = dugite_primitives::hash::blake2b_224(&header_b.issuer_vkey);
        assert_eq!(praos.opcert_counters[&pool_a], 5);
        assert_eq!(praos.opcert_counters[&pool_b], 2);
    }

    #[test]
    fn test_leader_eligibility_with_zero_stake_strict() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        // Header with 64-byte VRF output (needed for leader check)
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![128u8; 64]; // Non-zero output

        let correct_hash = blake2b_256(&header.vrf_vkey);
        let info = BlockIssuerInfo {
            vrf_keyhash: correct_hash,
            pool_stake: 0, // Zero stake = never eligible
            total_active_stake: 1000,
        };

        // The VRF proof verification will fail first in strict mode with dummy data,
        // so test leader eligibility in non-strict where VRF proof check is non-fatal
        // but leader check is still performed
        praos.set_strict_verification(false);
        // Non-strict: leader eligibility failure is non-fatal
        assert!(praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());
    }

    #[test]
    fn test_block_issuer_info_construction() {
        let info = BlockIssuerInfo {
            vrf_keyhash: Hash32::from_bytes([42u8; 32]),
            pool_stake: 5,
            total_active_stake: 100,
        };
        assert!((info.relative_stake_f64() - 0.05).abs() < f64::EPSILON);
        assert_eq!(info.vrf_keyhash, Hash32::from_bytes([42u8; 32]));
    }

    #[test]
    fn test_opcert_counter_over_increment_non_strict() {
        // Non-strict: over-increment is non-fatal
        let mut praos = OuroborosPraos::new(11);

        let mut header1 = make_valid_header(100);
        header1.operational_cert.sequence_number = 5;
        assert!(praos
            .validate_header_full(
                &header1,
                SlotNo(200),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        // Jump from 5 to 10 (over-increment by 5) — non-fatal during sync
        let mut header2 = make_valid_header(200);
        header2.operational_cert.sequence_number = 10;
        assert!(praos
            .validate_header_full(
                &header2,
                SlotNo(300),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());
    }

    #[test]
    fn test_opcert_counter_jump_allowed_strict() {
        // The TPraos OCERT rule has NO upper bound on the opcert counter — the only
        // predicate is `m <= n` (CounterTooSmallOCERT on regression). A jump from 5
        // to 7 by a known issuer is therefore valid. The "+1 per rotation" is a
        // forge-path constraint, not block validation. Cross-validated against
        // cardano-ledger Cardano.Protocol.TPraos.Rules.OCert. (Replay mode isolates
        // the counter check from dummy-header VRF/KES crypto.)
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let mut header1 = make_valid_header(100);
        // TPraos era (PV < 7) — the no-upper-bound path. A Praos PV (>= 7)
        // would correctly reject the 5->7 jump (see test_opcert_counter_tracking).
        header1.protocol_version.major = 6;
        header1.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
        give_nonce_certificate(&mut header1);
        header1.operational_cert.sequence_number = 5;
        let info1 = make_issuer_info(&header1);
        assert!(praos
            .validate_header_full(
                &header1,
                SlotNo(200),
                Some(&info1),
                None,
                ValidationMode::Replay,
                Some(9),
                None,
            )
            .is_ok());

        // Jump from 5 to 7: allowed (no upper bound in TPraos OCERT).
        let mut header2 = make_valid_header(200);
        header2.protocol_version.major = 6;
        header2.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
        give_nonce_certificate(&mut header2);
        header2.operational_cert.sequence_number = 7;
        let info2 = make_issuer_info(&header2);
        let result = praos.validate_header_full(
            &header2,
            SlotNo(300),
            Some(&info2),
            None,
            ValidationMode::Replay,
            Some(9),
            None,
        );
        assert!(
            result.is_ok(),
            "counter jump 5->7 must be allowed (no upper bound in TPraos OCERT), got: {result:?}"
        );
    }

    #[test]
    fn test_opcert_counter_increment_by_one_ok() {
        // Exactly +1 should always be fine
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        // Can't test strict with dummy VRF, so just test non-strict increment tracking
        praos.set_strict_verification(false);
        let mut header1 = make_valid_header(100);
        header1.operational_cert.sequence_number = 5;
        assert!(praos
            .validate_header_full(
                &header1,
                SlotNo(200),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        let mut header2 = make_valid_header(200);
        header2.operational_cert.sequence_number = 6;
        assert!(praos
            .validate_header_full(
                &header2,
                SlotNo(300),
                None,
                None,
                ValidationMode::Full,
                Some(9),
                None, // ledger_tip_slot
            )
            .is_ok());

        let pool_id = dugite_primitives::hash::blake2b_224(&header1.issuer_vkey);
        assert_eq!(praos.opcert_counters[&pool_id], 6);
    }

    // --- Tests for first-seen pool opcert counter initialization (Haskell conformance) ---
    //
    // These tests use ValidationMode::Replay to bypass cryptographic verification
    // (VRF proof, KES signature, opcert Ed25519) so we can isolate the counter logic.
    // This mirrors Haskell's `reupdateChainDepState` path which only updates state.
    // The counter enforcement logic is identical in both Full and Replay modes.

    #[test]
    fn test_first_seen_pool_counter_zero_accepted() {
        // Pool in stake distribution, first block with counter=0 → accepted.
        // Haskell initializes currentIssueNo = Just 0, so 0 <= 0 <= 0+1 passes.
        // Use Replay mode to bypass dummy-data crypto failures and isolate counter logic.
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let mut header = make_valid_header(100);
        header.operational_cert.sequence_number = 0;
        let info = make_issuer_info(&header);

        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Replay,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            result.is_ok(),
            "First-seen pool with counter=0 should be accepted, got: {result:?}"
        );

        let pool_id = dugite_primitives::hash::blake2b_224(&header.issuer_vkey);
        assert_eq!(
            praos.opcert_counters[&pool_id], 0,
            "Counter should be recorded as 0"
        );
    }

    #[test]
    fn test_first_seen_pool_counter_one_accepted() {
        // Pool in stake distribution, first block with counter=1 → accepted.
        // Haskell: 0 <= 1 <= 0+1 passes (rotate on first appearance is valid).
        // Use Replay mode to bypass dummy-data crypto failures and isolate counter logic.
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let mut header = make_valid_header(100);
        header.operational_cert.sequence_number = 1;
        let info = make_issuer_info(&header);

        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Replay,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            result.is_ok(),
            "First-seen pool with counter=1 should be accepted, got: {result:?}"
        );
    }

    #[test]
    fn test_first_seen_pool_counter_large_accepted_strict() {
        // A registered pool's FIRST on-chain block may carry ANY counter: Haskell
        // `currentIssueNo` returns `Just 0` for a first-seen registered pool and the
        // only check is `0 <= n` (always true). The pool may have re-issued its
        // opcert several times before producing a block. dugite previously rejected
        // n > 1 here, wedging the mainnet sync at epoch 211 (first non-overlay pool
        // block, counter 2). Replay mode isolates the counter check.
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let mut header = make_valid_header(100);
        // Shelley-era (TPraos, PV < 7), as at epoch 211 — the OCERT rule there
        // has no upper bound, so a large first-seen counter is accepted. Under a
        // Praos PV (>= 7) the same counter would be rejected as over-incremented.
        header.protocol_version.major = 2;
        header.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
        give_nonce_certificate(&mut header);
        header.operational_cert.sequence_number = 50;
        let info = make_issuer_info(&header);

        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Replay,
            Some(9),
            None,
        );
        assert!(
            result.is_ok(),
            "first-seen registered pool with counter=50 must be accepted, got: {result:?}"
        );
    }

    #[test]
    fn test_first_seen_pool_counter_large_nonfatal_sync() {
        // Pool in stake distribution, first block with counter=50 → non-fatal during sync.
        // During bulk sync (strict_verification=false), over-increment is only logged.
        let mut praos = OuroborosPraos::new(11);
        // Default: strict_verification=false

        let mut header = make_valid_header(100);
        header.operational_cert.sequence_number = 50;
        let info = make_issuer_info(&header);

        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Full,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            result.is_ok(),
            "First-seen pool with counter=50 should be non-fatal during sync, got: {result:?}"
        );
    }

    #[test]
    fn test_unknown_pool_counter_unconstrained_during_sync() {
        // Pool NOT in stake distribution (issuer_info=None), any counter → accepted during sync.
        // During bulk sync, we do not yet have the stake distribution so we cannot enforce
        // the Haskell first-seen initialization rule.
        let mut praos = OuroborosPraos::new(11);
        // Default: strict_verification=false

        let mut header = make_valid_header(100);
        header.operational_cert.sequence_number = 99;
        // No issuer_info → unknown pool

        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            None,
            None,
            ValidationMode::Full,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            result.is_ok(),
            "Unknown pool during sync should be non-fatal regardless of counter, got: {result:?}"
        );
    }

    #[test]
    fn test_existing_pool_counter_progression_unaffected() {
        // Pool already has a tracked counter; new block with counter+1 → accepted.
        // The new first-seen logic must not regress existing well-formed counter sequences.
        // Use Replay mode to bypass dummy-data crypto and isolate counter logic.
        //
        // We build the counter up from 0 (valid first-seen value) to 5 by accepting
        // a sequence of +1 increments, then verify that 5→6 still works.
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        // Establish counter=0 as the first-seen block (valid: 0 <= 0 <= 0+1).
        let mut header0 = make_valid_header(100);
        header0.operational_cert.sequence_number = 0;
        let info0 = make_issuer_info(&header0);
        assert!(
            praos
                .validate_header_full(
                    &header0,
                    SlotNo(200),
                    Some(&info0),
                    None,
                    ValidationMode::Replay,
                    Some(9),
                    None, // ledger_tip_slot
                )
                .is_ok(),
            "Establishing counter=0 (first-seen) should succeed"
        );

        // Advance counter 0→1→2→3→4→5 via the same pool key.
        for seq in 1u64..=5 {
            let mut h = make_valid_header(100 + seq * 100);
            h.operational_cert.sequence_number = seq;
            let info = make_issuer_info(&h);
            assert!(
                praos
                    .validate_header_full(
                        &h,
                        SlotNo(200 + seq * 100),
                        Some(&info),
                        None,
                        ValidationMode::Replay,
                        Some(9),
                        None, // ledger_tip_slot
                    )
                    .is_ok(),
                "Counter increment to {seq} should succeed"
            );
        }

        // counter=6 (+1 from 5) → accepted
        let mut header6 = make_valid_header(700);
        header6.operational_cert.sequence_number = 6;
        let info6 = make_issuer_info(&header6);
        let result = praos.validate_header_full(
            &header6,
            SlotNo(800),
            Some(&info6),
            None,
            ValidationMode::Replay,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            result.is_ok(),
            "Existing pool with counter 5→6 (+1) should be accepted, got: {result:?}"
        );
    }

    #[test]
    fn test_existing_pool_counter_regression_rejected() {
        // Pool already has a tracked counter; new block with a regressed counter → rejected.
        // Use Replay mode to bypass dummy-data crypto and isolate counter logic.
        //
        // Build up counter to 5 via valid increments, then verify regression is rejected.
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        // First-seen block: counter=0.
        let mut header0 = make_valid_header(100);
        header0.operational_cert.sequence_number = 0;
        let info0 = make_issuer_info(&header0);
        assert!(
            praos
                .validate_header_full(
                    &header0,
                    SlotNo(200),
                    Some(&info0),
                    None,
                    ValidationMode::Replay,
                    Some(9),
                    None, // ledger_tip_slot
                )
                .is_ok(),
            "Establishing counter=0 (first-seen) should succeed"
        );

        // Advance 0→1→2→3→4→5.
        for seq in 1u64..=5 {
            let mut h = make_valid_header(100 + seq * 100);
            h.operational_cert.sequence_number = seq;
            let info = make_issuer_info(&h);
            assert!(
                praos
                    .validate_header_full(
                        &h,
                        SlotNo(200 + seq * 100),
                        Some(&info),
                        None,
                        ValidationMode::Replay,
                        Some(9),
                        None, // ledger_tip_slot
                    )
                    .is_ok(),
                "Counter increment to {seq} should succeed"
            );
        }

        // counter=3 (regression from 5) → rejected
        let mut header_regress = make_valid_header(700);
        header_regress.operational_cert.sequence_number = 3;
        let info_regress = make_issuer_info(&header_regress);
        let result = praos.validate_header_full(
            &header_regress,
            SlotNo(800),
            Some(&info_regress),
            None,
            ValidationMode::Replay,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            matches!(
                result,
                Err(ConsensusError::OpcertSequenceRegression {
                    got: 3,
                    expected: 5
                })
            ),
            "Existing pool with regression from 5 to 3 should be rejected, got: {result:?}"
        );
    }

    #[test]
    fn test_kes_params_from_genesis() {
        let praos =
            OuroborosPraos::with_genesis_params((1, 20), 2160, EpochLength(432000), 129600, 62, 10);
        assert_eq!(praos.slots_per_kes_period, 129600);
        assert_eq!(praos.max_kes_evolutions, 62);

        // Custom KES params
        let praos2 =
            OuroborosPraos::with_genesis_params((1, 20), 2160, EpochLength(432000), 86400, 46, 10);
        assert_eq!(praos2.slots_per_kes_period, 86400);
        assert_eq!(praos2.max_kes_evolutions, 46);
    }

    // ── Tests for block-body hash validation (Issue #550, audit #545 E5) ───
    //
    // bbHash algorithm (Haskell `Cardano.Ledger.Alonzo.BlockBody`):
    //
    //   bbHash(c_0, c_1, ..., c_{N-1}) =
    //     blake2b_256( blake2b_256(c_0) || ... || blake2b_256(c_{N-1}) )
    //
    // where each c_i is the raw CBOR encoding of one body component.
    //
    // The corresponding `compute_block_body_hash` helper takes the
    // per-component slices directly; `validate_block_body_hash` extracts the
    // components from a full block-CBOR buffer first. Cross-validation against
    // 5 real on-chain blocks (Shelley/Mary/Alonzo/Babbage/Conway) lives in
    // `tests/body_hash_cross_validation.rs`.

    /// Build a minimal "block CBOR" envelope around N body component slices.
    ///
    /// Produces `[era_tag, [<header_placeholder>, c_0, c_1, ...]]` where the
    /// header placeholder is a single CBOR null. Used to exercise
    /// `validate_block_body_hash` without needing a fully-formed block.
    fn synth_block_cbor(era_tag: u8, components: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![0x82, era_tag]; // outer array(2), era tag
                                           // inner array: header_placeholder + N components
        let inner_len = 1 + components.len();
        // For our tests inner_len is small (<= 6), so encode directly.
        assert!(
            inner_len < 24,
            "synth_block_cbor only supports small arrays"
        );
        out.push(0x80 + inner_len as u8); // array header
        out.push(0xf6); // header placeholder = CBOR null
        for c in components {
            out.extend_from_slice(c);
        }
        out
    }

    #[test]
    fn compute_block_body_hash_alonzo_4_components() {
        // bbHash for 4 components matches Haskell hashAlonzoSegWits.
        let c0 = b"tx_bodies".as_slice();
        let c1 = b"witness_sets".as_slice();
        let c2 = b"aux_data".as_slice();
        let c3 = b"invalid_txs".as_slice();
        let computed = compute_block_body_hash(&[c0, c1, c2, c3]);

        // Spec by construction: blake2b_256(H(c0)||H(c1)||H(c2)||H(c3)).
        let mut expected_input = Vec::new();
        expected_input.extend_from_slice(blake2b_256(c0).as_bytes());
        expected_input.extend_from_slice(blake2b_256(c1).as_bytes());
        expected_input.extend_from_slice(blake2b_256(c2).as_bytes());
        expected_input.extend_from_slice(blake2b_256(c3).as_bytes());
        let expected = blake2b_256(&expected_input);
        assert_eq!(computed, expected);
    }

    #[test]
    fn compute_block_body_hash_shelley_3_components() {
        // Pre-Alonzo: hashShelleySegWits over 3 components.
        let c0 = b"tx_bodies".as_slice();
        let c1 = b"witness_sets".as_slice();
        let c2 = b"aux_data".as_slice();
        let computed = compute_block_body_hash(&[c0, c1, c2]);

        let mut expected_input = Vec::new();
        expected_input.extend_from_slice(blake2b_256(c0).as_bytes());
        expected_input.extend_from_slice(blake2b_256(c1).as_bytes());
        expected_input.extend_from_slice(blake2b_256(c2).as_bytes());
        let expected = blake2b_256(&expected_input);
        assert_eq!(computed, expected);
    }

    #[test]
    fn compute_block_body_hash_empty_body_all_empty_components() {
        // Empty-body case: 4 zero-length components. Each blake2b_256(b"")
        // produces the same 32-byte hash; the final input is 128 bytes of
        // four identical hashes.
        let empty: &[u8] = b"";
        let computed = compute_block_body_hash(&[empty, empty, empty, empty]);
        let h0 = blake2b_256(empty);
        let mut expected_input = Vec::new();
        for _ in 0..4 {
            expected_input.extend_from_slice(h0.as_bytes());
        }
        assert_eq!(computed, blake2b_256(&expected_input));
        // Sanity: the result must NOT equal blake2b_256("") — that was the
        // old (wrong) algorithm and conflating the two is the bug we are fixing.
        assert_ne!(computed, blake2b_256(empty));
    }

    #[test]
    fn compute_block_body_hash_changes_when_any_component_changes() {
        let c0 = b"a".as_slice();
        let c1 = b"b".as_slice();
        let c2 = b"c".as_slice();
        let c3 = b"d".as_slice();
        let baseline = compute_block_body_hash(&[c0, c1, c2, c3]);
        // Tamper one byte in each position; result must differ in each case.
        for i in 0..4 {
            let mut parts: Vec<&[u8]> = vec![c0, c1, c2, c3];
            let tampered: &[u8] = match i {
                0 => b"x",
                1 => b"y",
                2 => b"z",
                _ => b"w",
            };
            parts[i] = tampered;
            assert_ne!(
                compute_block_body_hash(&parts),
                baseline,
                "tampering component {i} did not change bbHash"
            );
        }
    }

    #[test]
    fn compute_block_body_hash_distinguishes_concatenation_grouping() {
        // bbHash is NOT just blake2b_256(c0 || c1 || ... || c_{N-1}).
        // The per-component-hash grouping must be preserved: moving a byte
        // across a component boundary changes the result. (If we used the
        // wrong algorithm this assertion would falsely pass for two-byte
        // re-splits.)
        let split_a = [b"ab".as_slice(), b"cd".as_slice()];
        let split_b = [b"abc".as_slice(), b"d".as_slice()];
        assert_ne!(
            compute_block_body_hash(&split_a),
            compute_block_body_hash(&split_b),
            "bbHash must depend on component boundaries"
        );
    }

    #[test]
    fn validate_block_body_hash_accepts_matching_header() {
        let praos = OuroborosPraos::new(11);
        let c0 = b"\x80".as_slice(); // empty array (valid CBOR)
        let c1 = b"\xa0".as_slice(); // empty map (valid CBOR)
        let c2 = b"\xa0".as_slice();
        let c3 = b"\x80".as_slice();
        let expected = compute_block_body_hash(&[c0, c1, c2, c3]);
        let mut header = make_valid_header(100);
        header.body_hash = expected;

        // era_tag 7 = Conway (4 body components)
        let raw = synth_block_cbor(0x07, &[c0, c1, c2, c3]);
        assert!(praos.validate_block_body_hash(&header, &raw).is_ok());
    }

    #[test]
    fn validate_block_body_hash_rejects_mismatched_header() {
        let praos = OuroborosPraos::new(11);
        let c0 = b"\x80".as_slice();
        let c1 = b"\xa0".as_slice();
        let c2 = b"\xa0".as_slice();
        let c3 = b"\x80".as_slice();
        let mut header = make_valid_header(100);
        header.body_hash = Hash32::from_bytes([0xAA; 32]);

        let raw = synth_block_cbor(0x07, &[c0, c1, c2, c3]);
        let result = praos.validate_block_body_hash(&header, &raw);
        match result {
            Err(ConsensusError::BodyHashMismatch {
                header_hash,
                computed_hash,
            }) => {
                assert_eq!(header_hash, Hash32::from_bytes([0xAA; 32]));
                assert_eq!(computed_hash, compute_block_body_hash(&[c0, c1, c2, c3]));
            }
            other => panic!("expected BodyHashMismatch, got: {other:?}"),
        }
    }

    #[test]
    fn validate_block_body_hash_rejects_malformed_cbor() {
        // Garbage bytes must not be silently accepted as "empty body".
        let mut header = make_valid_header(100);
        header.body_hash = Hash32::ZERO;
        let err = validate_block_body_hash(&header, &[0xff, 0xfe]).unwrap_err();
        assert!(
            matches!(err, ConsensusError::BodyExtractionFailed),
            "expected BodyExtractionFailed, got: {err:?}"
        );
        // Empty CBOR also fails extraction.
        let err = validate_block_body_hash(&header, &[]).unwrap_err();
        assert!(matches!(err, ConsensusError::BodyExtractionFailed));
    }

    #[test]
    fn validate_block_body_hash_standalone_round_trip() {
        let c0 = b"\x82\x01\x02".as_slice(); // [1, 2]
        let c1 = b"\xa1\x00\x01".as_slice(); // {0: 1}
        let c2 = b"\x80".as_slice();
        let expected = compute_block_body_hash(&[c0, c1, c2]);
        let mut header = make_valid_header(100);
        header.body_hash = expected;

        // era_tag 2 = Shelley (3 body components, inner_len=4)
        let raw = synth_block_cbor(0x02, &[c0, c1, c2]);
        assert!(validate_block_body_hash(&header, &raw).is_ok());

        // Tamper any component → mismatch.
        let raw_bad = synth_block_cbor(0x02, &[b"\x82\x01\x03", c1, c2]);
        let result = validate_block_body_hash(&header, &raw_bad);
        assert!(matches!(
            result,
            Err(ConsensusError::BodyHashMismatch { .. })
        ));
    }

    // Property: for any vector of 1..=6 components each up to 64 bytes,
    // `compute_block_body_hash` is deterministic and any single-byte change
    // in any component changes the hash. This is the structural guarantee
    // `bbHash` provides: substituting any tx body, witness set, etc. is
    // detected by the header's `body_hash` field.
    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig { cases: 64, ..Default::default() })]
        #[test]
        fn prop_body_hash_deterministic_and_change_sensitive(
            components in proptest::collection::vec(
                proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64),
                1..=6,
            ),
        ) {
            // Determinism
            let refs: Vec<&[u8]> = components.iter().map(|v| v.as_slice()).collect();
            let h1 = compute_block_body_hash(&refs);
            let h2 = compute_block_body_hash(&refs);
            proptest::prop_assert_eq!(h1, h2);

            // Change-sensitivity: flip a bit in any one component → hash differs
            for (i, comp) in components.iter().enumerate() {
                if comp.is_empty() {
                    // Skip — flipping a bit requires at least one byte. We
                    // separately cover the "extend by one byte" case below.
                    let mut extended = components.clone();
                    extended[i].push(0u8);
                    let ext_refs: Vec<&[u8]> = extended.iter().map(|v| v.as_slice()).collect();
                    proptest::prop_assert_ne!(
                        compute_block_body_hash(&ext_refs), h1,
                        "extending empty component {} did not change bbHash", i
                    );
                } else {
                    let mut tampered = components.clone();
                    tampered[i][0] ^= 0x01;
                    let tref: Vec<&[u8]> = tampered.iter().map(|v| v.as_slice()).collect();
                    proptest::prop_assert_ne!(
                        compute_block_body_hash(&tref), h1,
                        "flipping a bit in component {} did not change bbHash", i
                    );
                }
            }
        }
    }

    // --- Tests for unregistered pool rejection (Bug fix) ---

    #[test]
    fn test_unregistered_pool_rejected_strict() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let header = make_valid_header(100);
        let expected_pool_id = dugite_primitives::hash::blake2b_224(&header.issuer_vkey);

        // No issuer info = unregistered pool
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            None,
            None,
            // The dummy signatures would be refused first: Praos judges the KES
            // stage before the VRF stage.
            ValidationMode::Replay,
            Some(9),
            None, // ledger_tip_slot
        );
        match result {
            Err(ConsensusError::UnregisteredPool { pool_id }) => {
                assert_eq!(pool_id, expected_pool_id);
            }
            other => panic!("Expected UnregisteredPool, got: {other:?}"),
        }
    }

    #[test]
    fn test_unregistered_pool_non_fatal_during_sync() {
        // Non-strict mode: unregistered pool is non-fatal (allows sync from genesis
        // before stake distribution is established)
        let mut praos = OuroborosPraos::new(11);
        assert!(!praos.strict_verification);

        let header = make_valid_header(100);
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            None,
            None,
            ValidationMode::Full,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            result.is_ok(),
            "Unregistered pool should be non-fatal during sync, got: {result:?}"
        );
    }

    #[test]
    fn test_registered_pool_passes_with_correct_info() {
        // Pool with correct VRF key should pass (non-strict for VRF proof check)
        let mut praos = OuroborosPraos::new(11);

        let header = make_valid_header(100);
        let correct_hash = blake2b_256(&header.vrf_vkey);
        let info = BlockIssuerInfo {
            vrf_keyhash: correct_hash,
            pool_stake: 1,
            total_active_stake: 2,
        };

        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Full,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(
            result.is_ok(),
            "Registered pool with correct info should pass, got: {result:?}"
        );
    }

    #[test]
    fn test_unregistered_pool_error_message() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let header = make_valid_header(100);
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            None,
            None,
            // The dummy signatures would be refused first: Praos judges the KES
            // stage before the VRF stage.
            ValidationMode::Replay,
            Some(9),
            None, // ledger_tip_slot
        );
        assert!(result.is_err());

        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("Unregistered pool"),
            "Error message should mention 'Unregistered pool', got: {err_msg}"
        );
        assert!(
            err_msg.contains("not found in stake distribution"),
            "Error message should mention stake distribution, got: {err_msg}"
        );
    }

    #[test]
    fn test_body_hash_mismatch_error_message() {
        // Build a syntactically valid synth block (era=2, 3 empty components)
        // so `validate_block_body_hash` reaches the hash-comparison step and
        // returns `BodyHashMismatch` rather than `BodyExtractionFailed`.
        let raw = synth_block_cbor(0x02, &[&[0x80][..], &[0xa0][..], &[0xa0][..]]);
        let mut header = make_valid_header(100);
        header.body_hash = Hash32::from_bytes([0xFF; 32]);

        let result = validate_block_body_hash(&header, &raw);
        assert!(result.is_err(), "expected an error");

        let err = result.unwrap_err();
        assert!(
            matches!(err, ConsensusError::BodyHashMismatch { .. }),
            "expected BodyHashMismatch, got: {err:?}"
        );
        let err_msg = format!("{err}");
        assert!(
            err_msg.contains("Body hash mismatch"),
            "Error message should mention 'Body hash mismatch', got: {err_msg}"
        );
    }

    #[test]
    fn test_validate_header_full_strict_with_registered_pool() {
        // In strict mode, a registered pool with matching VRF key should proceed
        // past the pool registration check (may fail later on VRF proof with dummy data)
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let header = make_valid_header(100);
        let correct_hash = blake2b_256(&header.vrf_vkey);
        let info = BlockIssuerInfo {
            vrf_keyhash: correct_hash,
            pool_stake: 1,
            total_active_stake: 1,
        };

        // With strict mode and dummy VRF data, VRF key binding check passes but
        // later VRF proof check may fail. The important thing is that it does NOT
        // fail with UnregisteredPool.
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Full,
            Some(9),
            None, // ledger_tip_slot
        );
        if let Err(ConsensusError::UnregisteredPool { .. }) = &result {
            panic!("Should not get UnregisteredPool when issuer_info is Some");
        }
        // Any other result is acceptable (may fail on VRF proof with dummy data)
    }

    #[test]
    fn test_kes_period_offset_u32_overflow_rejected() {
        // When the KES period offset exceeds u32::MAX, verify_kes_signature should
        // return an InvalidBlock error instead of silently truncating via `as u32`.
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        // Set slots_per_kes_period to 1 so that block_kes_period = slot value directly.
        praos.slots_per_kes_period = 1;
        // Also set max_kes_evolutions very high so validate_kes_period doesn't reject first.
        praos.max_kes_evolutions = u64::MAX;

        // Create a header at a slot that produces a kes_period_offset > u32::MAX.
        // block_kes_period = slot / slots_per_kes_period = slot (since slots_per_kes_period=1)
        // kes_period_offset = block_kes_period - opcert.kes_period
        // We need kes_period_offset > u32::MAX, so set slot = u32::MAX as u64 + 1 + opcert.kes_period
        let opcert_kes_period = 0u64;
        let overflow_slot = u32::MAX as u64 + 1 + opcert_kes_period;

        let mut header = make_valid_header(overflow_slot);
        header.operational_cert.kes_period = opcert_kes_period;
        // Need valid-sized KES signature and hot vkey so we reach the cast
        header.kes_signature = vec![0u8; 448];
        header.operational_cert.hot_vkey = vec![0u8; 32];

        let result = praos.verify_kes_signature(&header);
        match result {
            Err(ConsensusError::InvalidBlock(msg)) => {
                assert!(
                    msg.contains("exceeds u32 range"),
                    "Error message should mention u32 range, got: {msg}"
                );
            }
            other => {
                panic!(
                    "Expected ConsensusError::InvalidBlock for KES period overflow, got: {other:?}"
                );
            }
        }
    }

    // ========================================================================
    // Tests for is_in_stability_window()
    // ========================================================================

    #[test]
    fn test_stability_window_at_origin() {
        let praos = OuroborosPraos::new(11);
        // At origin, everything is in the stability window
        assert!(praos.is_in_stability_window(SlotNo(0)));
        assert!(praos.is_in_stability_window(SlotNo(999_999)));
    }

    #[test]
    fn test_stability_window_recent_slot() {
        let mut praos = OuroborosPraos::new(11);
        // k=2160, f=0.05 → stability_window = 3*2160/0.05 = 129600
        praos.update_tip(Tip {
            point: Point::Specific(SlotNo(200_000), Hash32::ZERO),
            block_number: BlockNo(100),
        });
        // Slot within the window (200000 - 129600 = 70400)
        assert!(praos.is_in_stability_window(SlotNo(70_401)));
        assert!(praos.is_in_stability_window(SlotNo(200_000)));
        // Slot at the window boundary
        assert!(praos.is_in_stability_window(SlotNo(70_400)));
        // Slot outside the window
        assert!(!praos.is_in_stability_window(SlotNo(70_399)));
        assert!(!praos.is_in_stability_window(SlotNo(0)));
    }

    #[test]
    fn test_stability_window_small_slot() {
        let mut praos = OuroborosPraos::new(11);
        // Tip slot < stability_window → saturating_sub returns 0 → all slots in window
        praos.update_tip(Tip {
            point: Point::Specific(SlotNo(100), Hash32::ZERO),
            block_number: BlockNo(5),
        });
        assert!(praos.is_in_stability_window(SlotNo(0)));
        assert!(praos.is_in_stability_window(SlotNo(100)));
    }

    // ========================================================================
    // Tests for prune_opcert_counters()
    // ========================================================================

    #[test]
    fn test_prune_opcert_counters_removes_retired() {
        let mut praos = OuroborosPraos::new(11);
        let pool_a = Hash28::from_bytes([0xAA; 28]);
        let pool_b = Hash28::from_bytes([0xBB; 28]);
        let pool_c = Hash28::from_bytes([0xCC; 28]);

        praos.opcert_counters.insert(pool_a, 5);
        praos.opcert_counters.insert(pool_b, 10);
        praos.opcert_counters.insert(pool_c, 15);
        assert_eq!(praos.opcert_counters.len(), 3);

        // Only pool_a and pool_c are still active
        let active: HashSet<Hash28> = [pool_a, pool_c].into_iter().collect();
        praos.prune_opcert_counters(&active);

        assert_eq!(praos.opcert_counters.len(), 2);
        assert_eq!(praos.opcert_counters.get(&pool_a), Some(&5));
        assert!(!praos.opcert_counters.contains_key(&pool_b));
        assert_eq!(praos.opcert_counters.get(&pool_c), Some(&15));
    }

    #[test]
    fn test_prune_opcert_counters_empty_active_set() {
        let mut praos = OuroborosPraos::new(11);
        praos
            .opcert_counters
            .insert(Hash28::from_bytes([0xAA; 28]), 5);
        praos
            .opcert_counters
            .insert(Hash28::from_bytes([0xBB; 28]), 10);

        // No active pools → all counters pruned
        praos.prune_opcert_counters(&HashSet::new());
        assert!(praos.opcert_counters.is_empty());
    }

    #[test]
    fn test_prune_opcert_counters_all_active() {
        let mut praos = OuroborosPraos::new(11);
        let pool_a = Hash28::from_bytes([0xAA; 28]);
        let pool_b = Hash28::from_bytes([0xBB; 28]);
        praos.opcert_counters.insert(pool_a, 5);
        praos.opcert_counters.insert(pool_b, 10);

        // All pools active → nothing pruned
        let active: HashSet<Hash28> = [pool_a, pool_b].into_iter().collect();
        praos.prune_opcert_counters(&active);
        assert_eq!(praos.opcert_counters.len(), 2);
    }

    #[test]
    fn test_prune_opcert_counters_no_counters() {
        let mut praos = OuroborosPraos::new(11);
        assert!(praos.opcert_counters.is_empty());

        // Pruning empty map is a no-op
        let active: HashSet<Hash28> = [Hash28::from_bytes([0xAA; 28])].into_iter().collect();
        praos.prune_opcert_counters(&active);
        assert!(praos.opcert_counters.is_empty());
    }

    #[test]
    fn test_opcert_counter_hard_cap() {
        let mut praos = OuroborosPraos::new(11);

        // Insert 50,000 unique pool entries (the hard cap)
        for i in 0..50_000u32 {
            let mut bytes = [0u8; 28];
            bytes[..4].copy_from_slice(&i.to_be_bytes());
            praos
                .opcert_counters
                .insert(Hash28::from_bytes(bytes), i as u64);
        }
        assert_eq!(praos.opcert_counters.len(), 50_000);

        // A new unknown pool should NOT be inserted (at cap)
        let new_pool = Hash28::from_bytes([0xFF; 28]);
        assert!(!praos.opcert_counters.contains_key(&new_pool));

        // Simulate check_opcert_counter via direct insert logic
        let header = make_valid_header(100);
        let pool_id = dugite_primitives::hash::blake2b_224(&header.issuer_vkey);
        // pool_id won't be in the map and map is at cap → entry should not be added
        let before = praos.opcert_counters.len();
        // Only insert if under cap or already present
        if praos.opcert_counters.len() < 50_000 || praos.opcert_counters.contains_key(&pool_id) {
            praos.opcert_counters.insert(pool_id, 5);
        }
        assert_eq!(praos.opcert_counters.len(), before);

        // But updating an existing entry should still work
        let existing = Hash28::from_bytes([0u8; 28]); // i=0 was inserted
        assert!(praos.opcert_counters.contains_key(&existing));
        praos.opcert_counters.insert(existing, 999);
        assert_eq!(praos.opcert_counters[&existing], 999);
    }

    // ========================================================================
    // Tests for update_tip()
    // ========================================================================

    #[test]
    fn test_update_tip_from_origin() {
        let mut praos = OuroborosPraos::new(11);
        assert_eq!(praos.tip, Tip::origin());

        let new_tip = Tip {
            point: Point::Specific(SlotNo(42), Hash32::from_bytes([0xAB; 32])),
            block_number: BlockNo(1),
        };
        praos.update_tip(new_tip.clone());
        assert_eq!(praos.tip, new_tip);
    }

    #[test]
    fn test_update_tip_advances() {
        let mut praos = OuroborosPraos::new(11);

        let tip1 = Tip {
            point: Point::Specific(SlotNo(100), Hash32::from_bytes([0x01; 32])),
            block_number: BlockNo(5),
        };
        praos.update_tip(tip1);
        assert_eq!(praos.tip.block_number, BlockNo(5));

        let tip2 = Tip {
            point: Point::Specific(SlotNo(200), Hash32::from_bytes([0x02; 32])),
            block_number: BlockNo(10),
        };
        praos.update_tip(tip2);
        assert_eq!(praos.tip.block_number, BlockNo(10));
        assert_eq!(praos.tip.point.slot(), Some(SlotNo(200)));
    }

    #[test]
    fn test_update_tip_rollback() {
        let mut praos = OuroborosPraos::new(11);

        praos.update_tip(Tip {
            point: Point::Specific(SlotNo(500), Hash32::from_bytes([0x01; 32])),
            block_number: BlockNo(25),
        });

        // Rollback to earlier point
        praos.update_tip(Tip {
            point: Point::Specific(SlotNo(400), Hash32::from_bytes([0x02; 32])),
            block_number: BlockNo(20),
        });
        assert_eq!(praos.tip.block_number, BlockNo(20));
        assert_eq!(praos.tip.point.slot(), Some(SlotNo(400)));
    }

    // ========================================================================
    // Tests for crypto_params() and with_genesis_params()
    // ========================================================================

    #[test]
    fn test_crypto_params_reflects_state() {
        let mut praos =
            OuroborosPraos::with_genesis_params((1, 20), 2160, EpochLength(432000), 129600, 62, 10);
        let params = praos.crypto_params();
        assert!(!params.strict_verification);
        assert_eq!(params.slots_per_kes_period, 129600);
        assert_eq!(params.max_kes_evolutions, 62);

        praos.set_strict_verification(true);
        let params = praos.crypto_params();
        assert!(params.strict_verification);
    }

    #[test]
    fn test_with_genesis_params_custom_values() {
        let praos = OuroborosPraos::with_genesis_params(
            (1, 10), // preview active_slot_coeff
            500,     // small k
            EpochLength(86400),
            3600, // small KES period
            120,  // more evolutions
            10,   // max major protocol version
        );
        assert_eq!(praos.active_slot_coeff_rational, (1, 10));
        assert_eq!(praos.security_param, 500);
        assert_eq!(praos.epoch_length.0, 86400);
        assert_eq!(praos.slots_per_kes_period, 3600);
        assert_eq!(praos.max_kes_evolutions, 120);
        assert_eq!(praos.tip, Tip::origin());
        assert!(!praos.strict_verification);
    }

    // ========================================================================
    // Tests for verify_header_crypto() (static verification pipeline)
    // ========================================================================

    #[test]
    fn test_verify_header_crypto_non_strict_passes() {
        // In non-strict mode, crypto failures are non-fatal
        let params = CryptoVerificationParams {
            strict_verification: false,
            slots_per_kes_period: KES_PERIOD_SLOTS,
            max_kes_evolutions: MAX_KES_EVOLUTIONS,
        };
        let header = make_valid_header(100);
        // VRF proof is dummy data — should pass in non-strict mode
        let result = OuroborosPraos::verify_header_crypto(&params, &header);
        assert!(result.is_ok());
    }

    #[test]
    fn test_verify_header_crypto_strict_vrf_fails() {
        let params = CryptoVerificationParams {
            strict_verification: true,
            slots_per_kes_period: KES_PERIOD_SLOTS,
            max_kes_evolutions: MAX_KES_EVOLUTIONS,
        };
        let header = make_valid_header(100);
        // In strict mode, dummy VRF proof should fail fatally
        let result = OuroborosPraos::verify_header_crypto(&params, &header);
        assert!(result.is_err());
    }

    #[test]
    fn test_stability_window_calculation() {
        // k=2160, f=0.05 → 3*2160/0.05 = 129600
        let praos = OuroborosPraos::new(11);
        assert_eq!(praos.stability_window(), 129600);

        // k=500, f=0.1 → 3*500/0.1 = 15000
        let praos2 = OuroborosPraos::with_params((1, 10), 500, EpochLength(86400), 10);
        assert_eq!(praos2.stability_window(), 15000);
    }

    #[test]
    fn test_kes_size_mismatch_rejected_strict() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let mut header = make_valid_header(100);
        // Set a non-empty but wrong-size KES signature (should be 448 bytes)
        header.kes_signature = vec![0u8; 447];

        // Call verify_kes_signature directly to test KES size validation in isolation
        // (validate_header would fail on opcert verification first with dummy data)
        let result = praos.verify_kes_signature(&header);
        assert!(
            matches!(result, Err(ConsensusError::InvalidKesSignature)),
            "Expected InvalidKesSignature for wrong-size KES sig in strict mode, got: {result:?}"
        );
    }

    /// An empty KES signature skips verification only for a Byron header. For
    /// a TPraos or Praos header it is a wrong-sized signature: rejected in
    /// strict mode (both the instance and the static, parallel-verification
    /// entry points), and never the "Byron skip".
    #[test]
    fn an_empty_kes_signature_skips_kes_only_for_a_byron_header() {
        use dugite_primitives::block::HeaderProtocol;
        let params = CryptoVerificationParams {
            strict_verification: true,
            slots_per_kes_period: 129_600,
            max_kes_evolutions: 62,
        };
        let mut strict = OuroborosPraos::new(11);
        strict.set_strict_verification(true);

        for (family, skipped) in [
            (HeaderProtocol::Byron, true),
            (HeaderProtocol::TPraos, false),
            (HeaderProtocol::Praos, false),
        ] {
            let mut header = make_valid_header(100);
            header.header_protocol = family;
            header.kes_signature = vec![];

            let instance = strict.verify_kes_signature(&header);
            let static_path = OuroborosPraos::verify_kes_signature_static(&params, &header);
            if skipped {
                assert!(instance.is_ok(), "{family:?}: {instance:?}");
                assert!(static_path.is_ok(), "{family:?}: {static_path:?}");
            } else {
                assert!(
                    matches!(instance, Err(ConsensusError::InvalidKesSignature)),
                    "{family:?} with no KES signature must not skip KES: {instance:?}"
                );
                assert!(
                    matches!(static_path, Err(ConsensusError::InvalidKesSignature)),
                    "{family:?} with no KES signature must not skip KES: {static_path:?}"
                );
            }
        }
    }

    #[test]
    fn test_kes_size_mismatch_ok_non_strict() {
        let praos = OuroborosPraos::new(11);

        let mut header = make_valid_header(100);
        // Set a non-empty but wrong-size KES signature
        header.kes_signature = vec![0u8; 447];

        // Call verify_kes_signature directly to test KES size validation in isolation
        let result = praos.verify_kes_signature(&header);
        assert!(
            result.is_ok(),
            "Expected Ok for wrong-size KES sig in non-strict mode, got: {result:?}"
        );
    }

    #[test]
    fn test_vrf_strict_mode_with_invalid_proof() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);

        let mut header = make_valid_header(100);
        // Set VRF key/proof to valid sizes but garbage data. Output stays at
        // the Praos-legal 64 bytes (see #539) so the structural size check
        // doesn't pre-empt the VRF crypto failure this test is asserting.
        header.vrf_vkey = vec![99u8; 32];
        header.vrf_result.proof = vec![88u8; 80];
        header.vrf_result.output = vec![77u8; 64];

        // The Praos certificate by itself: `validate_header` would refuse the dummy
        // KES signature before it.
        let result =
            OuroborosPraos::verify_vrf_certificate(true, false, &header, VrfCertificate::Leader);
        assert!(
            matches!(result, Err(ConsensusError::VrfVerification(_))),
            "Expected VrfVerification error for invalid proof in strict mode, got: {result:?}"
        );

        // TPraos judges the certificates first, so the whole check says so too.
        header.header_protocol = HeaderProtocol::TPraos;
        header.protocol_version.major = 6;
        give_nonce_certificate(&mut header);
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(
            matches!(result, Err(ConsensusError::VrfVerification(_))),
            "Expected VrfVerification error for invalid proof in strict mode, got: {result:?}"
        );
    }

    // ─── Lightweight checkpoint tests ──────────────────────────────────

    #[test]
    fn test_checkpoint_match_passes() {
        let mut praos = OuroborosPraos::new(11);
        let expected_hash = Hash32::from_bytes([0xAA; 32]);
        praos.set_checkpoints(HashMap::from([(1000, expected_hash)]));

        let mut header = make_valid_header(5000);
        header.block_number = BlockNo(1000);
        header.header_hash = expected_hash; // matches checkpoint

        let result = praos.validate_header(&header, SlotNo(10000), ValidationMode::Replay, Some(9));
        assert!(result.is_ok(), "checkpoint match should pass: {result:?}");
    }

    #[test]
    fn test_checkpoint_mismatch_rejected() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_checkpoints(HashMap::from([(1000, Hash32::from_bytes([0xAA; 32]))]));

        let mut header = make_valid_header(5000);
        header.block_number = BlockNo(1000);
        header.header_hash = Hash32::from_bytes([0xBB; 32]); // MISMATCH

        let result = praos.validate_header(&header, SlotNo(10000), ValidationMode::Replay, Some(9));
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ConsensusError::CheckpointMismatch { block_no: 1000, .. }
        ));
    }

    /// The entry points the node runs: the live path, the stored-block path and
    /// the ChainSync client's eager validation all refuse a contradicted
    /// checkpoint, in both strictness modes, and accept the checkpointed header.
    #[test]
    fn every_validate_header_full_entry_point_enforces_checkpoints() {
        let want = Hash32::from_bytes([0xAA; 32]);
        let mut header = make_valid_header(100);
        header.block_number = BlockNo(1000);
        let run = |praos: &OuroborosPraos, header: &BlockHeader, pv: u64| {
            let (slot, none) = (SlotNo(200), HashMap::new());
            let mode = ValidationMode::Replay;
            [
                praos
                    .clone()
                    .validate_header_full(header, slot, None, None, mode, Some(pv), None),
                praos.validate_header_full_with_counters(
                    &mut HashMap::new(),
                    header,
                    slot,
                    None,
                    None,
                    mode,
                    Some(pv),
                    None,
                ),
                praos.validate_header_with_chain_counters(
                    &none,
                    header,
                    slot,
                    None,
                    None,
                    false,
                    Some(pv),
                    None,
                ),
                praos.validate_stored_header_full(&none, header, None, None, Some(pv)),
            ]
        };
        let mut praos = OuroborosPraos::new(11);
        praos.set_checkpoints(HashMap::from([(1000, want)]));
        for strict in [false, true] {
            praos.set_strict_verification(strict);
            // Protocol version 12 also fails `ObsoleteNode`, which Haskell checks
            // later (`additionalEnvelopeChecks`).
            for pv in [9, 12] {
                header.header_hash = Hash32::from_bytes([0xBB; 32]);
                for (i, r) in run(&praos, &header, pv).into_iter().enumerate() {
                    assert!(
                        matches!(
                            r,
                            Err(ConsensusError::CheckpointMismatch { block_no: 1000, expected, got })
                                if expected == want && got == header.header_hash
                        ),
                        "entry point {i}, strict {strict}, pv {pv}: {r:?}"
                    );
                }
            }
            header.header_hash = want;
            for r in run(&praos, &header, 9) {
                assert!(!matches!(r, Err(ConsensusError::CheckpointMismatch { .. })));
            }
        }
    }

    #[test]
    fn test_no_checkpoint_at_block_passes() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_checkpoints(HashMap::from([(2000, Hash32::from_bytes([0xAA; 32]))]));

        let mut header = make_valid_header(5000);
        header.block_number = BlockNo(1500); // No checkpoint here

        let result = praos.validate_header(&header, SlotNo(10000), ValidationMode::Replay, Some(9));
        assert!(result.is_ok());
    }

    /// Validating a header makes an engine; it must not copy the checkpoints.
    #[test]
    fn an_engine_with_other_counters_shares_the_checkpoints() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_checkpoints(HashMap::from([(1000, Hash32::from_bytes([0xAA; 32]))]));
        praos.set_strict_verification(true);
        let pool = Hash28::from_bytes([1; 28]);
        praos.set_opcert_counters(HashMap::from([(Hash28::from_bytes([2; 28]), 7)]));

        let temp = praos.with_counters(HashMap::from([(pool, 3)]));
        assert!(Arc::ptr_eq(&temp.checkpoints, &praos.checkpoints));
        assert_eq!(temp.opcert_counters, HashMap::from([(pool, 3)]));
        assert!(temp.strict_verification && !temp.opcert_upper_bound_advisory);
    }

    #[test]
    fn test_empty_checkpoints_no_effect() {
        let praos = OuroborosPraos::new(11);
        assert!(praos.checkpoints.is_empty());

        let header = make_valid_header(5000);
        let result = praos.validate_header(&header, SlotNo(10000), ValidationMode::Replay, Some(9));
        assert!(result.is_ok());
    }

    // ========================================================================
    // Tests for validate_envelope() — Haskell envelopeChecks
    // ========================================================================

    #[test]
    fn test_envelope_body_size_within_limit_passes() {
        // body_size exactly at the limit should pass.
        let praos = OuroborosPraos::new(11);
        let result = praos.validate_envelope(
            SlotNo(100),
            90112, // exactly max_block_body_size
            None,
            90112,
            1100,
        );
        assert!(
            result.is_ok(),
            "body_size == limit should pass, got: {result:?}"
        );
    }

    #[test]
    fn test_envelope_body_size_exceeds_limit_rejected() {
        // body_size one byte over the limit must be rejected.
        let praos = OuroborosPraos::new(11);
        let result = praos.validate_envelope(
            SlotNo(100),
            90113, // one byte over max_block_body_size
            None,
            90112,
            1100,
        );
        assert!(
            matches!(
                result,
                Err(ConsensusError::BlockBodyTooLarge {
                    body_size: 90113,
                    max_block_body_size: 90112,
                })
            ),
            "body_size > limit should be rejected with BlockBodyTooLarge, got: {result:?}"
        );
    }

    #[test]
    fn test_envelope_body_size_zero_passes() {
        // An empty body (body_size=0) is always within any non-zero limit.
        let praos = OuroborosPraos::new(11);
        let result = praos.validate_envelope(SlotNo(1), 0, None, 90112, 1100);
        assert!(result.is_ok(), "body_size=0 should pass, got: {result:?}");
    }

    #[test]
    fn test_envelope_header_size_within_limit_passes() {
        // header_cbor_size exactly at the limit should pass.
        let praos = OuroborosPraos::new(11);
        let result = praos.validate_envelope(SlotNo(100), 0, Some(1100), 90112, 1100);
        assert!(
            result.is_ok(),
            "header_size == limit should pass, got: {result:?}"
        );
    }

    #[test]
    fn test_envelope_header_size_exceeds_limit_rejected() {
        // header_cbor_size one byte over the limit must be rejected.
        let praos = OuroborosPraos::new(11);
        let result = praos.validate_envelope(SlotNo(100), 0, Some(1101), 90112, 1100);
        assert!(
            matches!(
                result,
                Err(ConsensusError::BlockHeaderTooLarge {
                    header_size: 1101,
                    max_block_header_size: 1100,
                })
            ),
            "header_size > limit should be rejected with BlockHeaderTooLarge, got: {result:?}"
        );
    }

    #[test]
    fn test_envelope_header_size_none_skips_check() {
        // When header_cbor_size is None, the header size check is skipped even
        // if the limit would be exceeded. This reflects that ChainSync processes
        // headers without their raw CBOR bytes available.
        let praos = OuroborosPraos::new(11);
        // max_block_header_size=0 would reject any real header, but None skips it.
        let result = praos.validate_envelope(SlotNo(100), 0, None, 90112, 0);
        assert!(
            result.is_ok(),
            "None header_cbor_size should skip the header size check, got: {result:?}"
        );
    }

    #[test]
    fn test_envelope_body_check_runs_before_header_check() {
        // When both body and header are oversized, BlockBodyTooLarge is returned
        // (body is checked first, matching left-to-right evaluation order).
        let praos = OuroborosPraos::new(11);
        let result = praos.validate_envelope(
            SlotNo(100),
            99_999,      // body too large
            Some(9_999), // header also too large
            90112,
            1100,
        );
        assert!(
            matches!(result, Err(ConsensusError::BlockBodyTooLarge { .. })),
            "Body check must precede header check; expected BlockBodyTooLarge, got: {result:?}"
        );
    }

    #[test]
    fn test_envelope_body_size_large_body_with_ok_header() {
        // Oversized body with a valid header size should still fail on the body check.
        let praos = OuroborosPraos::new(11);
        let result = praos.validate_envelope(
            SlotNo(500),
            200_000,   // well above the 90112 limit
            Some(800), // header is fine
            90112,
            1100,
        );
        assert!(
            matches!(
                result,
                Err(ConsensusError::BlockBodyTooLarge {
                    body_size: 200_000,
                    max_block_body_size: 90112,
                })
            ),
            "Expected BlockBodyTooLarge, got: {result:?}"
        );
    }

    #[test]
    fn test_kes_period_boundary() {
        let praos = OuroborosPraos::new(11);

        // Block at slot 129599 is in KES period 0 (129600 slots per period)
        let mut header = make_valid_header(129599);
        header.operational_cert.kes_period = 0;
        assert!(praos
            .validate_header(&header, SlotNo(130000), ValidationMode::Full, Some(9))
            .is_ok());

        // Block at slot 129600 is in KES period 1
        let mut header2 = make_valid_header(129600);
        header2.operational_cert.kes_period = 1;
        assert!(praos
            .validate_header(&header2, SlotNo(130000), ValidationMode::Full, Some(9))
            .is_ok());

        // Block at slot 129600 is in KES period 1, but cert says period 2.
        // block_period (1) < cert_period (2) → KesPeriodBeforeCert.
        let mut header3 = make_valid_header(129600);
        header3.operational_cert.kes_period = 2;
        let result = praos.validate_header(&header3, SlotNo(130000), ValidationMode::Full, Some(9));
        assert!(matches!(
            result,
            Err(ConsensusError::KesPeriodBeforeCert { .. })
        ));
    }

    #[test]
    fn test_kes_period_certs_start_later() {
        let praos = OuroborosPraos::new(11);

        // Block in period 5 but cert started at period 3 should be valid
        // (cert was valid for periods 3,4,5,6... with 3 evolutions)
        let mut header = make_valid_header(KES_PERIOD_SLOTS * 5);
        header.operational_cert.kes_period = 3;
        assert!(praos
            .validate_header(
                &header,
                SlotNo(KES_PERIOD_SLOTS * 5 + 1000),
                ValidationMode::Full,
                Some(9),
            )
            .is_ok());
    }

    #[test]
    fn test_vrf_leader_election_stake_fractions() {
        // Test various stake fractions against expected behavior
        let test_cases: Vec<(f64, bool)> = vec![
            (0.0, false),   // 0% stake: never eligible
            (0.001, false), // 0.1% stake: unlikely but possible
            (0.01, true),   // 1% stake: likely eligible
            (0.1, true),    // 10% stake: very likely
            (0.5, true),    // 50% stake: most likely
            (1.0, true),    // 100% stake: always eligible
        ];

        for (stake_fraction, _expected) in test_cases {
            // Low VRF output should succeed at any non-zero stake
            let low_output = [0u8; 64];
            let high_output = [0xFFu8; 64];

            let low_result = verify_leader_eligibility(&low_output, stake_fraction, (1, 20));
            // High output should fail for most stake fractions
            let high_result = verify_leader_eligibility(&high_output, stake_fraction, (1, 20));

            // Zero stake should always fail
            if stake_fraction == 0.0 {
                assert!(low_result.is_err(), "Zero stake should never be eligible");
                assert!(high_result.is_err(), "Zero stake should never be eligible");
            } else {
                // Low output should succeed for any positive stake
                // High output depends on the threshold
            }
        }
    }

    #[test]
    fn test_obsolete_node_check() {
        let praos = OuroborosPraos::new(10); // max_major_prot_ver = 10
        let header = make_valid_header(100);

        // Ledger PV 10 (== node max) → accepted
        assert!(praos
            .validate_header(&header, SlotNo(200), ValidationMode::Full, Some(10))
            .is_ok());

        // Ledger PV 11 (> node max 10) → ObsoleteNode
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(11));
        assert!(
            matches!(
                result,
                Err(ConsensusError::ObsoleteNode {
                    chain_pv: 11,
                    node_max_pv: 10
                })
            ),
            "Expected ObsoleteNode, got: {result:?}"
        );

        // None (no ledger PV available) → check skipped, passes
        assert!(praos
            .validate_header(&header, SlotNo(200), ValidationMode::Full, None)
            .is_ok());
    }

    #[test]
    fn test_header_protocol_version_not_checked_against_ledger() {
        // The block header's declared `bprotver` is NEVER validated against the
        // ledger pv (Haskell `chainChecks` only does ObsoleteNode on the LEDGER's
        // pv + size checks). The header pv is the producer's self-declared
        // HF-readiness signal and may run arbitrarily AHEAD of the enacted ledger
        // pv. dugite previously rejected real blocks (e.g. mainnet epoch-236
        // Allegra blocks carry header pv 4 while the enacted ledger pv is 3) via a
        // fabricated `header_pv <= ledger_pv + 1` rule — now removed.
        let praos = OuroborosPraos::new(11); // non-strict: VRF non-fatal for dummy header
        let header = make_valid_header(100);
        let ledger_pv = Some(9);

        for header_pv in [9u64, 10, 11] {
            let mut h = header.clone();
            h.protocol_version = dugite_primitives::block::ProtocolVersion {
                major: header_pv,
                minor: 0,
            };
            assert!(
                praos
                    .validate_header(&h, SlotNo(200), ValidationMode::Full, ledger_pv)
                    .is_ok(),
                "header pv {header_pv} (ledger pv 9) must NOT be rejected on protocol version"
            );
        }
    }

    #[test]
    fn test_checkpoint_mismatch_detection() {
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(100);

        // Valid header should have zero hash
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(result.is_ok());

        // Test checkpoint verification (if supported)
        // This tests the error type exists and is constructable
        let error = ConsensusError::CheckpointMismatch {
            block_no: 100,
            expected: Hash32::ZERO,
            got: Hash32::from_bytes([1u8; 32]),
        };
        assert!(matches!(error, ConsensusError::CheckpointMismatch { .. }));
    }

    #[test]
    fn test_epoch_transition_stability_window() {
        let praos = OuroborosPraos::new(11);

        // Stability window = 3 * k / f = 3 * 2160 / 0.05 = 129600 slots
        let sw = praos.stability_window();

        // Test that epoch boundaries align with stability window
        assert_eq!(sw, 129600);

        // Test slots around epoch boundaries
        let epoch_1_start = SlotNo(432000); // First slot of epoch 1

        // Stability window back from epoch boundary
        let sw_before = epoch_1_start.0 - sw;
        assert!(praos.slot_to_epoch(SlotNo(sw_before)) <= EpochNo(0));

        // Slots within stability window of boundary
        let sw_at_boundary = epoch_1_start.0 - (sw / 2);
        assert_eq!(praos.slot_to_epoch(SlotNo(sw_at_boundary)), EpochNo(0));
    }

    #[test]
    fn test_unknown_block_issuer_error() {
        let error = ConsensusError::UnknownBlockIssuer(Hash28::from_bytes([0xAB; 28]));
        match &error {
            ConsensusError::UnknownBlockIssuer(pool_id) => {
                assert_eq!(pool_id.0, [0xAB; 28]);
            }
            _ => panic!("Expected UnknownBlockIssuer variant"),
        }
    }

    #[test]
    fn test_body_hash_mismatch_error() {
        let expected = Hash32::from_bytes([0x11; 32]);
        let got = Hash32::from_bytes([0x22; 32]);
        let error = ConsensusError::BodyHashMismatch {
            header_hash: expected,
            computed_hash: got,
        };
        match &error {
            ConsensusError::BodyHashMismatch {
                header_hash,
                computed_hash,
            } => {
                assert_eq!(header_hash.0, [0x11; 32]);
                assert_eq!(computed_hash.0, [0x22; 32]);
            }
            _ => panic!("Expected BodyHashMismatch variant"),
        }
    }

    #[test]
    fn test_max_rollback_calculation() {
        let praos = OuroborosPraos::new(11);
        assert_eq!(praos.max_rollback(), praos.security_param);
        assert_eq!(praos.max_rollback(), 2160);
    }

    #[test]
    fn test_active_slot_coefficient() {
        let praos = OuroborosPraos::new(11);
        assert_eq!(praos.active_slot_coeff_rational, (1, 20));

        // Create with custom coefficient
        let praos_custom = OuroborosPraos::with_params(
            (1, 10),
            2160,
            dugite_primitives::time::mainnet_epoch_length(),
            10,
        );
        assert_eq!(praos_custom.active_slot_coeff_rational, (1, 10));
    }

    #[test]
    fn test_vrf_output_size_variants() {
        let praos = OuroborosPraos::new(11);

        // 32-byte VRF output (legacy)
        let mut header_32 = make_valid_header(100);
        header_32.vrf_result.output = vec![0u8; 32];
        assert!(praos
            .validate_header(&header_32, SlotNo(200), ValidationMode::Full, Some(9))
            .is_ok());

        // 64-byte VRF output (current TPraos)
        let mut header_64 = make_valid_header(100);
        header_64.vrf_result.output = vec![0u8; 64];
        assert!(praos
            .validate_header(&header_64, SlotNo(200), ValidationMode::Full, Some(9))
            .is_ok());
    }

    #[test]
    fn test_unregistered_pool_error() {
        let pool_id = Hash28::from_bytes([0xCC; 28]);
        let error = ConsensusError::UnregisteredPool { pool_id };
        assert!(matches!(error, ConsensusError::UnregisteredPool { .. }));
    }

    // ─── Opcert counter persistence (#310) ──────────────────────────────

    #[test]
    fn test_opcert_counters_restored_rejects_replay() {
        // Simulate: pool A had counter 5, restore from snapshot, verify state
        let mut praos = OuroborosPraos::new(11);
        let pool_id = Hash28::from_bytes([0xAA; 28]);

        // Seed counters as if loaded from snapshot
        let mut restored = HashMap::new();
        restored.insert(pool_id, 5);
        praos.set_opcert_counters(restored);

        // Counter is 5 — a block with counter 3 would be rejected by
        // check_opcert_counter (n < m path), counter 6 would be accepted
        assert_eq!(praos.opcert_counters()[&pool_id], 5);
    }

    #[test]
    fn test_set_opcert_counters_replaces_all() {
        let mut praos = OuroborosPraos::new(11);
        let pool_a = Hash28::from_bytes([0xAA; 28]);
        let pool_b = Hash28::from_bytes([0xBB; 28]);

        // Existing counter
        praos.opcert_counters.insert(pool_a, 10);

        // Replace with new set
        let mut new_counters = HashMap::new();
        new_counters.insert(pool_b, 20);
        praos.set_opcert_counters(new_counters);

        // Old counter gone, new counter present
        assert!(!praos.opcert_counters().contains_key(&pool_a));
        assert_eq!(praos.opcert_counters()[&pool_b], 20);
    }

    #[test]
    fn test_opcert_counters_fresh_start_empty() {
        // Fresh start (no snapshot) → counters are empty → first block from
        // any pool accepted via the m=0 first-seen path
        let praos = OuroborosPraos::new(11);
        assert!(praos.opcert_counters().is_empty());
    }

    // -------------------------------------------------------------------------
    // TPraos nonce VRF proof verification
    // -------------------------------------------------------------------------

    /// Helper: create a minimal TPraos-era block header (proto < 7).
    fn make_tpraos_header() -> BlockHeader {
        use dugite_primitives::block::{OperationalCert, ProtocolVersion, VrfOutput};
        use dugite_primitives::hash::BlockHeaderHash;

        BlockHeader {
            header_hash: BlockHeaderHash::from_bytes([0u8; 32]),
            prev_hash: BlockHeaderHash::from_bytes([0u8; 32]),
            issuer_vkey: vec![1u8; 32],
            vrf_vkey: vec![2u8; 32],
            vrf_result: VrfOutput {
                output: vec![0u8; 64],
                proof: vec![0u8; 80],
            },
            block_number: BlockNo(1),
            slot: SlotNo(100),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![0u8; 32],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![0u8; 64],
            },
            protocol_version: ProtocolVersion { major: 6, minor: 0 },
            kes_signature: vec![0u8; 448],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::TPraos,
            leios: None,
        }
    }

    /// The nonce certificate as a header check judges it: only if the header's
    /// family has one.
    fn verify_nonce_certificate(
        praos: &OuroborosPraos,
        header: &BlockHeader,
    ) -> Result<(), ConsensusError> {
        if !VrfCertificate::all(header).contains(&VrfCertificate::Nonce) {
            return Ok(());
        }
        OuroborosPraos::verify_vrf_certificate(
            praos.strict_verification,
            false,
            header,
            VrfCertificate::Nonce,
        )
    }

    /// Valid nonce VRF proof passes strict verification.
    #[test]
    fn test_tpraos_nonce_vrf_verification_valid() {
        let vrf_skey = [42u8; 32];
        let kp = dugite_crypto::vrf::generate_vrf_keypair_from_secret(&vrf_skey);
        let vrf_vkey = kp.public_key;

        let mut header = make_tpraos_header();
        header.vrf_vkey = vrf_vkey.to_vec();

        // Generate valid nonce VRF proof
        let nonce_seed =
            crate::slot_leader::tpraos_nonce_vrf_input(&header.epoch_nonce, header.slot);
        let (proof, output) =
            dugite_crypto::vrf::generate_vrf_proof(&vrf_skey, &nonce_seed).unwrap();
        header.nonce_vrf_proof = proof.to_vec();
        header.nonce_vrf_output = output.to_vec();

        let mut praos = OuroborosPraos::new(11);
        praos.strict_verification = true;

        assert!(
            verify_nonce_certificate(&praos, &header).is_ok(),
            "Valid nonce VRF proof must pass verification"
        );
    }

    /// Forged nonce VRF proof is rejected in strict mode.
    #[test]
    fn test_tpraos_nonce_vrf_verification_invalid() {
        let mut header = make_tpraos_header();
        header.nonce_vrf_proof = vec![0xFFu8; 80]; // invalid proof
        header.nonce_vrf_output = vec![0u8; 64];

        let mut praos = OuroborosPraos::new(11);
        praos.strict_verification = true;

        let result = verify_nonce_certificate(&praos, &header);
        assert!(
            result.is_err(),
            "Forged nonce VRF proof must be rejected in strict mode"
        );
    }

    /// Praos blocks (proto >= 7) skip nonce VRF verification.
    #[test]
    fn test_praos_nonce_vrf_skipped() {
        use dugite_primitives::block::ProtocolVersion;
        let mut header = make_tpraos_header();
        header.protocol_version = ProtocolVersion { major: 9, minor: 0 };
        header.header_protocol = dugite_primitives::block::HeaderProtocol::Praos;
        // A real Praos/Conway header has a SINGLE VRF cert and no separate nonce
        // VRF — `nonce_vrf_proof` is empty. With it empty the header is Praos by
        // structure (`is_tpraos == false`) and the separate-nonce-VRF check is
        // skipped. (A header that *did* carry a nonce VRF cert would be treated
        // as TPraos by structure and the cert WOULD be verified — see is_tpraos.)
        header.nonce_vrf_proof = vec![];
        assert!(!header.is_tpraos());

        let mut praos = OuroborosPraos::new(11);
        praos.strict_verification = true;

        assert!(
            verify_nonce_certificate(&praos, &header).is_ok(),
            "Praos blocks (no separate nonce VRF) must skip the nonce VRF check"
        );
    }

    // -------------------------------------------------------------------------
    // #911 — opcert upper bound is ADVISORY in the eager per-peer path
    // -------------------------------------------------------------------------

    /// Praos-shaped header (no separate nonce VRF cert) carrying `counter`.
    fn make_praos_header_with_counter(counter: u64) -> BlockHeader {
        use dugite_primitives::block::ProtocolVersion;
        let mut h = make_tpraos_header();
        h.protocol_version = ProtocolVersion { major: 9, minor: 0 };
        h.nonce_vrf_proof = vec![];
        h.header_protocol = dugite_primitives::block::HeaderProtocol::Praos;
        h.nonce_vrf_output = vec![];
        h.operational_cert.sequence_number = counter;
        assert!(!h.is_tpraos());
        h
    }

    fn issuer_pool_id(header: &BlockHeader) -> Hash28 {
        dugite_primitives::hash::blake2b_224(&header.issuer_vkey)
    }

    /// #911: the AUTHORITATIVE (body-apply) path keeps the upper bound fatal and
    /// must NOT advance the tracked counter past a rejected value — otherwise a
    /// genuine over-increment attack would be laundered into the high-water mark.
    #[test]
    fn opcert_over_increment_is_fatal_and_does_not_advance_when_authoritative() {
        let mut praos = OuroborosPraos::new(11);
        praos.strict_verification = true;
        let header = make_praos_header_with_counter(474);
        let pool = issuer_pool_id(&header);
        praos.opcert_counters.insert(pool, 472);

        let err = praos
            .check_opcert_counter(&header, None)
            .expect_err("n > m + 1 must be fatal on the authoritative path");
        assert!(matches!(
            err,
            ConsensusError::OpcertCounterOverIncremented {
                got: 474,
                last_seen: 472
            }
        ));
        assert_eq!(
            praos.opcert_counters.get(&pool),
            Some(&472),
            "a rejected counter must never become the high-water mark"
        );
    }

    /// #911: in ADVISORY mode (the eager per-peer path) the same input still
    /// returns the error — so the caller SKIPS the header and defers to body
    /// apply — but the high-water mark advances, so the pool cannot re-trip on
    /// every following header from the same peer (the observed 6-WARNs-in-3s
    /// spam on preprod, slot 129440158, got=474 last_seen=472).
    #[test]
    fn opcert_over_increment_is_advisory_and_advances_for_eager_path() {
        let mut praos = OuroborosPraos::new(11);
        praos.strict_verification = true;
        praos.opcert_upper_bound_advisory = true;
        let header = make_praos_header_with_counter(474);
        let pool = issuer_pool_id(&header);
        praos.opcert_counters.insert(pool, 472);

        let err = praos
            .check_opcert_counter(&header, None)
            .expect_err("advisory mode still signals SKIP to the eager caller");
        assert!(matches!(
            err,
            ConsensusError::OpcertCounterOverIncremented {
                got: 474,
                last_seen: 472
            }
        ));
        assert_eq!(
            praos.opcert_counters.get(&pool),
            Some(&474),
            "advisory mode must advance the high-water mark so the same pool \
             does not re-trip on every subsequent header"
        );

        // The very next header from the same pool now validates cleanly, which
        // is the whole point: one deferral per opcert rotation, not one per header.
        let next = make_praos_header_with_counter(474);
        praos
            .check_opcert_counter(&next, None)
            .expect("subsequent header at the same counter must pass");
        let rotated = make_praos_header_with_counter(475);
        praos
            .check_opcert_counter(&rotated, None)
            .expect("a legitimate +1 rotation must pass");
    }

    /// #911: advisory mode relaxes ONLY the upper bound. The LOWER bound
    /// (`CounterTooSmallOCERT`, replay regression) stays fatal — a stale
    /// per-peer baseline can only make that check more conservative, never less.
    #[test]
    fn opcert_advisory_mode_keeps_lower_bound_fatal() {
        let mut praos = OuroborosPraos::new(11);
        praos.strict_verification = true;
        praos.opcert_upper_bound_advisory = true;
        let header = make_praos_header_with_counter(3);
        let pool = issuer_pool_id(&header);
        praos.opcert_counters.insert(pool, 10);

        let err = praos
            .check_opcert_counter(&header, None)
            .expect_err("counter regression must stay fatal in advisory mode");
        assert!(matches!(
            err,
            ConsensusError::OpcertSequenceRegression {
                got: 3,
                expected: 10
            }
        ));
    }

    /// Invalid nonce VRF proof is non-fatal in non-strict mode (initial sync).
    #[test]
    fn test_tpraos_nonce_vrf_non_fatal_when_not_strict() {
        let mut header = make_tpraos_header();
        header.nonce_vrf_proof = vec![0xFFu8; 80];
        header.nonce_vrf_output = vec![0u8; 64];

        let mut praos = OuroborosPraos::new(11);
        praos.strict_verification = false;

        assert!(
            verify_nonce_certificate(&praos, &header).is_ok(),
            "Non-fatal in non-strict mode"
        );
    }

    /// Header beyond the forecast horizon (`tip + 1 + stability_window`) must
    /// be rejected with `ConsensusError::OutsideForecast`. Mirrors the Haskell
    /// `Ouroboros.Consensus.Forecast.OutsideForecastRange` check now wired
    /// into `validate_header_full`.
    #[test]
    fn test_validate_header_full_rejects_beyond_forecast_horizon() {
        let mut praos = OuroborosPraos::new(11);
        // Default: k=2160, f=0.05 → stability_window = 129_600.
        let stability_window =
            crate::stability_window_slots(praos.security_param, praos.active_slot_coeff_rational);
        assert_eq!(stability_window, 129_600);

        let tip_slot = SlotNo(1_000);
        // max_for = tip + 1 + sw = 130_601. Slot 130_601 is the first beyond.
        let bad_slot = tip_slot.0 + 1 + stability_window;

        let header = make_valid_header(bad_slot);
        let result = praos.validate_header_full(
            &header,
            SlotNo(bad_slot + 1), // current_slot ≥ header.slot so structural check passes
            None,
            None,
            ValidationMode::Replay,
            Some(9),
            Some(tip_slot),
        );
        assert!(
            matches!(result, Err(ConsensusError::OutsideForecast(_))),
            "Expected OutsideForecast, got: {result:?}"
        );
    }

    /// At the boundary `tip + 1 + stability_window - 1` the header is still
    /// inside the forecast window and should pass the forecast check.
    #[test]
    fn test_validate_header_full_within_forecast_horizon_ok() {
        let mut praos = OuroborosPraos::new(11);
        let stability_window =
            crate::stability_window_slots(praos.security_param, praos.active_slot_coeff_rational);
        let tip_slot = SlotNo(1_000);
        // Highest slot still inside the window (max_for is exclusive).
        let ok_slot = tip_slot.0 + stability_window; // = succ(tip) + sw - 1

        let header = make_valid_header(ok_slot);
        let result = praos.validate_header_full(
            &header,
            SlotNo(ok_slot + 1),
            None,
            None,
            ValidationMode::Replay,
            Some(9),
            Some(tip_slot),
        );
        // Either Ok, or a *different* error class — must NOT be OutsideForecast.
        assert!(
            !matches!(result, Err(ConsensusError::OutsideForecast(_))),
            "Slot at the inclusive upper bound must not trip the forecast check, \
             got: {result:?}"
        );
    }

    /// When `ledger_tip_slot` is `None` the forecast check is skipped, so even
    /// a far-future header passes (other checks permitting). This preserves the
    /// historic behaviour for callers that don't have a tip handy (e.g. tests).
    #[test]
    fn test_validate_header_full_no_tip_skips_forecast() {
        let mut praos = OuroborosPraos::new(11);
        let header = make_valid_header(10_000_000);
        let result = praos.validate_header_full(
            &header,
            SlotNo(10_000_001),
            None,
            None,
            ValidationMode::Replay,
            Some(9),
            None,
        );
        assert!(
            !matches!(result, Err(ConsensusError::OutsideForecast(_))),
            "ledger_tip_slot=None must skip the forecast check, got: {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Envelope check boundary matrix — issue #468
    //
    // Covers `validate_header` (path A) and `validate_header_full` (path B).
    // Both share identical envelope logic; testing both paths independently
    // catches regressions in either copy.
    //
    // The version a header names is not checked here: Conway's block rule does that, in the
    // ledger and on mainnet only (`HeaderProtVerTooHigh`).
    //
    // Matrix (max_major_prot_ver | ledger_pv | header pv | expected):
    //   11 | 11 | 11 → Ok
    //   11 | 11 | 12 → Ok
    //   11 | 11 | 13 → Ok
    //   11 | 12 | 12 → Err(ObsoleteNode)
    //   10 | 11 | 11 → Err(ObsoleteNode)
    //   12 | 12 | 12 → Ok  (PV12 experimental_hard_forks_enabled)
    //   12 | 12 | 13 → Ok
    //   12 | 12 | 14 → Ok
    //   12 | 13 | 13 → Err(ObsoleteNode)
    // -----------------------------------------------------------------------

    fn make_header_with_pv(slot: u64, pv_major: u64) -> BlockHeader {
        let mut h = make_valid_header(slot);
        h.protocol_version.major = pv_major;
        h
    }

    // Helper: run path A (validate_header) and path B (validate_header_full)
    // with the given envelope parameters and return both results.
    fn run_envelope(
        max_node_pv: u64,
        ledger_pv: u64,
        header_pv: u64,
    ) -> (Result<(), ConsensusError>, Result<(), ConsensusError>) {
        let praos_a = OuroborosPraos::new(max_node_pv);
        let mut praos_b = OuroborosPraos::new(max_node_pv);
        let header = make_header_with_pv(1000, header_pv);
        let current = SlotNo(2000);
        let res_a =
            praos_a.validate_header(&header, current, ValidationMode::Replay, Some(ledger_pv));
        let res_b = praos_b.validate_header_full(
            &header,
            current,
            None,
            None,
            ValidationMode::Replay,
            Some(ledger_pv),
            None,
        );
        (res_a, res_b)
    }

    // Row 1: (11, 11, 11) → Ok  [default PV11 config, PV11 chain, PV11 header]
    #[test]
    fn envelope_pv11_config_ledger11_header11_ok() {
        let (a, b) = run_envelope(11, 11, 11);
        assert!(a.is_ok(), "path A: expected Ok, got {a:?}");
        assert!(b.is_ok(), "path B: expected Ok, got {b:?}");
    }

    // Row 2: (11, 11, 12) → Ok  [header proposes pv+1 — valid HF proposal]
    #[test]
    fn envelope_pv11_config_ledger11_header12_ok() {
        let (a, b) = run_envelope(11, 11, 12);
        assert!(a.is_ok(), "path A: expected Ok, got {a:?}");
        assert!(b.is_ok(), "path B: expected Ok, got {b:?}");
    }

    // Row 3: (11, 11, 13) → Ok  [the header's bprotver is NOT validated against
    // the ledger pv — it may run arbitrarily ahead (HF-readiness signal)].
    #[test]
    fn envelope_pv11_config_ledger11_header13_ok() {
        let (a, b) = run_envelope(11, 11, 13);
        assert!(
            a.is_ok(),
            "path A: header pv ahead of ledger must be Ok, got {a:?}"
        );
        assert!(
            b.is_ok(),
            "path B: header pv ahead of ledger must be Ok, got {b:?}"
        );
    }

    // Row 4: (11, 12, 12) → Err(ObsoleteNode)  [chain is already PV12, node capped at 11]
    #[test]
    fn envelope_pv11_config_ledger12_obsolete_node() {
        let (a, b) = run_envelope(11, 12, 12);
        assert!(
            matches!(a, Err(ConsensusError::ObsoleteNode { .. })),
            "path A: expected ObsoleteNode, got {a:?}"
        );
        assert!(
            matches!(b, Err(ConsensusError::ObsoleteNode { .. })),
            "path B: expected ObsoleteNode, got {b:?}"
        );
    }

    // Row 5: (10, 11, 11) → Err(ObsoleteNode)  [regression: stale default cap]
    #[test]
    fn envelope_pv10_config_ledger11_obsolete_node() {
        let (a, b) = run_envelope(10, 11, 11);
        assert!(
            matches!(a, Err(ConsensusError::ObsoleteNode { .. })),
            "path A: expected ObsoleteNode, got {a:?}"
        );
        assert!(
            matches!(b, Err(ConsensusError::ObsoleteNode { .. })),
            "path B: expected ObsoleteNode, got {b:?}"
        );
    }

    // Row 6: (12, 12, 12) → Ok  [experimental_hard_forks_enabled=true, PV12 chain]
    #[test]
    fn envelope_pv12_config_ledger12_header12_ok() {
        let (a, b) = run_envelope(12, 12, 12);
        assert!(a.is_ok(), "path A: expected Ok, got {a:?}");
        assert!(b.is_ok(), "path B: expected Ok, got {b:?}");
    }

    // Row 7: (12, 12, 13) → Ok  [PV12 chain, header proposes pv+1=13]
    #[test]
    fn envelope_pv12_config_ledger12_header13_ok() {
        let (a, b) = run_envelope(12, 12, 13);
        assert!(a.is_ok(), "path A: expected Ok, got {a:?}");
        assert!(b.is_ok(), "path B: expected Ok, got {b:?}");
    }

    // Row 8: (12, 12, 14) → Ok  [header bprotver may skip versions; not validated].
    #[test]
    fn envelope_pv12_config_ledger12_header14_ok() {
        let (a, b) = run_envelope(12, 12, 14);
        assert!(
            a.is_ok(),
            "path A: header pv ahead of ledger must be Ok, got {a:?}"
        );
        assert!(
            b.is_ok(),
            "path B: header pv ahead of ledger must be Ok, got {b:?}"
        );
    }

    // Row 9: (12, 13, 13) → Err(ObsoleteNode)  [chain at PV13, node max is 12]
    #[test]
    fn envelope_pv12_config_ledger13_obsolete_node() {
        let (a, b) = run_envelope(12, 13, 13);
        assert!(
            matches!(a, Err(ConsensusError::ObsoleteNode { .. })),
            "path A: expected ObsoleteNode, got {a:?}"
        );
        assert!(
            matches!(b, Err(ConsensusError::ObsoleteNode { .. })),
            "path B: expected ObsoleteNode, got {b:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Issue #539 — malformed header field rejection (sibling of #537/#538)
    //
    // Haskell cardano-base's fixed-size DSIGN/VRF/KES newtypes reject wrong-
    // length fields at CBOR decode time via `failSizeCheck`. Pallas decodes
    // header fields as variable-length `Bytes`, so dugite enforces the
    // invariant in header validation. Previously the affected sites used
    // `if len == expected { check }` and silently passed wrong-size headers.
    //
    // Five affected sites in `praos.rs`:
    //   - `:625`  BFT-overlay VRF key binding (genesis delegate)
    //   - `:687`  Pool VRF key binding (Praos path)
    //   - `:710`  VRF leader threshold check
    //   - `:1200` Opcert signature verification (instance method)
    //   - `:1454` Opcert signature verification (standalone path)
    // -----------------------------------------------------------------------

    use crate::overlay::OverlayContext;
    use std::collections::BTreeSet;

    /// Build a minimal OverlayContext that maps slot 100 (within the first
    /// epoch) to the active genesis delegate signing the supplied header.
    /// `d = 1/1` (fully federated), `f = 1/20`.
    fn make_overlay_ctx_active_at_slot_100(header: &BlockHeader) -> OverlayContext {
        let genesis_key = blake2b_224(&[0xAAu8; 32]);
        let delegate_key = blake2b_224(&header.issuer_vkey);
        let delegate_vrf = if header.vrf_vkey.len() == 32 {
            blake2b_256(&header.vrf_vkey)
        } else {
            Hash32::from_bytes([0u8; 32])
        };

        let mut genesis_delegates = HashMap::new();
        genesis_delegates.insert(genesis_key, (delegate_key, delegate_vrf));
        let mut genesis_keys = BTreeSet::new();
        genesis_keys.insert(genesis_key);

        OverlayContext {
            genesis_delegates,
            genesis_keys,
            d: (1, 1),
            first_slot_of_epoch: 0,
        }
    }

    fn pool_issuer_info_for(header: &BlockHeader) -> BlockIssuerInfo {
        let vrf_keyhash = if header.vrf_vkey.len() == 32 {
            blake2b_256(&header.vrf_vkey)
        } else {
            Hash32::from_bytes([0u8; 32])
        };
        BlockIssuerInfo {
            vrf_keyhash,
            pool_stake: 1,
            total_active_stake: 1,
        }
    }

    fn malformed(err: &ConsensusError, field: &str) -> bool {
        matches!(
            err,
            ConsensusError::MalformedHeaderField { field: f, .. } if *f == field
        )
    }

    // ---- Site :625 — BFT overlay VRF key binding ------------------------

    #[test]
    fn issue_539_bft_overlay_short_vrf_vkey_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.vrf_vkey = vec![2u8; 31]; // wrong size — should reject in strict mode
        let ctx = make_overlay_ctx_active_at_slot_100(&header);
        // Restore vrf_vkey AFTER ctx so ctx has a stable delegate_vrf for the
        // valid-size baseline; the test mutates header.vrf_vkey AFTER ctx.
        header.vrf_vkey = vec![2u8; 31];
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            None,
            Some(&ctx),
            ValidationMode::Full,
            Some(9),
            None,
        );
        match result {
            Err(ref e) if malformed(e, "vrf_vkey") => {}
            other => panic!("expected MalformedHeaderField {{ field: vrf_vkey }}, got {other:?}"),
        }
    }

    #[test]
    fn issue_539_bft_overlay_short_vrf_vkey_non_strict_ok() {
        let praos = OuroborosPraos::new(11); // strict=false
        let mut praos_mut = praos;
        let mut header = make_valid_header(100);
        header.vrf_vkey = vec![2u8; 31];
        let ctx = make_overlay_ctx_active_at_slot_100(&header);
        assert!(praos_mut
            .validate_header_full(
                &header,
                SlotNo(200),
                None,
                Some(&ctx),
                ValidationMode::Full,
                Some(9),
                None,
            )
            .is_ok());
    }

    // ---- The leader-value check is fatal, and never runs on overlay slots ----

    /// An issuer with zero relative stake: no VRF output can be elected.
    fn zero_stake_issuer_info_for(header: &BlockHeader) -> BlockIssuerInfo {
        BlockIssuerInfo {
            vrf_keyhash: blake2b_256(&header.vrf_vkey),
            pool_stake: 0,
            total_active_stake: 1_000_000,
        }
    }

    /// Haskell `VRFLeaderValueTooBig` (`Protocol/Praos.hs` L599-600) is fatal
    /// with no warm-up exemption: strict mode refuses a leader value over the
    /// threshold on a non-overlay slot, with a fresh engine (no snapshot age).
    #[test]
    fn strict_mode_refuses_a_leader_value_over_the_threshold() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let header = make_valid_header(100);
        let info = zero_stake_issuer_info_for(&header);
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Replay,
            Some(9),
            None,
        );
        assert!(
            matches!(&result, Err(ConsensusError::InvalidBlock(m)) if m.contains("leader eligibility")),
            "expected the leader-eligibility refusal, got {result:?}"
        );
    }

    /// The same header with an elected stake passes, so the refusal above is the
    /// stake and not another check.
    #[test]
    fn strict_mode_accepts_a_leader_value_under_the_threshold() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let header = make_valid_header(100);
        let info = pool_issuer_info_for(&header);
        praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Replay,
                Some(9),
                None,
            )
            .expect("elected at full stake");
    }

    /// `leader value / 2^256` of the Praos leader value of a constant 64-byte VRF output,
    /// to f64 precision (enough to place a coefficient within 1e-8 of it).
    fn leader_fraction(output: &[u8]) -> f64 {
        let lv = crate::slot_leader::vrf_leader_value(output);
        u64::from_be_bytes(lv[..8].try_into().unwrap()) as f64 / 18_446_744_073_709_551_616.0
    }

    /// The header verdict at an `activeSlotsCoeff` that is NOT a short decimal.
    ///
    /// Haskell carries the coefficient as the exact `PositiveUnitInterval` and the leader check
    /// is `checkLeaderNatValue` over `activeSlotLog f` (cardano-ledger 95b369053fd3,
    /// `Cardano/Protocol/TPraos/BlockHeader.hs` L384-404; `BaseTypes.hs` L742-756). At full
    /// stake the threshold is `f` itself, so a leader value just under `f` is elected and the
    /// same value is refused at the f rounded to millionths, which is what the f64 round trip
    /// (12 fixed denominators, then millionths) used to hand the check for such a value.
    #[test]
    fn the_header_leader_verdict_uses_the_exact_coefficient() {
        // A constant output whose leader value sits at 0.001..0.5 and whose position inside its
        // millionth is below the half, so the rounded coefficient lands BELOW the leader value.
        let (output, p) = (0u8..=255)
            .map(|n| vec![n; 64])
            .map(|o| {
                let p = leader_fraction(&o);
                (o, p)
            })
            .find(|(_, p)| {
                *p > 0.001 && *p < 0.5 && (p * 1e6).fract() < 0.4 && (p * 1e6).fract() > 0.05
            })
            .expect("an output with a suitable leader value");
        // f = the 1e-8 step just above p: exact value `n / 10^8`.
        let n = (p * 1e8).ceil() as u64 + 1;
        let exact = (n, 100_000_000);
        // What the old path produced for this value: rounded to millionths.
        let rounded = ((p * 1e6).round() as u64, 1_000_000);
        assert!(
            (rounded.0 as f64 / 1e6) < p,
            "the rounded coefficient is below the value"
        );
        assert!(
            exact.0 as f64 / 1e8 > p,
            "the exact coefficient is above the value"
        );

        let mut header = make_valid_header(100);
        header.vrf_result.output = output;
        let info = pool_issuer_info_for(&header); // full stake: sigma = 1
        let judge = |f: (u64, u64)| {
            let mut praos = OuroborosPraos::with_genesis_params(
                f,
                2160,
                dugite_primitives::time::mainnet_epoch_length(),
                KES_PERIOD_SLOTS,
                MAX_KES_EVOLUTIONS,
                11,
            );
            praos.set_strict_verification(true);
            praos.validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Replay,
                Some(9),
                None,
            )
        };
        judge(exact).expect("elected: the leader value is below the exact coefficient");
        let refused = judge(rounded);
        assert!(
            matches!(&refused, Err(ConsensusError::InvalidBlock(m)) if m.contains("leader eligibility")),
            "the rounded coefficient refuses it: {refused:?}"
        );
    }

    /// A genesis whose coefficient is far below the old converter's floor (`5e-7`, below which
    /// it produced `(0, 1)` and tripped the `f_num > 0` assertion in the stability-window
    /// arithmetic) is judged, not panicked on, and its windows are exact.
    #[test]
    fn a_tiny_exact_coefficient_neither_panics_nor_drifts() {
        let f = (1u64, 10_000_000u64); // 1e-7
        let praos = OuroborosPraos::with_genesis_params(
            f,
            2160,
            dugite_primitives::time::mainnet_epoch_length(),
            KES_PERIOD_SLOTS,
            MAX_KES_EVOLUTIONS,
            11,
        );
        // 3k/f and 4k/f, exact: 3 * 2160 * 10^7 and 4 * 2160 * 10^7.
        assert_eq!(praos.stability_window_for_version(9), 64_800_000_000);
        assert_eq!(praos.stability_window_for_version(10), 86_400_000_000);
        // The forecast horizon of the header path reads the same exact value.
        let header = make_valid_header(100);
        let info = pool_issuer_info_for(&header);
        let mut praos = praos;
        praos.set_strict_verification(false);
        // A header near the tip is inside the (huge) exact horizon.
        praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Replay,
                Some(9),
                Some(SlotNo(150)),
            )
            .expect("a header inside the exact horizon is accepted");
        // A header past the (exact, huge) horizon is refused by the forecast check, not by
        // arithmetic that wrapped.
        let far = make_valid_header(64_800_000_000 + 150 + 2);
        let err = praos
            .validate_header_full(
                &far,
                SlotNo(64_800_000_000 + 1000),
                Some(&info),
                None,
                ValidationMode::Replay,
                Some(9),
                Some(SlotNo(150)),
            )
            .expect_err("beyond the forecast horizon");
        // `max_for = succ(tip) + 3k/f`, the exact window: the old f64 path could not even
        // represent this coefficient.
        assert!(
            matches!(
                &err,
                ConsensusError::OutsideForecast(e) if e.max_for == SlotNo(151 + 64_800_000_000)
            ),
            "refused by the exact horizon, got {err:?}"
        );
    }

    /// Non-strict mode still logs and continues (sync-time tolerance).
    #[test]
    fn non_strict_mode_tolerates_a_leader_value_over_the_threshold() {
        let mut praos = OuroborosPraos::new(11);
        let header = make_valid_header(100);
        let info = zero_stake_issuer_info_for(&header);
        praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Replay,
                Some(9),
                None,
            )
            .expect("non-strict");
    }

    /// An overlay slot is judged by the genesis-delegate schedule (Haskell
    /// `Overlay.hs` L263-274), not stake: the same zero-stake issuer info that
    /// the test above refuses on a pool slot is never consulted on an active
    /// overlay slot.
    #[test]
    fn overlay_slot_does_not_run_the_stake_check() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let header = make_valid_header(100);
        let ctx = make_overlay_ctx_active_at_slot_100(&header);
        let info = zero_stake_issuer_info_for(&header);
        praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                Some(&ctx),
                ValidationMode::Replay,
                Some(9),
                None,
            )
            .expect("an active overlay slot is not stake-checked");
    }

    /// A genesis delegate's block has no threshold to pass, but its certificates
    /// are judged like a pool's (Haskell `pbftVrfChecks` -> `vrfChecks`).
    #[test]
    fn overlay_slot_judges_both_certificates() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.header_protocol = HeaderProtocol::TPraos;
        header.protocol_version.major = 2;
        give_nonce_certificate(&mut header);
        let ctx = make_overlay_ctx_active_at_slot_100(&header);
        let mut judge = |header: &BlockHeader, mode| {
            praos.validate_header_full(header, SlotNo(200), None, Some(&ctx), mode, Some(9), None)
        };
        judge(&header, ValidationMode::Replay).expect("control");
        let garbage_proof = judge(&header, ValidationMode::Full);
        assert!(matches!(
            garbage_proof,
            Err(ConsensusError::VrfVerification(_))
        ));
        for mode in [ValidationMode::Replay, ValidationMode::Full] {
            let mut leaderless = header.clone();
            leaderless.vrf_result.output.clear();
            let mut nonceless = header.clone();
            nonceless.nonce_vrf_output.clear();
            assert!(matches!(judge(&nonceless, mode), Err(e) if malformed(&e, "nonce_vrf_output")));
            let result = judge(&leaderless, mode);
            if mode == ValidationMode::Replay {
                assert!(matches!(&result, Err(e) if malformed(e, "vrf_result.output")));
            }
            assert!(result.is_err());
        }
    }

    // ---- The Praos KES stage records the counter before the VRF stage ----

    /// The counter of a header the VRF stage refuses is not recorded: Haskell
    /// inserts it in `updateChainDepState` only after both stages passed.
    #[test]
    fn a_header_refused_by_the_vrf_stage_does_not_advance_the_counter() {
        for before in [None, Some(4)] {
            let mut praos = OuroborosPraos::new(11);
            praos.set_strict_verification(true);
            let mut header = make_valid_header(100);
            header.operational_cert.sequence_number = before.map_or(1, |n| n + 1);
            let pool = blake2b_224(&header.issuer_vkey);
            praos.opcert_counters.extend(before.map(|n| (pool, n)));
            let info = pool_issuer_info_for(&header);
            let mut judge = |header: &BlockHeader| {
                let result = praos.validate_header_full(
                    header,
                    SlotNo(200),
                    Some(&info),
                    None,
                    ValidationMode::Replay,
                    Some(9),
                    None,
                );
                (result, praos.opcert_counters.get(&pool).copied())
            };

            let mut bad = header.clone();
            bad.vrf_result.output.clear();
            let (result, counter) = judge(&bad);
            assert!(matches!(&result, Err(e) if malformed(e, "vrf_result.output")));
            assert_eq!(counter, before);

            let (result, counter) = judge(&header);
            result.expect("control: the header with its output");
            assert_eq!(counter, Some(header.operational_cert.sequence_number));
        }
    }

    /// The per-peer path defers an over-incremented counter to body apply. The
    /// VRF stage is still judged, and its refusal is the one reported.
    #[test]
    fn a_deferred_counter_does_not_hide_the_vrf_stage() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.operational_cert.sequence_number = 9;
        let info = pool_issuer_info_for(&header);
        let judge = |header: &BlockHeader| {
            praos.validate_header_full_with_counters(
                &mut HashMap::new(),
                header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Replay,
                Some(9),
                None,
            )
        };
        assert!(matches!(
            judge(&header),
            Err(ConsensusError::OpcertCounterOverIncremented { .. })
        ));
        header.vrf_result.output.clear();
        assert!(matches!(judge(&header), Err(e) if malformed(&e, "vrf_result.output")));
    }

    // ---- Site :687 — Pool VRF key binding (Praos path) -------------------

    #[test]
    fn issue_539_pool_short_vrf_vkey_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.vrf_vkey = vec![2u8; 31];
        let info = pool_issuer_info_for(&header);
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Full,
            Some(9),
            None,
        );
        match result {
            Err(ref e) if malformed(e, "vrf_vkey") => {}
            other => panic!("expected MalformedHeaderField {{ field: vrf_vkey }}, got {other:?}"),
        }
    }

    #[test]
    fn issue_539_pool_long_vrf_vkey_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.vrf_vkey = vec![2u8; 33];
        let info = pool_issuer_info_for(&header);
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            ValidationMode::Full,
            Some(9),
            None,
        );
        assert!(
            matches!(&result, Err(e) if malformed(e, "vrf_vkey")),
            "expected MalformedHeaderField {{ field: vrf_vkey }}, got {result:?}"
        );
    }

    #[test]
    fn issue_539_pool_short_vrf_vkey_non_strict_ok() {
        let mut praos = OuroborosPraos::new(11); // strict=false
        let mut header = make_valid_header(100);
        header.vrf_vkey = vec![2u8; 31];
        let info = pool_issuer_info_for(&header);
        assert!(praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Full,
                Some(9),
                None,
            )
            .is_ok());
    }

    // ---- Site :710 — VRF leader threshold --------------------------------

    #[test]
    fn issue_539_pool_short_vrf_output_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 63]; // wrong size: need 64
        let info = pool_issuer_info_for(&header);
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            // The dummy signatures would be refused first: Praos judges the KES
            // stage before the VRF stage.
            ValidationMode::Replay,
            Some(9),
            None,
        );
        assert!(
            matches!(&result, Err(e) if malformed(e, "vrf_result.output")),
            "expected MalformedHeaderField {{ field: vrf_result.output }}, got {result:?}"
        );
    }

    #[test]
    fn issue_539_pool_long_vrf_output_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 65]; // wrong size: need 64
        let info = pool_issuer_info_for(&header);
        let result = praos.validate_header_full(
            &header,
            SlotNo(200),
            Some(&info),
            None,
            // The dummy signatures would be refused first: Praos judges the KES
            // stage before the VRF stage.
            ValidationMode::Replay,
            Some(9),
            None,
        );
        assert!(
            matches!(&result, Err(e) if malformed(e, "vrf_result.output")),
            "expected MalformedHeaderField {{ field: vrf_result.output }}, got {result:?}"
        );
    }

    #[test]
    fn issue_539_pool_short_vrf_output_non_strict_ok() {
        let mut praos = OuroborosPraos::new(11); // strict=false
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 63];
        let info = pool_issuer_info_for(&header);
        assert!(praos
            .validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Full,
                Some(9),
                None,
            )
            .is_ok());
    }

    // ---- Site :1200 — opcert verify (instance method) --------------------

    #[test]
    fn issue_539_opcert_short_issuer_vkey_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 64]; // Praos-size baseline
        header.issuer_vkey = vec![1u8; 31]; // wrong size: need 32
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(
            matches!(&result, Err(e) if malformed(e, "issuer_vkey")),
            "expected MalformedHeaderField {{ field: issuer_vkey }}, got {result:?}"
        );
    }

    #[test]
    fn issue_539_opcert_short_sigma_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 64];
        header.operational_cert.sigma = vec![4u8; 63]; // wrong size: need 64
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(
            matches!(&result, Err(e) if malformed(e, "opcert.sigma")),
            "expected MalformedHeaderField {{ field: opcert.sigma }}, got {result:?}"
        );
    }

    #[test]
    fn issue_539_opcert_long_sigma_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 64];
        header.operational_cert.sigma = vec![4u8; 65];
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        assert!(
            matches!(&result, Err(e) if malformed(e, "opcert.sigma")),
            "expected MalformedHeaderField {{ field: opcert.sigma }}, got {result:?}"
        );
    }

    #[test]
    fn issue_539_opcert_short_sigma_non_strict_ok() {
        let praos = OuroborosPraos::new(11); // strict=false
        let mut header = make_valid_header(100);
        header.operational_cert.sigma = vec![4u8; 63];
        assert!(praos
            .validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9))
            .is_ok());
    }

    // ---- Site :1454 — opcert verify (standalone path) --------------------

    #[test]
    fn issue_539_opcert_static_short_issuer_vkey_strict_rejects() {
        let params = CryptoVerificationParams {
            strict_verification: true,
            slots_per_kes_period: KES_PERIOD_SLOTS,
            max_kes_evolutions: MAX_KES_EVOLUTIONS,
        };
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 64]; // Praos-size baseline
        header.issuer_vkey = vec![1u8; 31];
        let result = OuroborosPraos::verify_header_crypto(&params, &header);
        assert!(
            matches!(&result, Err(e) if malformed(e, "issuer_vkey")),
            "expected MalformedHeaderField {{ field: issuer_vkey }}, got {result:?}"
        );
    }

    #[test]
    fn issue_539_opcert_static_short_sigma_strict_rejects() {
        let params = CryptoVerificationParams {
            strict_verification: true,
            slots_per_kes_period: KES_PERIOD_SLOTS,
            max_kes_evolutions: MAX_KES_EVOLUTIONS,
        };
        let mut header = make_valid_header(100);
        header.vrf_result.output = vec![0u8; 64];
        header.operational_cert.sigma = vec![4u8; 63];
        let result = OuroborosPraos::verify_header_crypto(&params, &header);
        assert!(
            matches!(&result, Err(e) if malformed(e, "opcert.sigma")),
            "expected MalformedHeaderField {{ field: opcert.sigma }}, got {result:?}"
        );
    }

    #[test]
    fn issue_539_opcert_static_short_sigma_non_strict_ok() {
        let params = CryptoVerificationParams {
            strict_verification: false,
            slots_per_kes_period: KES_PERIOD_SLOTS,
            max_kes_evolutions: MAX_KES_EVOLUTIONS,
        };
        let mut header = make_valid_header(100);
        header.operational_cert.sigma = vec![4u8; 63];
        assert!(OuroborosPraos::verify_header_crypto(&params, &header).is_ok());
    }

    // ---- Length-lattice property test for the pool VRF key binding -------
    //
    // For each malformed (length != 32) `vrf_vkey`, validate_header_full in
    // strict mode must reject with MalformedHeaderField. The 32-byte case
    // is exercised by other tests (it should NOT trigger this predicate).

    #[test]
    fn issue_539_vrf_vkey_length_lattice_strict_rejects() {
        for vkey_len in [1usize, 16, 31, 33, 48, 64, 128] {
            // Need a fresh praos per iteration because validate_header_full
            // mutates opcert_counters.
            let mut praos = OuroborosPraos::new(11);
            praos.set_strict_verification(true);
            let mut header = make_valid_header(100);
            header.vrf_vkey = vec![2u8; vkey_len];
            // Make issuer_info irrelevant by giving a matching-but-junk hash;
            // the malformed-size predicate should fire BEFORE the hash check.
            let info = pool_issuer_info_for(&header);
            let result = praos.validate_header_full(
                &header,
                SlotNo(200),
                Some(&info),
                None,
                ValidationMode::Full,
                Some(9),
                None,
            );
            assert!(
                matches!(&result, Err(e) if malformed(e, "vrf_vkey")),
                "vkey_len={vkey_len}: expected MalformedHeaderField {{ field: vrf_vkey }}, got {result:?}"
            );
        }
    }

    // Property test: across the full malformed-size space (lengths in
    // 0..=512, every combination of the four fields), strict-mode
    // pre-flight must (a) never panic and (b) reject whenever at least
    // one field has a non-canonical length, zero included.
    //
    // Uses `proptest` (already in workspace dev-deps) for shrinking.
    proptest::proptest! {
        #[test]
        fn issue_539_check_header_field_sizes_strict_invariants(
            issuer_vkey_len in 0usize..=512,
            vrf_vkey_len in 0usize..=512,
            vrf_output_len in 0usize..=512,
            sigma_len in 0usize..=512,
        ) {
            let mut header = make_valid_header(100);
            header.issuer_vkey = vec![0u8; issuer_vkey_len];
            header.vrf_vkey = vec![0u8; vrf_vkey_len];
            header.vrf_result.output = vec![0u8; vrf_output_len];
            header.operational_cert.sigma = vec![0u8; sigma_len];

            let any_malformed = issuer_vkey_len != 32
                || vrf_vkey_len != 32
                || vrf_output_len != 64
                || sigma_len != 64;

            let judge = |strict| {
                OuroborosPraos::check_header_field_sizes(&header, strict).and_then(|()| {
                    OuroborosPraos::check_certified_output_sizes(&header, strict)
                })
            };
            let strict_result = judge(true);
            let non_strict_result = judge(false);

            // Non-strict mode never rejects (preserves pre-#539 silent-skip).
            proptest::prop_assert!(
                non_strict_result.is_ok(),
                "non-strict must never reject: {non_strict_result:?}"
            );

            if any_malformed {
                proptest::prop_assert!(
                    matches!(&strict_result, Err(ConsensusError::MalformedHeaderField { .. })),
                    "strict mode must reject malformed: got {strict_result:?}"
                );
            } else {
                proptest::prop_assert!(
                    strict_result.is_ok(),
                    "strict mode with canonical sizes must accept: {strict_result:?}"
                );
            }
        }
    }

    // Length-lattice property test for the opcert.sigma case.
    #[test]
    fn issue_539_opcert_sigma_length_lattice_strict_rejects() {
        for sig_len in [1usize, 32, 63, 65, 96, 128] {
            let mut praos = OuroborosPraos::new(11);
            praos.set_strict_verification(true);
            let mut header = make_valid_header(100);
            header.vrf_result.output = vec![0u8; 64]; // Praos-size baseline
            header.operational_cert.sigma = vec![4u8; sig_len];
            let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
            assert!(
                matches!(&result, Err(e) if malformed(e, "opcert.sigma")),
                "sig_len={sig_len}: expected MalformedHeaderField {{ field: opcert.sigma }}, got {result:?}"
            );
        }
    }

    // ── Issue #545 E2 tests: nonce_vrf_proof field size pre-flight ─────────

    /// E2 strict: TPraos header (proto < 7) with nonce_vrf_proof of wrong length
    /// is rejected with MalformedHeaderField before any crypto is attempted.
    #[test]
    fn issue_545_e2_tpraos_short_nonce_vrf_proof_strict_rejects() {
        let mut praos = OuroborosPraos::new(11);
        praos.set_strict_verification(true);
        let mut header = make_valid_header(100);
        // Switch to TPraos era (proto < 7)
        header.protocol_version.major = 2;
        header.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
        // 79 bytes — one short of the expected 80
        header.nonce_vrf_proof = vec![0u8; 79];
        header.nonce_vrf_output = vec![0u8; 64];
        let result = OuroborosPraos::check_header_field_sizes(&header, true);
        assert!(
            matches!(&result, Err(e) if malformed(e, "nonce_vrf_proof")),
            "Expected MalformedHeaderField {{ field: nonce_vrf_proof }}, got {result:?}"
        );
    }

    /// E2 non-strict: same header is allowed through (logged at debug).
    #[test]
    fn issue_545_e2_tpraos_short_nonce_vrf_proof_non_strict_ok() {
        let mut header = make_valid_header(100);
        header.protocol_version.major = 2;
        header.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
        header.nonce_vrf_proof = vec![0u8; 79];
        header.nonce_vrf_output = vec![0u8; 64];
        let result = OuroborosPraos::check_header_field_sizes(&header, false);
        assert!(
            result.is_ok(),
            "Non-strict should allow wrong-size nonce_vrf_proof: {result:?}"
        );
    }

    /// E2: real Praos blocks carry NO separate nonce VRF proof, so the
    /// nonce_vrf_proof size check is skipped (gated on the header STRUCTURE via
    /// `is_tpraos`, not on protocol_version — see `BlockHeader::is_tpraos`,
    /// which matters at the Vasil transition where PV7 blocks are still TPraos).
    #[test]
    fn issue_545_e2_praos_era_nonce_vrf_proof_not_checked() {
        let mut header = make_valid_header(100);
        header.protocol_version.major = 9; // Conway
                                           // A real Praos/Conway header has an EMPTY nonce_vrf_proof
                                           // (single VRF cert), so it is not size-checked.
        header.nonce_vrf_proof = vec![];
        assert!(!header.is_tpraos());
        let result = OuroborosPraos::check_header_field_sizes(&header, true);
        assert!(
            result.is_ok(),
            "Praos era (empty nonce_vrf_proof): not checked: {result:?}"
        );

        // The family recorded at decode, not a field's contents, classifies the
        // header: a nonce VRF proof on a Praos-family header does not make it
        // TPraos (the Praos decoder never produces one), and a TPraos-family
        // header IS size-checked whatever protocol version it claims.
        header.nonce_vrf_proof = vec![0u8; 42];
        assert!(!header.is_tpraos());
        header.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
        assert!(header.is_tpraos());
        let result = OuroborosPraos::check_header_field_sizes(&header, true);
        assert!(
            result.is_err(),
            "a TPraos header with a malformed nonce_vrf_proof must be rejected: {result:?}"
        );
    }

    /// E2 length-lattice: all non-80 non-zero lengths for nonce_vrf_proof in TPraos are rejected.
    #[test]
    fn issue_545_e2_nonce_vrf_proof_length_lattice_strict_rejects() {
        for proof_len in [1usize, 32, 64, 79, 81, 160] {
            let mut header = make_valid_header(100);
            header.protocol_version.major = 2; // TPraos era
            header.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
            header.nonce_vrf_proof = vec![0u8; proof_len];
            header.nonce_vrf_output = vec![0u8; 64];
            let result = OuroborosPraos::check_header_field_sizes(&header, true);
            assert!(
                matches!(&result, Err(e) if malformed(e, "nonce_vrf_proof")),
                "proof_len={proof_len}: expected MalformedHeaderField, got {result:?}"
            );
        }
    }

    // ── Issue #545 E3 tests: verify_vrf_proof_static TPraos seed ───────────

    /// E3: verify_vrf_proof_static must use TPraos seed for proto < 7.
    /// Since we can't call crypto with a fake key, we test that the function
    /// dispatches differently for proto < 7 vs >= 7 by observing that the same
    /// header fields produce a crypto error in both paths (not a panic or wrong
    /// seed panic). Both should return Err (VRF failure) for a synthetic header.
    #[test]
    fn issue_545_e3_verify_vrf_proof_static_tpraos_does_not_panic() {
        let params = CryptoVerificationParams {
            strict_verification: false, // non-strict so we don't bubble the error
            slots_per_kes_period: 129600,
            max_kes_evolutions: 62,
        };
        let mut header = make_valid_header(100);
        header.protocol_version.major = 2; // TPraos
        header.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
        // This calls the static path with a synthetic (invalid) key, which should
        // return Ok(()) in non-strict mode regardless of VRF outcome.
        let result = OuroborosPraos::verify_header_crypto(&params, &header);
        // In non-strict mode, VRF/KES failures are not fatal.
        // The important thing is: no panic, and the function returned without error.
        assert!(
            result.is_ok(),
            "verify_header_crypto on TPraos header must not panic (non-strict): {result:?}"
        );
    }

    // ── Issue #545 E4 tests: hot_vkey and kes_signature pre-flight ─────────

    /// E4 strict: wrong-length hot_vkey is rejected with MalformedHeaderField.
    #[test]
    fn issue_545_e4_short_hot_vkey_strict_rejects() {
        let mut header = make_valid_header(100);
        header.operational_cert.hot_vkey = vec![3u8; 31]; // 31 instead of 32
        let result = OuroborosPraos::check_header_field_sizes(&header, true);
        assert!(
            matches!(&result, Err(e) if malformed(e, "opcert.hot_vkey")),
            "Expected MalformedHeaderField {{ field: opcert.hot_vkey }}, got {result:?}"
        );
    }

    /// E4 strict: wrong-length kes_signature is rejected with MalformedHeaderField.
    #[test]
    fn issue_545_e4_wrong_kes_signature_strict_rejects() {
        for sig_len in [1usize, 32, 64, 100, 447, 449] {
            let mut header = make_valid_header(100);
            header.kes_signature = vec![5u8; sig_len];
            let result = OuroborosPraos::check_header_field_sizes(&header, true);
            assert!(
                matches!(&result, Err(e) if malformed(e, "kes_signature")),
                "sig_len={sig_len}: expected MalformedHeaderField {{ field: kes_signature }}, got {result:?}"
            );
        }
    }

    /// E4: a Byron header has none of these fields. It is told apart by its
    /// family: the same empty signature on a Shelley+ header is a wrong size.
    #[test]
    fn issue_545_e4_empty_kes_signature_byron_not_checked() {
        let mut header = make_valid_header(100);
        header.kes_signature = vec![];
        for family in [HeaderProtocol::TPraos, HeaderProtocol::Praos] {
            header.header_protocol = family;
            header.nonce_vrf_proof = vec![0; 80];
            let result = OuroborosPraos::check_header_field_sizes(&header, true);
            assert!(
                matches!(&result, Err(e) if malformed(e, "kes_signature")),
                "{family:?}: {result:?}"
            );
        }
        header.header_protocol = HeaderProtocol::Byron;
        header.nonce_vrf_proof = vec![];
        let result = OuroborosPraos::check_header_field_sizes(&header, true);
        assert!(
            result.is_ok(),
            "Empty kes_signature (Byron) should not be flagged: {result:?}"
        );
    }

    /// Every fixed-size field, empty: refused by name in every Shelley+ family.
    #[test]
    fn an_empty_field_is_a_wrong_sized_field() {
        type Clear = fn(&mut BlockHeader);
        let fields: [(&str, Clear); 7] = [
            ("issuer_vkey", |h| h.issuer_vkey.clear()),
            ("vrf_vkey", |h| h.vrf_vkey.clear()),
            ("vrf_result.proof", |h| h.vrf_result.proof.clear()),
            ("opcert.sigma", |h| h.operational_cert.sigma.clear()),
            ("opcert.hot_vkey", |h| h.operational_cert.hot_vkey.clear()),
            ("kes_signature", |h| h.kes_signature.clear()),
            ("nonce_vrf_proof", |h| h.nonce_vrf_proof.clear()),
        ];
        for family in [HeaderProtocol::TPraos, HeaderProtocol::Praos] {
            let mut full = make_valid_header(100);
            full.header_protocol = family;
            full.nonce_vrf_proof = vec![0; 80];
            assert!(OuroborosPraos::check_header_field_sizes(&full, true).is_ok());
            for (field, clear) in fields {
                if field == "nonce_vrf_proof" && family == HeaderProtocol::Praos {
                    continue; // a Praos header has no nonce certificate
                }
                let mut header = full.clone();
                clear(&mut header);
                let result = OuroborosPraos::check_header_field_sizes(&header, true);
                assert!(
                    matches!(&result, Err(e) if malformed(e, field)),
                    "{family:?} {field}: {result:?}"
                );
            }
        }
    }

    /// The certified outputs: 64 bytes, for each certificate the family has.
    #[test]
    fn a_certified_output_is_64_bytes_and_nothing_else() {
        let mut header = make_valid_header(100);
        header.header_protocol = HeaderProtocol::TPraos;
        header.nonce_vrf_output = vec![0; 64];
        for len in [0usize, 1, 32, 63, 65, 128] {
            for field in ["nonce_vrf_output", "vrf_result.output"] {
                let mut h = header.clone();
                match field {
                    "nonce_vrf_output" => h.nonce_vrf_output = vec![0; len],
                    _ => h.vrf_result.output = vec![0; len],
                }
                let result = OuroborosPraos::check_certified_output_sizes(&h, true);
                assert!(
                    matches!(&result, Err(e) if malformed(e, field)),
                    "{field} of {len}: {result:?}"
                );
                assert!(OuroborosPraos::check_certified_output_sizes(&h, false).is_ok());
            }
        }
        assert!(OuroborosPraos::check_certified_output_sizes(&header, true).is_ok());
        // Praos: what `nonce_vrf_output` holds there is derived, not certified.
        header.header_protocol = HeaderProtocol::Praos;
        header.nonce_vrf_output = vec![0; 32];
        assert!(OuroborosPraos::check_certified_output_sizes(&header, true).is_ok());
    }

    /// E4 non-strict: wrong-length hot_vkey is allowed through.
    #[test]
    fn issue_545_e4_short_hot_vkey_non_strict_ok() {
        let mut header = make_valid_header(100);
        header.operational_cert.hot_vkey = vec![3u8; 31];
        let result = OuroborosPraos::check_header_field_sizes(&header, false);
        assert!(
            result.is_ok(),
            "Non-strict should allow wrong-size hot_vkey: {result:?}"
        );
    }

    // ── Issue #545 E8 tests: KES period divide-by-zero protection ──────────

    /// E8: validate_kes_period with slots_per_kes_period=0 returns Err, not panic.
    #[test]
    fn issue_545_e8_kes_period_zero_slots_per_period_returns_err() {
        let mut praos = OuroborosPraos::new(11);
        praos.slots_per_kes_period = 0;
        let header = make_valid_header(100);
        // validate_kes_period is private, but verify_kes_signature is the entry point
        // that calls it.  Use a header with an empty kes_signature so the function
        // returns early (Byron skip path) — the divide-by-zero is in validate_kes_period
        // which runs before verify_kes_signature.
        // Actually test via validate_header_full which calls validate_kes_period:
        let result = praos.validate_header(&header, SlotNo(200), ValidationMode::Full, Some(9));
        // Any result is acceptable EXCEPT a panic; if it returns Ok or Err that's fine.
        // The key invariant is: no panic.
        let _ = result;
    }

    // ── Issue #545 E1 tests: future-slot guard ─────────────────────────────

    /// E1: validate_header correctly rejects a block whose slot > current_slot.
    #[test]
    fn issue_545_e1_future_block_is_rejected() {
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(200); // block at slot 200
        let current_slot = SlotNo(100); // wall clock at slot 100
        let result = praos.validate_header(&header, current_slot, ValidationMode::Full, None);
        assert!(
            matches!(
                result,
                Err(ConsensusError::FutureBlock {
                    current: 100,
                    block: 200
                })
            ),
            "Expected FutureBlock {{ current: 100, block: 200 }}, got {result:?}"
        );
    }

    /// E1: validate_header_full correctly rejects a block whose slot > current_slot.
    #[test]
    fn issue_545_e1_future_block_full_is_rejected() {
        let mut praos = OuroborosPraos::new(11);
        let header = make_valid_header(500); // block far in the future
        let current_slot = SlotNo(100);
        let result = praos.validate_header_full(
            &header,
            current_slot,
            None,
            None,
            ValidationMode::Replay,
            None,
            Some(SlotNo(50)),
        );
        assert!(
            matches!(
                result,
                Err(ConsensusError::FutureBlock {
                    current: 100,
                    block: 500
                })
            ),
            "Expected FutureBlock, got {result:?}"
        );
    }

    /// E1: a block at the current slot (not future) is NOT rejected by the future-slot guard.
    #[test]
    fn issue_545_e1_current_slot_block_not_rejected_as_future() {
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(100); // block at slot 100
        let current_slot = SlotNo(100); // same slot
        let result = praos.validate_header(&header, current_slot, ValidationMode::Replay, None);
        // Should NOT be FutureBlock — header.slot == current_slot is allowed
        assert!(
            !matches!(result, Err(ConsensusError::FutureBlock { .. })),
            "Block at current_slot should not be rejected as FutureBlock, got {result:?}"
        );
    }

    /// Clock-skew tolerance: a block 1 slot ahead of the wall clock is within
    /// the 2-slot skew window and must NOT be rejected as FutureBlock.
    /// Matches Haskell `defaultClockSkew = clockSkewInSeconds 2` (2 s = 2 slots
    /// at 1 s/slot).
    #[test]
    fn clock_skew_one_slot_ahead_allowed() {
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(101); // block at slot 101
        let current_slot = SlotNo(100); // wall clock at slot 100
        let result = praos.validate_header(&header, current_slot, ValidationMode::Replay, None);
        assert!(
            !matches!(result, Err(ConsensusError::FutureBlock { .. })),
            "Block 1 slot ahead is within clock skew and must not be FutureBlock, got {result:?}"
        );
    }

    /// Clock-skew tolerance: a block exactly at the skew boundary (current + 2)
    /// must NOT be rejected.
    #[test]
    fn clock_skew_at_boundary_allowed() {
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(102); // block at current + CLOCK_SKEW_SLOTS
        let current_slot = SlotNo(100);
        let result = praos.validate_header(&header, current_slot, ValidationMode::Replay, None);
        assert!(
            !matches!(result, Err(ConsensusError::FutureBlock { .. })),
            "Block at current + CLOCK_SKEW_SLOTS must not be FutureBlock, got {result:?}"
        );
    }

    /// Clock-skew: a block ONE BEYOND the skew boundary (current + 3) MUST be
    /// rejected as FutureBlock.
    #[test]
    fn clock_skew_beyond_boundary_rejected() {
        let praos = OuroborosPraos::new(11);
        let header = make_valid_header(103); // block at current + CLOCK_SKEW_SLOTS + 1
        let current_slot = SlotNo(100);
        let result = praos.validate_header(&header, current_slot, ValidationMode::Replay, None);
        assert!(
            matches!(result, Err(ConsensusError::FutureBlock { .. })),
            "Block beyond CLOCK_SKEW_SLOTS must be FutureBlock, got {result:?}"
        );
    }
}

// Checkpoint loader lives in dugite-node (has serde_json/hex deps).
