use crate::era::Era;
use crate::hash::{BlockHeaderHash, Hash32};
use crate::time::{BlockNo, SlotNo};
use crate::transaction::Transaction;
use serde::{Deserialize, Serialize};

/// A point on the chain (for chain-sync protocol)
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Point {
    /// The genesis / origin point
    Origin,
    /// A specific block identified by slot and hash
    Specific(SlotNo, BlockHeaderHash),
}

impl Point {
    /// Whether this point denotes the ORIGIN of the chain.
    ///
    /// Origin has TWO representations in dugite, both legitimate and both in use:
    ///
    /// * `Point::Origin` — what the ledger and `LedgerSeq` use for the genesis anchor.
    /// * `Point::Specific(SlotNo(0), Hash32::ZERO)` — what the storage and chain-
    ///   selection layers produce, because `Hash32::ZERO` is dugite's canonical Origin
    ///   parent: the encoder maps it to CBOR `null`, i.e. Haskell's
    ///   `PrevHash = GenesisHash`.
    ///
    /// A real block at slot 0 carries a real header hash, never all-zero, so the
    /// sentinel is unambiguous.
    ///
    /// Comparing the two forms with `==` silently answers "different chain positions".
    /// That is what declined the genesis-rooted ledger rollback in #1057: chain
    /// selection asked to roll back to `Specific(0, ZERO)` while the anchor was
    /// `Origin`, so `find_rollback_n` fell through to its snapshot slow path, found no
    /// snapshot at or before genesis, and aborted — leaving the node on its dead fork
    /// with the storage layer already switched. Use this predicate for any comparison
    /// that can see a genesis point from more than one layer.
    pub fn denotes_origin(&self) -> bool {
        match self {
            Point::Origin => true,
            Point::Specific(slot, hash) => slot.0 == 0 && *hash == crate::hash::Hash32::ZERO,
        }
    }

    pub fn slot(&self) -> Option<SlotNo> {
        match self {
            Point::Origin => None,
            Point::Specific(slot, _) => Some(*slot),
        }
    }

    pub fn hash(&self) -> Option<&BlockHeaderHash> {
        match self {
            Point::Origin => None,
            Point::Specific(_, hash) => Some(hash),
        }
    }
}

impl std::fmt::Display for Point {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Point::Origin => write!(f, "origin"),
            Point::Specific(slot, hash) => write!(f, "{}@{}", slot, hash),
        }
    }
}

impl PartialOrd for Point {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Point {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Point::Origin, Point::Origin) => std::cmp::Ordering::Equal,
            (Point::Origin, _) => std::cmp::Ordering::Less,
            (_, Point::Origin) => std::cmp::Ordering::Greater,
            (Point::Specific(s1, _), Point::Specific(s2, _)) => s1.cmp(s2),
        }
    }
}

/// The header decoder family a [`BlockHeader`] was decoded with, fixed by the block's era (its
/// HFC era index), never by the header's contents.
///
/// Haskell decodes a Shelley-to-Alonzo header as the TPraos `BHeader` (15-field `BHBody`) and a
/// Babbage-onward header as the Praos `Header` (10-field `HeaderBody`; 12 fields in Dijkstra); the era picks the type,
/// so a header's field values cannot move it from one family to the other. dugite records the
/// family here at decode for the same reason: the KES message
/// (`dugite_serialization::encode_header_body_for_kes`) and the consensus protocol
/// ([`BlockHeader::is_tpraos`]) follow it, so no wire-controlled field picks either.
///
/// There is deliberately NO `Default`: a header whose family was never recorded must not be
/// read back as Praos, because the family picks the VRF seed, the nonce and the KES message, so
/// a TPraos header silently decoded as Praos would verify (or fail) against the wrong inputs.
/// Every constructor states its family, and a serialized header without the field is a decode
/// error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HeaderProtocol {
    /// A Byron (OBFT) header: no VRF and no KES signature.
    Byron,
    /// A TPraos header (Shelley, Allegra, Mary, Alonzo): leader and nonce VRF certificates.
    TPraos,
    /// A Praos header (Babbage onward): a single VRF certificate.
    Praos,
}

/// Block header (Shelley+ era)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockHeader {
    pub header_hash: BlockHeaderHash,
    pub prev_hash: BlockHeaderHash,
    pub issuer_vkey: Vec<u8>,
    pub vrf_vkey: Vec<u8>,
    pub vrf_result: VrfOutput,
    pub block_number: BlockNo,
    pub slot: SlotNo,
    pub epoch_nonce: Hash32,
    pub body_size: u64,
    pub body_hash: Hash32,
    pub operational_cert: OperationalCert,
    pub protocol_version: ProtocolVersion,
    /// KES signature over the header body (448 bytes for Sum6Kes)
    #[serde(default)]
    pub kes_signature: Vec<u8>,
    /// Pre-computed nonce VRF contribution (eta) for the nonce state machine.
    ///
    /// This is the era-specific, single-step-hashed nonce value fed into
    /// `evolving_nonce = blake2b_256(evolving_nonce || nonce_vrf_output)`:
    ///
    /// - Shelley / Allegra / Mary / Alonzo (TPraos, proto < 7):
    ///   `nonce_vrf_output = blake2b_256(nonce_vrf_cert.output)`
    ///   Uses the *nonce* VRF certificate (separate from the leader certificate),
    ///   hashed once without prefix.  This matches Haskell's `vrfNonceValue`
    ///   in the TPraos era where `hashRaw id (certifiedOutput vrf)`.
    ///
    /// - Babbage / Conway (Praos, proto >= 7):
    ///   `nonce_vrf_output = blake2b_256("N" || vrf_result.output)`
    ///   The single `vrf_result` field replaces both nonce_vrf and leader_vrf.
    ///   The nonce contribution is derived with the "N" tag.  Matches the legacy decoder's
    ///   `HeaderBody::nonce_vrf_output()` and Haskell's `vrfNonceValue` in Praos.
    ///
    /// Empty for Byron blocks (OBFT — no VRF).
    #[serde(default)]
    pub nonce_vrf_output: Vec<u8>,
    /// TPraos nonce VRF proof (80 bytes for Shelley–Alonzo, empty for Praos/Byron).
    ///
    /// In TPraos (proto < 7), the header contains separate leader_vrf and nonce_vrf
    /// certificates. This field preserves the nonce VRF proof so consensus can
    /// cryptographically verify it. For Praos (proto >= 7) there is only one VRF
    /// certificate, so this field is empty.
    #[serde(default)]
    pub nonce_vrf_proof: Vec<u8>,

    /// What a Dijkstra header carries and no earlier one does. `Some` exactly for a header
    /// decoded as era 8, which is also what makes its KES message the original header body
    /// bytes rather than a re-encoding.
    ///
    /// The header's software tag (`BlockHeaderVersionInfo`, cardano-ledger-core
    /// `Block.hs:165-192`) is in `protocol_version.minor`.
    #[serde(default)]
    pub leios: Option<Box<LeiosHeaderFields>>,

    /// The decoder family this header was decoded with; see [`HeaderProtocol`].
    pub header_protocol: HeaderProtocol,
}

impl BlockHeader {
    /// Whether this header uses the **TPraos** consensus protocol (Shelley
    /// through Alonzo) as opposed to **Praos** (Babbage onward).
    ///
    /// The consensus protocol is a function of the block's ERA, recorded at
    /// decode in [`BlockHeader::header_protocol`], **not** of its
    /// `protocol_version` or of any field's contents. Haskell picks the header
    /// type (TPraos `BHeader` or Praos `Header`) from the era, so dugite does
    /// too.
    ///
    /// This matters at the Vasil hard-fork transition: on a from-genesis sync
    /// the `protocol_version` bumps to 7 *mid-epoch* while blocks are still
    /// Alonzo-era TPraos headers (15-field body, separate nonce VRF). Gating
    /// VRF-seed construction / leader checks on `protocol_version >= 7` would
    /// mis-verify those transition blocks (a Praos seed applied to a TPraos
    /// header) and wedge the node.
    ///
    /// It also must not follow a field length: a wire-controlled empty nonce
    /// VRF proof once made a 15-field TPraos header classify as Praos. The
    /// decoders now refuse a nonce proof that is not 80 bytes, and this no
    /// longer reads it.
    ///
    /// Byron headers answer `true`, unchanged from before the family was
    /// recorded (the Byron decoders set protocol major 1, which the old
    /// `major < 7` clause classified as TPraos).
    pub fn is_tpraos(&self) -> bool {
        self.header_protocol != HeaderProtocol::Praos
    }
}

/// The fields and the original bytes of a Dijkstra header body
/// (`Cardano.Protocol.Leios.BlockHeader`, cardano-node 12.0.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeiosHeaderFields {
    /// The header body exactly as received. The KES signature is made over these bytes, and
    /// the header hash is `blake2b_256(body_cbor || kes_signature)`. Never empty in a decoded
    /// header; an encoder writes the fields if it is.
    pub body_cbor: Vec<u8>,
    /// `hbContainsLeiosCert`: whether the header says that the block body has a Leios
    /// certificate.
    pub contains_leios_cert: bool,
    /// `hbEbAnnouncement`: the endorser block this block announces.
    pub eb_announcement: Option<EbReferencesAnnouncement>,
}

/// The hash and size of the reference list of an announced endorser block
/// (`EbReferencesAnnouncement`, cardano-ledger-core `Block.hs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EbReferencesAnnouncement {
    pub hash: Hash32,
    pub size: u32,
}

/// The certificates of a Dijkstra block body (`DijkstraBlockBodyRaw`). They are kept as
/// decoded and not judged here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DijkstraBlockCerts {
    pub leios: Option<LeiosCert>,
    /// `PerasCert`: a byte string of any length.
    pub peras: Option<Vec<u8>>,
}

/// A Leios certificate: who signed, and the aggregated signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeiosCert {
    /// The bit field of the signers, at most 8192 bytes.
    pub signers: Vec<u8>,
    /// A compressed BLS12-381 G1 point (48 bytes) that is on the curve. That it is in the
    /// subgroup is for the verification to check.
    pub signature: Vec<u8>,
}

/// VRF output
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VrfOutput {
    pub output: Vec<u8>,
    pub proof: Vec<u8>,
}

/// Operational certificate for block production
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationalCert {
    pub hot_vkey: Vec<u8>,
    pub sequence_number: u64,
    pub kes_period: u64,
    pub sigma: Vec<u8>,
}

/// Protocol version (major.minor)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u64,
    pub minor: u64,
}

impl ProtocolVersion {
    pub fn era(&self) -> Era {
        match self.major {
            0 | 1 => Era::Byron,
            2 => Era::Shelley,
            3 => Era::Allegra,
            4 => Era::Mary,
            5 | 6 => Era::Alonzo,
            7 | 8 => Era::Babbage,
            9..=11 => Era::Conway,
            _ => Era::Dijkstra, // 12+ = Dijkstra (preview testnet activated 2026-05-07)
        }
    }
}

/// A complete block with header and body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub header: BlockHeader,
    pub transactions: Vec<Transaction>,
    pub era: Era,
    pub raw_cbor: Option<Vec<u8>>,
    /// Byron-only auxiliary block data: the header's version-endorsement
    /// fields plus the block body's delegation and update payloads (issue
    /// #1084). `None` for every non-Byron block AND for a Byron EBB (an EBB
    /// has no body — no `dlgPayload`/`updPayload` to carry). `Some` for a
    /// Byron MAIN block.
    ///
    /// `Box`ed per the existing `Box<Block>` size discipline noted in
    /// CLAUDE.md: the common case (every non-Byron block, every EBB) pays
    /// only one `Option` niche.
    #[serde(default)]
    pub byron: Option<Box<ByronBlockAux>>,
    /// The certificates in a Dijkstra block body. `Some` exactly for a block of that era.
    #[serde(default)]
    pub dijkstra: Option<Box<DijkstraBlockCerts>>,
}

/// Byron header/body fields needed for the era's update-proposal and
/// delegation-certificate state machine (issue #1084).
///
/// Populated only for a Byron MAIN block (see [`Block::byron`]). Grounded in
/// `cddl-spec/byron.cddl` (`cardano-ledger-byron` 1.2.0.0) — see
/// `docs/superpowers/specs/2026-08-20-byron-delegation-update-state-design.md`
/// §2.6 for the exact wire shapes this mirrors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByronBlockAux {
    /// Header extra-data field 0 (`blockVersion` / `bver`) — the protocol
    /// version this block's ISSUER endorses (`(major, minor, alt)`). Every
    /// Byron main block registers an endorsement of this version, keyed by
    /// the issuer key below.
    pub protocol_version: (u16, u16, u8),
    /// Header consensus-data field 1 (`issuer_pubkey`) — the 64-byte extended
    /// verification key of the GENESIS key doing the delegating (the block's
    /// header carries this directly). NOT the key that keys the per-block
    /// update endorsement — see [`Self::delegate_pubkey`] for that, and its
    /// doc for why the two differ. NOT copied into `BlockHeader.issuer_vkey`
    /// (that field feeds the Shelley `bprev` overlay-schedule read at the era
    /// seam and must stay empty for Byron — see the design doc §3.1).
    pub issuer_pubkey: Vec<u8>,
    /// `block_sig`'s embedded delegation certificate's DELEGATE key
    /// (`Delegation.delegateVK cert`, `Header.hs:648-650`) — this is
    /// upstream's `headerIssuer`/`blockIssuer`
    /// (`headerIssuer h = case headerSignature h of ABlockSignature cert _ ->
    /// Delegation.delegateVK cert`, `Header.hs:274-276`), the key
    /// `apply_update_payload` hashes to register this block's per-block
    /// update endorsement (`updateEndorsement = Endorsement
    /// (blockProtocolVersion b) (hashKey $ blockIssuer b)`,
    /// `Block/Validation.hs`). Deliberately a SEPARATE field from
    /// [`Self::issuer_pubkey`] rather than a replacement for it: the two
    /// coincide whenever the genesis key endorsing this block has not
    /// delegated away (true of every genesis key that has never delegated),
    /// but diverge the moment it has — every one of mainnet's 7 genesis keys
    /// delegates away at slot 0 (`config/mainnet/byron-genesis.json`'s
    /// `heavyDelegation`), so on mainnet `issuer_pubkey` is never the correct
    /// endorsement key past slot 0.
    pub delegate_pubkey: Vec<u8>,
    /// `block_sig`'s embedded `[2, [dlg_cert, signature]]` signature bytes —
    /// the block's OWN Ed25519 signature (raw `XSignature`, 64 bytes),
    /// verified with [`Self::delegate_pubkey`] as the key
    /// (issue #1092, design doc §2.1/§2.5). Previously discarded at decode
    /// time.
    pub block_signature: Vec<u8>,
    /// The exact bytes `Cardano.Chain.Block.Header::recoverSignedBytes`
    /// signs, MINUS the leading `SignBlock` tag (issue #1092, design doc
    /// §2.2): `0x85 ‖ raw(prev_hash) ‖ raw(body_proof) ‖ raw(slot_id) ‖
    /// raw(difficulty) ‖ raw(extra_data)` — header fields 1 and 2,
    /// consensus-data elements 0 and 2 (issuer_pubkey and block_sig are
    /// EXCLUDED), and the whole extra-data array. `0x85` is a hardcoded
    /// synthetic array(5) header, an "implementation artifact" upstream's
    /// own comment names explicitly — not the real header's array(5) byte,
    /// which is never part of the signed message.
    pub block_signed_bytes: Vec<u8>,
    /// `dlgPayload` — heavyweight delegation certificates carried by this
    /// block, in wire order.
    pub dlg_certs: Vec<ByronDlgCert>,
    /// `updPayload`'s optional `upprop` element — at most one update
    /// proposal per block.
    pub upd_proposal: Option<ByronUpdProposal>,
    /// `updPayload`'s `votes` element — zero or more votes confirming a
    /// previously-registered proposal.
    pub upd_votes: Vec<ByronUpdVote>,
    /// The body proof the block HEADER claims (header field 2), or `None`
    /// when that field is not a well-formed `Proof` (`[[count, root, wits],
    /// ssc, dlgHash, updHash]` with 32-byte hashes). Compared against
    /// [`Self::recovered_body_proof`] by the ledger in `ValidateAll` mode
    /// (`validateHeaderMatchesBody`); `None` is a mismatch there, never a
    /// panic or a decode failure, so replay is unaffected.
    pub claimed_body_proof: Option<ByronBodyProof>,
    /// The body proof RECOMPUTED from this block's own body bytes
    /// (`Cardano.Chain.Block.Proof::recoverProof`), always computed at decode
    /// time from the exact wire spans.
    pub recovered_body_proof: ByronBodyProof,
}

/// The parts of a Byron block-body proof that Haskell's
/// `validateHeaderMatchesBody` compares (`Cardano.Chain.Block.Validation`).
///
/// The `ssc` element of the proof is NOT represented: upstream's
/// `proofSsc = SscProof` is a constant and the comparison never reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByronBodyProof {
    /// `txpNumber` — the number of transactions in the tx payload.
    pub tx_count: u64,
    /// `txpRoot` — Merkle root over the transactions' raw bytes.
    pub tx_root: Hash32,
    /// `txpWitnessesHash` — hash of `0x9f ‖ raw witnesses ‖ 0xff`.
    pub witnesses_hash: Hash32,
    /// `proofDelegation` — hash of the raw `dlgPayload` span.
    pub dlg_hash: Hash32,
    /// `proofUpdate` — hash of the raw `updPayload` span.
    pub upd_hash: Hash32,
}

/// One `dlg` element of a Byron block's `dlgPayload`
/// (`Cardano.Chain.Delegation.Certificate`).
///
/// `signature` is verified against `issuer_vk` and [`Self::epoch_raw`] via
/// `dugite-ledger::eras::byron::schedule_delegation_cert`'s fifth check
/// (`Certificate.hs::isValid`; issue #1092,
/// `docs/superpowers/specs/2026-08-21-byron-signature-verification-design.md`
/// §3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByronDlgCert {
    /// `omega` — the certificate's target epoch.
    pub epoch: u64,
    /// The delegator's 64-byte extended verification key (a genesis key).
    pub issuer_vk: Vec<u8>,
    /// The delegate's 64-byte extended verification key.
    pub delegate_vk: Vec<u8>,
    /// Raw certificate signature bytes.
    pub signature: Vec<u8>,
    /// The raw CBOR wire bytes of the `epoch` element above (header +
    /// payload), as actually received — NOT a re-encoding of [`Self::epoch`]
    /// (issue #1092, design doc §3.2). `Certificate.hs::isValid` signs the
    /// epoch's own `serialize'`d annotation, and Byron CBOR decoding accepts
    /// non-canonical uints, so an on-chain certificate can be signed over a
    /// non-canonical epoch encoding that a fresh re-encode of [`Self::epoch`]
    /// would not reproduce.
    pub epoch_raw: Vec<u8>,
}

/// A Byron protocol-parameter update PROPOSAL (`upprop`), the optional first
/// element of `updPayload`.
///
/// `up_id` is `blake2b_256` over this proposal's own raw CBOR span
/// (`Cardano.Chain.Update.Proposal::recoverUpId = hashDecoded`) — captured at
/// decode time via the same `KeepRaw` discipline the tx decoder uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByronUpdProposal {
    pub up_id: Hash32,
    /// The byte length of this proposal's raw CBOR span (the same span
    /// `up_id` hashes). Needed for `canUpdate`'s `proposalSize <=
    /// ppMaxProposalSize` check — not listed in the design doc's §3.1
    /// sketch, but required by its own §2.4 registration rule.
    pub encoded_len: u64,
    /// `bver` — the protocol version this proposal (if adopted) would set.
    pub protocol_version: (u16, u16, u8),
    /// `bvermod` — the sparse protocol-PARAMETER changes this proposal
    /// carries, overlaid on the currently-adopted parameters.
    pub params_update: ByronParamsUpdate,
    /// `softwareVersion` — `(application name, version number)`.
    pub software_version: (String, u32),
    /// The keys of `data`, the proposal's `metadata :: Map SystemTag _`
    /// (`Update/Proposal.hs`): the system tags `registerSoftwareUpdate`
    /// checks one by one (`checkSystemTag`). The values are not used by any
    /// rule.
    pub software_metadata_tags: Vec<String>,
    /// `from` — the proposer's 64-byte extended verification key.
    ///
    /// Not listed in the design doc's §3.1 struct sketch, but required by
    /// its own §2.4 registration rule (`registerProposal` rejects a
    /// proposal whose `from` key does not resolve to a genesis key via the
    /// delegation map) — captured so that check is implementable.
    pub proposer_vk: Vec<u8>,
    /// The raw CBOR wire bytes of wire elements 0-4 (`bver`, `bvermod`,
    /// `softwareVersion`, `data`, `attributes`), WITHOUT any enclosing array
    /// header — `Update.Proposal::recoverProposalSignedBytes`'s body
    /// annotation, distinct from the whole-proposal span [`Self::up_id`]
    /// hashes (the REAL wire array(7) header over elements 0-6). Issue
    /// #1092, design doc §4.1: the signed message prepends a SYNTHETIC
    /// `0x85` (a bare array(5) CBOR header byte, an "implementation
    /// artifact" per upstream's own comment — this span never carried one on
    /// the wire) to this span.
    pub body_span: Vec<u8>,
    /// Raw proposal signature bytes (issue #1092, design doc §4.1).
    /// Previously discarded at decode time.
    pub signature: Vec<u8>,
}

/// `bvermod` — Byron's sparse protocol-parameter update record. Every field
/// is optional on the wire (CBOR `[? x]`, a 0- or 1-element array).
///
/// `tx_fee_policy` is captured as an opaque raw CBOR span rather than parsed:
/// no field of `cddl-spec/byron.cddl` expands `txfeepol` in the design doc,
/// and no real network (mainnet/preprod/preview) has ever exercised a
/// non-empty value here — dugite's own genesis-derived fee policy matches the
/// oracle 43/43 across every measured Byron epoch. A proposal that DOES carry
/// one is therefore an input this implementation cannot honour; the
/// registration/apply path hard-errors on it (crash rather than silently
/// apply the wrong fee policy) instead of guessing at the wire shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByronParamsUpdate {
    pub script_version: Option<u16>,
    pub slot_duration: Option<u64>,
    pub max_block_size: Option<u64>,
    pub max_header_size: Option<u64>,
    pub max_tx_size: Option<u64>,
    pub max_proposal_size: Option<u64>,
    pub mpc_thd: Option<u64>,
    pub heavy_del_thd: Option<u64>,
    pub update_vote_thd: Option<u64>,
    pub update_proposal_thd: Option<u64>,
    pub update_implicit: Option<u64>,
    pub soft_fork_rule: Option<(u64, u64, u64)>,
    /// See the struct doc — captured raw, never applied.
    pub tx_fee_policy: Option<Vec<u8>>,
    pub unlock_stake_epoch: Option<u64>,
}

impl ByronParamsUpdate {
    /// Whether this update touches ANY field. An all-`None` record is a
    /// "null update" candidate — see `Registration.hs`'s `isNullUpdate`
    /// check reproduced in `dugite-ledger::eras::byron`.
    pub fn is_empty(&self) -> bool {
        self == &ByronParamsUpdate::default()
    }
}

/// One `upvote` element of a Byron block's `updPayload`.
///
/// The wire `vote: bool` is decoded and discarded, matching upstream: the
/// pinned decoder does `void $ decCBOR @Bool` (negative voting does not
/// exist in Byron — see the design doc §2.6), so there is no field for it
/// here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByronUpdVote {
    /// The voter's 64-byte extended verification key.
    pub voter_vk: Vec<u8>,
    /// The `UpId` of the proposal this vote confirms.
    pub proposal_id: Hash32,
    /// Raw signature bytes.
    pub signature: Vec<u8>,
    /// The raw CBOR wire bytes of the `proposalId` element above (header +
    /// 32-byte payload), as actually received — NOT a re-encoding of
    /// [`Self::proposal_id`] (issue #1092, design doc §4.2).
    /// `Vote.hs::recoverSignedBytes` signs `Binary.annotation $ aProposalId
    /// v`, the element's own wire annotation; a non-canonical bstr header
    /// (cborg accepts long-form headers) would not round-trip through a
    /// fresh re-encode of the decoded `Hash32`.
    pub proposal_id_raw: Vec<u8>,
}

/// The block number the next block must carry: the block-number rule of
/// Haskell's `validateEnvelope`.
///
/// Quoted from ouroboros-consensus `release-ouroboros-consensus-5.4.0.1` (the version
/// cardano-node 11.2.x pins). `HeaderValidation.hs`:
///
/// ```haskell
/// validateEnvelope cfg ledgerView oldTip hdr = do
///   unless (actualBlockNo == expectedBlockNo) $
///     throwError $ UnexpectedBlockNo expectedBlockNo actualBlockNo
///   ...
///   expectedBlockNo =
///     case oldTip of
///       Origin -> expectedFirstBlockNo p
///       NotOrigin tip ->
///         expectedNextBlockNo p (annTipInfo tip) (getTipInfo hdr) (annTipBlockNo tip)
/// ```
///
/// `expectedFirstBlockNo` is `BlockNo 0` and the default `expectedNextBlockNo`
/// is `succ`. Byron overrides the latter because an epoch boundary block
/// shares its block number with its predecessor
/// (`Ouroboros.Consensus.Byron.Ledger.HeaderValidation`):
///
/// ```haskell
/// expectedNextBlockNo _ (TipInfoIsEBB _ prevIsEBB) (TipInfoIsEBB _ curIsEBB) b =
///   case (prevIsEBB, curIsEBB) of
///     (IsNotEBB, IsEBB) -> b
///     _otherwise -> succ b
/// ```
///
/// The hard-fork combinator delegates to the era's rule when the old tip and
/// the new block are in the same era and answers `succ b` otherwise
/// (`HardFork/Combinator/Block.hs`, `Left _mismatch -> succ b`), so the first
/// block of a new era is its predecessor's number plus one.
///
/// `tip` is the block number of the chain tip, `None` for `Origin`.
/// `tip_is_byron_ebb` / `new_is_byron_ebb` say whether the tip and the NEW block are
/// Byron EBBs (a non-Byron tip is "not an EBB"). Only an EBB that follows a
/// non-EBB repeats the number; an EBB after an EBB, like everything else, is
/// `succ`. Callers that cannot tell whether the tip is an EBB pass `true` when the new block
/// is an EBB and the tip is in another era (the era mismatch is `succ`).
///
/// `None` only when the tip is `u64::MAX` and no successor exists.
pub fn expected_next_block_no(
    tip: Option<BlockNo>,
    tip_is_byron_ebb: bool,
    new_is_byron_ebb: bool,
) -> Option<BlockNo> {
    match tip {
        None => Some(BlockNo(0)),
        Some(t) if new_is_byron_ebb && !tip_is_byron_ebb => Some(t),
        Some(t) => t.0.checked_add(1).map(BlockNo),
    }
}

impl Block {
    pub fn hash(&self) -> &BlockHeaderHash {
        &self.header.header_hash
    }

    pub fn slot(&self) -> SlotNo {
        self.header.slot
    }

    pub fn block_number(&self) -> BlockNo {
        self.header.block_number
    }

    pub fn prev_hash(&self) -> &BlockHeaderHash {
        &self.header.prev_hash
    }

    /// Whether this is a Byron epoch boundary block (EBB).
    ///
    /// The Byron decoders give a MAIN block its [`ByronBlockAux`] and an EBB
    /// none (an EBB has no body), so a Byron-era block without it is an EBB.
    /// Haskell reads the same fact from the header (`byronHeaderIsEBB`).
    pub fn is_byron_ebb(&self) -> bool {
        self.era == Era::Byron && self.byron.is_none()
    }

    pub fn tx_count(&self) -> usize {
        self.transactions.len()
    }

    pub fn point(&self) -> Point {
        Point::Specific(self.header.slot, self.header.header_hash)
    }

    pub fn tip(&self) -> Tip {
        Tip {
            point: self.point(),
            block_number: self.header.block_number,
        }
    }

    /// Per-transaction CBOR-body byte ranges within [`Block::raw_cbor`] —
    /// issue #672 M0.4.
    ///
    /// For each transaction `tx` in [`Block::transactions`], returns the
    /// `Range<usize>` such that `block.raw_cbor[range]` is byte-equal to
    /// `tx.raw_body_cbor`. This is the prerequisite for the forthcoming
    /// UTxO RPC mapper that wants to populate utxorpc `Tx.native_bytes`
    /// without re-encoding.
    ///
    /// # Behaviour
    ///
    /// - Returns `None` if [`Block::raw_cbor`] is `None` or if any
    ///   transaction lacks `raw_body_cbor`.
    /// - Returns `None` if any transaction body cannot be located within
    ///   the block CBOR (which indicates upstream decoder drift — the
    ///   invariant `tx.raw_body_cbor` ⊆ `block.raw_cbor` is expected).
    /// - Uses a left-to-right moving cursor so that two transactions with
    ///   identical body bytes (a body-hash collision — practically
    ///   impossible) would map to distinct ranges.
    ///
    /// # Implementation
    ///
    /// Substring search via [`slice::windows`]. Cardano blocks are bounded
    /// (~72 KB on mainnet) so the O(n·m) cost is acceptable; per-call
    /// runtime stays well under one millisecond. A future decoder-side
    /// capture path (Path B in the M0 design) can replace this if
    /// profiling shows the search is hot for RPC consumers.
    ///
    /// # Note on full-tx ranges
    ///
    /// Cardano blocks store transactions in parallel arrays
    /// (`transaction_bodies`, `transaction_witness_sets`,
    /// `auxiliary_data_set`, `invalid_transactions`) rather than as a
    /// single contiguous per-tx CBOR. Therefore only the BODY range is
    /// recoverable from `block.raw_cbor`. Consumers wanting the wire-
    /// format whole-tx CBOR (`[body, witness_set, valid?, aux?]`) must
    /// re-assemble from `tx.raw_body_cbor` / `tx.raw_witness_cbor` /
    /// `tx.is_valid` / `tx.auxiliary_data` — that re-assembly lives in
    /// `dugite-rpc::map::tx`, not here.
    pub fn tx_byte_ranges(&self) -> Option<Vec<std::ops::Range<usize>>> {
        let block_cbor: &[u8] = self.raw_cbor.as_deref()?;
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::with_capacity(self.transactions.len());
        let mut cursor: usize = 0;

        for tx in &self.transactions {
            let body_cbor: &[u8] = tx.raw_body_cbor.as_deref()?;
            if body_cbor.is_empty() {
                // An empty body is malformed but we report a degenerate
                // zero-length range at the cursor rather than failing the
                // whole call — protects RPC consumers from a single bad tx.
                ranges.push(cursor..cursor);
                continue;
            }
            let haystack = block_cbor.get(cursor..)?;
            let offset = haystack
                .windows(body_cbor.len())
                .position(|w| w == body_cbor)?;
            let start = cursor + offset;
            let end = start + body_cbor.len();
            ranges.push(start..end);
            cursor = end;
        }

        Some(ranges)
    }
}

/// Chain tip information
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tip {
    pub point: Point,
    pub block_number: BlockNo,
}

impl Tip {
    pub fn origin() -> Self {
        Tip {
            point: Point::Origin,
            block_number: BlockNo(0),
        }
    }
}

impl std::fmt::Display for Tip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (block {})", self.point, self.block_number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Hash;
    use crate::time::{BlockNo, SlotNo};

    fn test_block_hash() -> BlockHeaderHash {
        Hash::from_bytes([0xab; 32])
    }

    fn test_block_hash_2() -> BlockHeaderHash {
        Hash::from_bytes([0xcd; 32])
    }

    /// Helper: build a minimal BlockHeader for testing Block accessors.
    fn test_header(slot: u64, block_number: u64) -> BlockHeader {
        BlockHeader {
            header_hash: test_block_hash(),
            prev_hash: test_block_hash_2(),
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            block_number: BlockNo(block_number),
            slot: SlotNo(slot),
            epoch_nonce: Hash::from_bytes([0; 32]),
            body_size: 0,
            body_hash: Hash::from_bytes([0; 32]),
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion { major: 9, minor: 0 },
            kes_signature: vec![],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: HeaderProtocol::Praos,
            leios: None,
        }
    }

    /// The family picks the VRF seed, the nonce and the KES message, so a
    /// header serialized without it must not be read back as Praos: the field
    /// is required, and a TPraos header keeps its family across a round trip.
    #[test]
    fn a_header_without_its_protocol_family_does_not_decode() {
        let mut header = test_header(10, 5);
        header.header_protocol = HeaderProtocol::TPraos;

        let mut json = serde_json::to_value(&header).expect("serialize");
        let back: BlockHeader = serde_json::from_value(json.clone()).expect("round trip");
        assert_eq!(back.header_protocol, HeaderProtocol::TPraos);
        assert_eq!(
            bincode::deserialize::<BlockHeader>(&bincode::serialize(&header).unwrap())
                .unwrap()
                .header_protocol,
            HeaderProtocol::TPraos
        );

        json.as_object_mut()
            .unwrap()
            .remove("header_protocol")
            .expect("the field is serialized");
        let err = serde_json::from_value::<BlockHeader>(json)
            .expect_err("a missing family must be a decode error, not Praos");
        assert!(err.to_string().contains("header_protocol"), "{err}");
    }

    fn test_block(slot: u64, block_number: u64, num_txs: usize) -> Block {
        Block {
            header: test_header(slot, block_number),
            transactions: (0..num_txs)
                .map(|_| Transaction::empty_with_hash(Hash::from_bytes([0; 32])))
                .collect(),
            era: Era::Conway,
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        }
    }

    // ========== Point ==========

    #[test]
    fn test_point_origin_slot_is_none() {
        assert_eq!(Point::Origin.slot(), None);
    }

    #[test]
    fn test_point_origin_hash_is_none() {
        assert_eq!(Point::Origin.hash(), None);
    }

    #[test]
    fn test_point_specific_slot() {
        let p = Point::Specific(SlotNo(42), test_block_hash());
        assert_eq!(p.slot(), Some(SlotNo(42)));
    }

    #[test]
    fn test_point_specific_hash() {
        let h = test_block_hash();
        let p = Point::Specific(SlotNo(0), h);
        assert_eq!(p.hash(), Some(&test_block_hash()));
    }

    #[test]
    fn test_point_display_origin() {
        assert_eq!(Point::Origin.to_string(), "origin");
    }

    #[test]
    fn test_point_display_specific() {
        let p = Point::Specific(SlotNo(100), test_block_hash());
        let s = p.to_string();
        // SlotNo displays as "slot:100"
        assert!(s.starts_with("slot:100@"));
        assert!(s.contains("abababab"));
    }

    #[test]
    fn test_point_ord_origin_less_than_specific() {
        let specific = Point::Specific(SlotNo(0), test_block_hash());
        assert!(Point::Origin < specific);
    }

    #[test]
    fn test_point_ord_origin_equal_origin() {
        assert_eq!(Point::Origin.cmp(&Point::Origin), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_point_ord_specific_greater_than_origin() {
        let specific = Point::Specific(SlotNo(0), test_block_hash());
        assert!(specific > Point::Origin);
    }

    #[test]
    fn test_point_ord_specific_by_slot() {
        let p1 = Point::Specific(SlotNo(10), test_block_hash());
        let p2 = Point::Specific(SlotNo(20), test_block_hash_2());
        assert!(p1 < p2);
    }

    #[test]
    fn test_point_ord_same_slot_is_equal() {
        // Ord compares by slot only, ignoring hash
        let p1 = Point::Specific(SlotNo(10), test_block_hash());
        let p2 = Point::Specific(SlotNo(10), test_block_hash_2());
        assert_eq!(p1.cmp(&p2), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_point_serde_roundtrip_origin() {
        let p = Point::Origin;
        let json = serde_json::to_string(&p).unwrap();
        let p2: Point = serde_json::from_str(&json).unwrap();
        assert_eq!(p, p2);
    }

    #[test]
    fn test_point_serde_roundtrip_specific() {
        let p = Point::Specific(SlotNo(999), test_block_hash());
        let json = serde_json::to_string(&p).unwrap();
        let p2: Point = serde_json::from_str(&json).unwrap();
        assert_eq!(p, p2);
    }

    // ========== ProtocolVersion::era() ==========

    #[test]
    fn test_protocol_version_era_byron() {
        assert_eq!(ProtocolVersion { major: 0, minor: 0 }.era(), Era::Byron);
        assert_eq!(ProtocolVersion { major: 1, minor: 0 }.era(), Era::Byron);
    }

    #[test]
    fn test_protocol_version_era_shelley() {
        assert_eq!(ProtocolVersion { major: 2, minor: 0 }.era(), Era::Shelley);
    }

    #[test]
    fn test_protocol_version_era_allegra() {
        assert_eq!(ProtocolVersion { major: 3, minor: 0 }.era(), Era::Allegra);
    }

    #[test]
    fn test_protocol_version_era_mary() {
        assert_eq!(ProtocolVersion { major: 4, minor: 0 }.era(), Era::Mary);
    }

    #[test]
    fn test_protocol_version_era_alonzo() {
        assert_eq!(ProtocolVersion { major: 5, minor: 0 }.era(), Era::Alonzo);
        assert_eq!(ProtocolVersion { major: 6, minor: 0 }.era(), Era::Alonzo);
    }

    #[test]
    fn test_protocol_version_era_babbage() {
        assert_eq!(ProtocolVersion { major: 7, minor: 0 }.era(), Era::Babbage);
        assert_eq!(ProtocolVersion { major: 8, minor: 0 }.era(), Era::Babbage);
    }

    #[test]
    fn test_protocol_version_era_conway() {
        assert_eq!(ProtocolVersion { major: 9, minor: 0 }.era(), Era::Conway);
        assert_eq!(
            ProtocolVersion {
                major: 10,
                minor: 0
            }
            .era(),
            Era::Conway
        );
        assert_eq!(
            ProtocolVersion {
                major: 11,
                minor: 0
            }
            .era(),
            Era::Conway
        );
    }

    #[test]
    fn test_protocol_version_era_dijkstra() {
        assert_eq!(
            ProtocolVersion {
                major: 12,
                minor: 0
            }
            .era(),
            Era::Dijkstra
        );
        assert_eq!(
            ProtocolVersion {
                major: 100,
                minor: 0
            }
            .era(),
            Era::Dijkstra
        );
    }

    // ========== Block accessors ==========

    #[test]
    fn test_block_hash_accessor() {
        let block = test_block(100, 5, 0);
        assert_eq!(block.hash(), &test_block_hash());
    }

    #[test]
    fn test_block_slot() {
        let block = test_block(42, 5, 0);
        assert_eq!(block.slot(), SlotNo(42));
    }

    #[test]
    fn test_block_number() {
        let block = test_block(0, 99, 0);
        assert_eq!(block.block_number(), BlockNo(99));
    }

    #[test]
    fn test_block_prev_hash() {
        let block = test_block(0, 0, 0);
        assert_eq!(block.prev_hash(), &test_block_hash_2());
    }

    #[test]
    fn test_block_tx_count() {
        assert_eq!(test_block(0, 0, 0).tx_count(), 0);
        assert_eq!(test_block(0, 0, 3).tx_count(), 3);
    }

    #[test]
    fn test_block_point() {
        let block = test_block(42, 5, 0);
        assert_eq!(
            block.point(),
            Point::Specific(SlotNo(42), test_block_hash())
        );
    }

    #[test]
    fn test_block_tip() {
        let block = test_block(42, 5, 0);
        let tip = block.tip();
        assert_eq!(tip.point, Point::Specific(SlotNo(42), test_block_hash()));
        assert_eq!(tip.block_number, BlockNo(5));
    }

    // ========== Tip ==========

    #[test]
    fn test_tip_origin() {
        let tip = Tip::origin();
        assert_eq!(tip.point, Point::Origin);
        assert_eq!(tip.block_number, BlockNo(0));
    }

    #[test]
    fn test_tip_display_origin() {
        let tip = Tip::origin();
        assert_eq!(tip.to_string(), "origin (block block:0)");
    }

    #[test]
    fn test_tip_display_specific() {
        let tip = Tip {
            point: Point::Specific(SlotNo(100), test_block_hash()),
            block_number: BlockNo(50),
        };
        let s = tip.to_string();
        assert!(s.starts_with("slot:100@"));
        assert!(s.ends_with("(block block:50)"));
    }

    #[test]
    fn test_tip_serde_roundtrip() {
        let tip = Tip {
            point: Point::Specific(SlotNo(100), test_block_hash()),
            block_number: BlockNo(50),
        };
        let json = serde_json::to_string(&tip).unwrap();
        let tip2: Tip = serde_json::from_str(&json).unwrap();
        assert_eq!(tip, tip2);
    }

    // ========== tx_byte_ranges (#672 M0.4) ==========

    /// Helper: build a Block where `raw_cbor` is a synthetic byte sequence
    /// composed of `leading || body_1 || gap_1 || body_2 || ... || trailing`,
    /// and the constituent transactions have `raw_body_cbor` set to each
    /// `body_i`. Mirrors the post-decode invariant that `tx.raw_body_cbor`
    /// is a verbatim slice of `block.raw_cbor`.
    fn synth_block_with_bodies(bodies: &[Vec<u8>], gap: &[u8]) -> Block {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\x83\x05"); // arbitrary leading bytes (not parsed)
        for (i, body) in bodies.iter().enumerate() {
            raw.extend_from_slice(body);
            if i + 1 < bodies.len() {
                raw.extend_from_slice(gap);
            }
        }
        raw.extend_from_slice(b"\xFF\xFF"); // arbitrary trailing bytes

        let transactions: Vec<Transaction> = bodies
            .iter()
            .enumerate()
            .map(|(i, body)| {
                let mut tx = Transaction::empty_with_hash(Hash::from_bytes([i as u8; 32]));
                tx.raw_body_cbor = Some(body.clone());
                tx
            })
            .collect();

        Block {
            header: test_header(1, 1),
            transactions,
            era: Era::Conway,
            raw_cbor: Some(raw),
            byron: None,
            dijkstra: None,
        }
    }

    #[test]
    fn tx_byte_ranges_locates_each_body_in_block_cbor() {
        let bodies = vec![
            vec![0xA1, 0x01, 0x02, 0x03],
            vec![0xB2, 0x04, 0x05],
            vec![0xC3, 0x06, 0x07, 0x08, 0x09],
        ];
        let block = synth_block_with_bodies(&bodies, &[0x00, 0x00]);
        let raw_cbor = block.raw_cbor.as_deref().unwrap();

        let ranges = block.tx_byte_ranges().expect("ranges");

        assert_eq!(ranges.len(), bodies.len());
        for (range, body) in ranges.iter().zip(bodies.iter()) {
            assert_eq!(&raw_cbor[range.clone()], body.as_slice());
        }
    }

    #[test]
    fn tx_byte_ranges_returns_none_when_block_cbor_missing() {
        let mut block = synth_block_with_bodies(&[vec![0x01, 0x02]], &[]);
        block.raw_cbor = None;
        assert!(block.tx_byte_ranges().is_none());
    }

    #[test]
    fn tx_byte_ranges_returns_none_when_any_body_cbor_missing() {
        let mut block = synth_block_with_bodies(&[vec![0x01, 0x02]], &[]);
        block.transactions[0].raw_body_cbor = None;
        assert!(block.tx_byte_ranges().is_none());
    }

    #[test]
    fn tx_byte_ranges_handles_duplicate_bodies_via_moving_cursor() {
        // Two identical bodies — confirms ranges are distinct and ordered.
        let body = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let bodies = vec![body.clone(), body.clone()];
        let block = synth_block_with_bodies(&bodies, &[0xAA]);
        let ranges = block.tx_byte_ranges().expect("ranges");

        assert_eq!(ranges.len(), 2);
        assert!(ranges[0].end <= ranges[1].start, "ranges must be ordered");
        let raw = block.raw_cbor.as_deref().unwrap();
        assert_eq!(&raw[ranges[0].clone()], body.as_slice());
        assert_eq!(&raw[ranges[1].clone()], body.as_slice());
    }

    #[test]
    fn tx_byte_ranges_returns_none_when_body_not_in_block_cbor() {
        let mut block = synth_block_with_bodies(&[vec![0x01, 0x02]], &[]);
        // Corrupt: body cbor doesn't actually appear in the block cbor.
        block.transactions[0].raw_body_cbor = Some(vec![0xFE, 0xED, 0xFA, 0xCE]);
        assert!(block.tx_byte_ranges().is_none());
    }

    #[test]
    fn tx_byte_ranges_empty_block_returns_empty_vec() {
        let block = Block {
            header: test_header(1, 1),
            transactions: vec![],
            era: Era::Conway,
            raw_cbor: Some(vec![0x80]),
            byron: None,
            dijkstra: None,
        };
        let ranges = block.tx_byte_ranges().expect("ranges");
        assert!(ranges.is_empty());
    }

    // ---- expected_next_block_no (Haskell `validateEnvelope`, block number) ----

    #[test]
    fn origin_expects_block_zero() {
        assert_eq!(expected_next_block_no(None, false, false), Some(BlockNo(0)));
        // The Byron genesis EBB is the first block and is number 0 too.
        assert_eq!(expected_next_block_no(None, false, true), Some(BlockNo(0)));
    }

    #[test]
    fn next_block_is_exactly_the_successor() {
        assert_eq!(
            expected_next_block_no(Some(BlockNo(7)), false, false),
            Some(BlockNo(8))
        );
        assert_eq!(
            expected_next_block_no(Some(BlockNo(7)), true, false),
            Some(BlockNo(8))
        );
    }

    #[test]
    fn a_byron_ebb_after_a_non_ebb_shares_its_predecessors_number() {
        assert_eq!(
            expected_next_block_no(Some(BlockNo(7)), false, true),
            Some(BlockNo(7))
        );
    }

    /// `(IsEBB, IsEBB)` is `_otherwise -> succ b` in Haskell.
    #[test]
    fn a_byron_ebb_after_an_ebb_is_the_successor() {
        assert_eq!(
            expected_next_block_no(Some(BlockNo(7)), true, true),
            Some(BlockNo(8))
        );
    }

    #[test]
    fn the_numeric_maximum_has_no_successor() {
        assert_eq!(
            expected_next_block_no(Some(BlockNo(u64::MAX)), false, false),
            None
        );
    }
}
