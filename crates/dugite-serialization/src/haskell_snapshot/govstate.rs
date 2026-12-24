//! ConwayGovState decoder for Haskell ledger snapshots.
//!
//! Haskell serialises `ConwayGovState` as a flat CBOR `array(7)` in this
//! fixed positional order:
//!
//! ```text
//! ConwayGovState = array(7) [
//!   [0] proposals:        complex structure — captured as raw CBOR bytes
//!   [1] committee:        StrictMaybe(Committee) — captured as raw CBOR bytes
//!   [2] constitution:     array(2) [Anchor, ScriptHash]
//!                           Anchor     = array(2) [url_text, bytes(32)]
//!                           ScriptHash = bytes(28) — direct bytestring, NOT wrapped
//!   [3] curPParams:       array(31) — decoded via decode_pparams
//!   [4] prevPParams:      array(31) — decoded via decode_pparams
//!   [5] futurePParams:    tagged sum —
//!                           array(1)[0]              = NoPParamsUpdate
//!                           array(2)[1, pp]          = DefinitePParamsUpdate(pp)
//!                           array(2)[2, array(0)]    = PotentialPParamsUpdate(SNothing)
//!                           array(2)[2, array(1)[pp]]= PotentialPParamsUpdate(SJust(pp))
//!   [6] drepPulsingState: complex structure — captured as raw CBOR bytes
//! ]
//! ```
//!
//! `cur_pparams` and `prev_pparams` are decoded into `ProtocolParameters`
//! and stored directly on `HaskellGovState` so the top-level decoder can
//! copy them into `HaskellNewEpochState` without re-decoding.
//!
//! All other complex sub-structures are preserved verbatim as raw CBOR bytes
//! so they can be decoded on-demand or passed through to consumers that need
//! the full fidelity wire format.

use std::collections::BTreeSet;

use minicbor::data::Type;

use crate::decode::reader::Reader;
use crate::error::SerializationError;
use dugite_primitives::hash::Hash28;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::EpochNo;

use super::cbor_utils::{
    bounded_alloc_capacity, decode_array_len, decode_bytes, decode_credential, decode_hash28,
    decode_hash32, decode_rational, decode_seq, decode_text, decode_uint, skip_cbor_value,
    MapReader,
};
use super::certstate::{decode_drep, decode_drep_state};
use super::pparams::decode_pparams;
use super::types::{
    HaskellConstitution, HaskellDRepPulsingState, HaskellEnactState, HaskellGovActionId,
    HaskellGovActionState, HaskellGovState, HaskellVote,
};

/// Maximum constitutional committee members we accept on snapshot decode.
/// CIP-1694 caps the committee at `committeeMaxTermLength`-many members; the
/// largest realistic value is in the hundreds. 4096 is generous headroom.
///
/// #554: prevents allocation-bomb attacks via tampered gov-state.
const MAX_COMMITTEE_MEMBERS: usize = 4096;

// ── Public entry point ──────────────────────────────────────────────────────

/// Decode a `ConwayGovState` from a CBOR `array(7)`.
///
/// Returns `(HaskellGovState, bytes_consumed)`.
///
/// `HaskellGovState::cur_pparams` and `::prev_pparams` are fully decoded
/// from positions [3] and [4] of the array.  Positions [0], [1], and [6] are
/// preserved verbatim as raw CBOR byte vectors.
pub fn decode_govstate(data: &[u8]) -> Result<(HaskellGovState, usize), SerializationError> {
    let mut off = 0;

    // ── outer array(7) header ───────────────────────────────────────────────
    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 7 {
        return Err(SerializationError::CborDecode(format!(
            "ConwayGovState: expected array(7), got array({arr_len})"
        )));
    }

    // ── [0] proposals — capture raw CBOR bytes ──────────────────────────────
    // The proposals structure is complex (ordered map of governance action IDs
    // to GovAction/Vote bundles); we preserve it for on-demand decoding.
    let proposals_start = off;
    let proposals_size = skip_cbor_value(&data[off..])?;
    let proposals_raw = data[proposals_start..proposals_start + proposals_size].to_vec();
    off += proposals_size;

    // ── [1] committee — StrictMaybe(Committee), capture raw CBOR bytes ──────
    // Haskell StrictMaybe encoding:
    //   SNothing → array(0)  = 0x80
    //   SJust x  → array(1) [x]
    // We capture the inner content (the Committee value) if present, stripping
    // the StrictMaybe wrapper since the wrapper itself is redundant overhead.
    let committee_raw = decode_strict_maybe_raw(&data[off..])?;
    let committee_size = skip_cbor_value(&data[off..])?;
    off += committee_size;

    // ── [2] constitution — array(2) [Anchor, ScriptHash] ────────────────────
    let (constitution, n) = decode_constitution(&data[off..])?;
    off += n;

    // ── [3] curPParams — array(31) ──────────────────────────────────────────
    let (cur_pparams, n) = decode_pparams(&data[off..])?;
    off += n;

    // ── [4] prevPParams — array(31) ─────────────────────────────────────────
    let (prev_pparams, n) = decode_pparams(&data[off..])?;
    off += n;

    // ── [5] futurePParams — tagged sum ──────────────────────────────────────
    let ((future_pparams_tag, future_pparams), n) = decode_future_pparams(&data[off..])?;
    off += n;

    // ── [6] drepPulsingState — capture raw CBOR bytes ───────────────────────
    // The DRep pulsing state encodes the incremental reward calculation in
    // progress; it is large (~1.3 MB on preview) and decoded separately if
    // needed.
    let drep_start = off;
    let drep_size = skip_cbor_value(&data[off..])?;
    let drep_pulsing_raw = data[drep_start..drep_start + drep_size].to_vec();
    // The typed decode runs over the same bytes. A pulser that does not decode,
    // or that leaves bytes unread, is a defect in this decoder or a corrupt
    // snapshot: either way the import must fail, not carry on without the
    // pulser (a node that does would ratify nothing at its first boundary).
    let (drep_pulsing, consumed) = decode_drep_pulsing_state(&data[drep_start..])
        .map_err(|e| SerializationError::CborDecode(format!("cgsDRepPulsingState: {e}")))?;
    if consumed != drep_size {
        return Err(SerializationError::CborDecode(format!(
            "cgsDRepPulsingState: typed decode consumed {consumed} of {drep_size} bytes"
        )));
    }
    off += drep_size;

    Ok((
        HaskellGovState {
            proposals_raw,
            committee_raw,
            constitution,
            cur_pparams,
            prev_pparams,
            future_pparams_tag,
            future_pparams,
            drep_pulsing_raw,
            drep_pulsing: Some(drep_pulsing),
        },
        off,
    ))
}

// ── Internal helpers ────────────────────────────────────────────────────────

/// Decode a Haskell `StrictMaybe T` where T is any CBOR value, returning the
/// inner raw CBOR bytes if `SJust`, or `None` if `SNothing`.
///
/// Encoding:
///   SNothing → `array(0)`   = `[0x80]`
///   SJust x  → `array(1) [x]`
///
/// The returned `Vec<u8>` is the raw CBOR of the inner value only (not
/// including the wrapping array header), so callers get the Committee bytes
/// directly rather than the StrictMaybe wrapper.
fn decode_strict_maybe_raw(data: &[u8]) -> Result<Option<Vec<u8>>, SerializationError> {
    let (arr_len, hdr) = decode_array_len(data)?;
    match arr_len {
        // SNothing — nothing to capture.
        0 => Ok(None),
        // SJust — the inner value starts immediately after the array header.
        1 => {
            let inner_size = skip_cbor_value(&data[hdr..])?;
            Ok(Some(data[hdr..hdr + inner_size].to_vec()))
        }
        n => Err(SerializationError::CborDecode(format!(
            "StrictMaybe: expected array(0) or array(1), got array({n})"
        ))),
    }
}

/// Decode a `Constitution` value:
/// ```text
/// array(2) [
///   Anchor     = array(2) [text_url, bytes(32)],
///   ScriptHash = bytes(28)          -- direct bytestring (not StrictMaybe)
/// ]
/// ```
///
/// The anchor hash is 32 bytes; the script hash is 28 bytes.  On-chain,
/// if no script hash guard is associated, the constitution can still carry
/// a default hash (the wire format in preview epoch 1259 always includes a
/// 28-byte script hash directly, not wrapped in a StrictMaybe).
///
/// Returns `(Option<HaskellConstitution>, bytes_consumed)`.  A `None` is
/// returned only if the outer array is empty; in practice this value is
/// always present after the Conway hard fork.
fn decode_constitution(
    data: &[u8],
) -> Result<(Option<HaskellConstitution>, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;

    // An empty array encodes an absent constitution (pre-Conway or initial).
    if arr_len == 0 {
        return Ok((None, off));
    }

    if arr_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "Constitution: expected array(0) or array(2), got array({arr_len})"
        )));
    }

    // ── Anchor = array(2) [text_url, bytes(32)] ─────────────────────────────
    let (anchor_arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if anchor_arr_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "Constitution Anchor: expected array(2), got array({anchor_arr_len})"
        )));
    }

    let (url_str, n) = decode_text(&data[off..])?;
    let anchor_url = url_str.to_owned();
    off += n;

    let (anchor_hash, n) = decode_hash32(&data[off..])?;
    off += n;

    // ── ScriptHash = bytes(28) ───────────────────────────────────────────────
    // In the Haskell wire format for Conway ConwayGovState, the script hash is
    // encoded as a direct bytestring — NOT wrapped in a StrictMaybe array.
    // Verified against preview epoch 1259 fixture.
    let script_hash = decode_optional_script_hash(&data[off..])?;
    let sh_size = skip_cbor_value(&data[off..])?;
    off += sh_size;

    Ok((
        Some(HaskellConstitution {
            anchor_url,
            anchor_hash,
            script_hash,
        }),
        off,
    ))
}

/// Decode the optional script hash field in a Constitution.
///
/// Haskell encodes this as a direct CBOR `bytes(28)` bytestring (not wrapped
/// in a StrictMaybe).  If the major type is not 2 (bytestring) the field is
/// treated as absent and `None` is returned — this guards against snapshots
/// from future protocol versions that might change the encoding.
fn decode_optional_script_hash(data: &[u8]) -> Result<Option<Hash28>, SerializationError> {
    if data.is_empty() {
        return Ok(None);
    }
    let major = data[0] >> 5;
    // Major type 2 = bytestring; 28 bytes → Hash28.
    if major != 2 {
        return Ok(None);
    }
    let (bytes, _) = decode_bytes(data)?;
    if bytes.len() != 28 {
        return Err(SerializationError::InvalidLength {
            expected: 28,
            got: bytes.len(),
        });
    }
    Ok(Some(Hash28::from_bytes(bytes.try_into().unwrap())))
}

/// Decode the `FuturePParams` tagged sum.
///
/// Haskell encoding (verified against preview epoch 1259):
/// ```text
/// NoPParamsUpdate              → array(1) [0]
/// DefinitePParamsUpdate pp     → array(2) [1, pp]
/// PotentialPParamsUpdate sm    → array(2) [2, StrictMaybe(pp)]
///   where sm = SNothing        → array(0)
///         sm = SJust pp        → array(1) [pp]
/// ```
///
/// Returns `((tag, Option<ProtocolParameters>), bytes_consumed)` where
/// `tag` encodes the variant:
///   - 0 = NoPParamsUpdate
///   - 1 = DefinitePParamsUpdate
///   - 2 = PotentialPParamsUpdate
fn decode_future_pparams(
    data: &[u8],
) -> Result<((u8, Option<ProtocolParameters>), usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;

    // Read the variant tag (always a uint).
    let (tag, n) = decode_uint(&data[off..])?;
    off += n;

    match (arr_len, tag) {
        // NoPParamsUpdate = array(1) [0]
        (1, 0) => Ok(((0, None), off)),

        // DefinitePParamsUpdate = array(2) [1, pp]
        (2, 1) => {
            let (pp, n) = decode_pparams(&data[off..])?;
            off += n;
            Ok(((1, Some(pp)), off))
        }

        // PotentialPParamsUpdate = array(2) [2, StrictMaybe(pp)]
        (2, 2) => {
            // Decode the inner StrictMaybe.
            let (inner_arr_len, n) = decode_array_len(&data[off..])?;
            off += n;
            match inner_arr_len {
                // SNothing — no future PParams queued.
                0 => Ok(((2, None), off)),
                // SJust pp — a potential future PParams update.
                1 => {
                    let (pp, n) = decode_pparams(&data[off..])?;
                    off += n;
                    Ok(((2, Some(pp)), off))
                }
                n => Err(SerializationError::CborDecode(format!(
                    "FuturePParams: PotentialPParamsUpdate StrictMaybe: \
                     expected array(0) or array(1), got array({n})"
                ))),
            }
        }

        _ => Err(SerializationError::CborDecode(format!(
            "FuturePParams: unexpected array({arr_len}) tag {tag}"
        ))),
    }
}

/// One decoded Constitutional Committee member: cold credential and expiry epoch.
///
/// `cold_tag` is the Haskell credential discriminator: `0` = KeyHash, `1` = ScriptHash.
/// `cold_hash` is the 28-byte Blake2b-224 cold credential hash.
/// `expiry` is the epoch at which this member's seat expires (inclusive).
pub type CommitteeMember = ((u8, Hash28), u64);

/// Decoded `Committee era` from a Haskell ledger snapshot.
///
/// Returned by [`decode_committee`].  The loader uses `members` to populate
/// `committee_expiration` (the canonical member list) and `threshold` to
/// populate `committee_threshold` on the dugite ledger state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HaskellCommittee {
    /// Cold credential → expiry epoch.  Preserves CBOR map iteration order
    /// for deterministic equality in tests; downstream callers iterate as a
    /// set so ordering is not load-bearing.
    pub members: Vec<CommitteeMember>,
    /// Voting threshold encoded as a `UnitInterval` rational `(num, den)`.
    pub threshold: (u64, u64),
}

/// Decode the `Committee era` value previously captured as raw CBOR bytes in
/// `HaskellGovState::committee_raw`.  The StrictMaybe wrapper has already been
/// stripped by [`decode_strict_maybe_raw`] — input here is the inner
/// `Committee` value.
///
/// Wire format (verified against IntersectMBO/cardano-ledger
/// `Conway/Governance/Procedures.hs:560-595` for Conway / PV10 / PV11 / PV12):
///
/// ```text
/// Committee era = array(2) [
///   committeeMembers   = map(N) { array(2) [uint(0|1), bytes(28)] => uint },
///   committeeThreshold = tag(30) array(2) [uint, uint]   -- UnitInterval (num, den)
/// ]
/// ```
///
/// Credential tag `0` = `KeyHashObj`, `1` = `ScriptHashObj`.  `EpochNo` is a
/// plain unsigned int.  `UnitInterval` is the standard tag-30 rational shared
/// with all other ratio fields in the ledger.
///
/// Returns `(HaskellCommittee, bytes_consumed)` so callers that decode within
/// a larger CBOR stream can advance their cursor; production callers consume
/// the whole `committee_raw` slice and ignore the length.
/// Maximum proposals we accept on snapshot decode. CIP-1694 imposes no
/// hard cap, but `govActionLifetime` × max-per-block bounds the practical
/// maximum at low thousands. 16384 is generous headroom; we cap to
/// prevent allocation-bomb attacks via tampered gov-state.
const MAX_PROPOSALS: usize = 16384;

/// Decode the Haskell `Proposals` raw CBOR captured from `proposals_raw`
/// (position [0] of the `ConwayGovState array(7)` wrapper).
///
/// Haskell encodes `Proposals` via `encCBOR proposalsActions` where
/// `proposalsActions :: Proposals era -> StrictSeq (GovActionState era)`.
/// `StrictSeq` encodes as a CBOR list, so the raw bytes are
/// `array(N) [gas_0, gas_1, …, gas_{N-1}]` where each `gas_i` is a
/// `GovActionState` `array(7)`:
///
/// ```text
/// GovActionState = array(7) [
///   gas_id            : array(2) [tx_hash(32), gov_action_index(uint)]
///   gas_committee_votes: { committee_credential => vote }
///   gas_drep_votes     : { drep_credential => vote }
///   gas_pool_votes     : { pool_key_hash(28) => vote }
///   gas_proposal_proc  : array(4) [deposit, return_addr, gov_action, anchor]
///   gas_proposed_in    : uint  (EpochNo)
///   gas_expires_after  : uint  (EpochNo)
/// ]
///
/// vote = uint  -- 0 = No, 1 = Yes, 2 = Abstain
/// ```
///
/// Returns the decoded `GovActionState`s in the order they appeared in
/// the CBOR (which is also the order Haskell tracks them via the OMap).
/// Reuses `crates/dugite-serialization/src/decode/era_conway.rs` for the
/// complex `ProposalProcedure` substructure (`Anchor`, `GovAction`,
/// `gov_action_id`) so the tx-body and snapshot decoders stay aligned.
/// The last-enacted governance action id per action purpose — Haskell's
/// `GovRelation StrictMaybe`, obtained from `toPrevGovActionIds (pRoots ps)`.
///
/// These are the `prevGovActionId` values a new proposal of each purpose must
/// chain onto. They are NOT derivable from the set of active proposals: a
/// purpose's root records the last action of that purpose ever *enacted*, which
/// on a long-lived chain is usually far older than any in-flight proposal (and
/// may have no live descendants at all).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HaskellGovRoots {
    /// `grPParamUpdate` — wire position [0].
    pub pparam_update: Option<HaskellGovActionId>,
    /// `grHardFork` — wire position [1].
    pub hard_fork: Option<HaskellGovActionId>,
    /// `grCommittee` — wire position [2].
    pub committee: Option<HaskellGovActionId>,
    /// `grConstitution` — wire position [3].
    pub constitution: Option<HaskellGovActionId>,
}

/// Haskell `Proposals`: the enacted roots plus the active proposal list.
#[derive(Debug, Default)]
pub struct HaskellProposals {
    pub roots: HaskellGovRoots,
    pub actions: Vec<HaskellGovActionState>,
}

/// Decode the Haskell `Proposals` raw CBOR, returning BOTH the enacted roots
/// and the active proposals.
///
/// There is deliberately NO roots-dropping variant of this function:
/// dropping the roots leaves every `enacted_*` root at `None`, which makes the
/// GOV rule reject (silently drop) every subsequent proposal that legitimately
/// chains onto a real enacted root. Issue #898: on preview that dropped an
/// `UpdateCommittee` proposal, so its 1000-ADA deposit was never refunded to
/// the return account, whose snapshot stake then stayed 1_000_000_000 lovelace
/// below Haskell's — depressing `totalActiveStake`, every pool's `appPerf`, and
/// ultimately every reward until an exact-drain withdrawal failed and chain
/// advance halted permanently.
pub fn decode_proposals_with_roots(data: &[u8]) -> Result<HaskellProposals, SerializationError> {
    let mut r = Reader::new(data);

    // ── Outer `array(2) [roots, omap]` wrapper ──────────────────────────
    //
    // Haskell encodes `Proposals` as a 2-tuple:
    //   `encCBOR (toPrevGovActionIds pRoots, pProps)`
    // so the wire format is `array(2) [roots, omap]`. Confirmed against
    // `Cardano.Ledger.Conway.Governance.Proposals.hs`:
    //   instance EraPParams era => EncCBOR (Proposals era) where
    //     encCBOR ps =
    //       let roots = toPrevGovActionIds $ ps ^. pRootsL
    //        in encCBOR (roots, ps ^. pPropsL)
    let outer_len = r.read_array_header()?;
    if outer_len != Some(2) {
        return Err(SerializationError::CborDecode(format!(
            "Proposals: expected outer array(2) [roots, omap], got {outer_len:?}"
        )));
    }

    // ── Element [0]: roots — `GovRelation StrictMaybe` = `array(4)` ─────
    //
    // `Cardano.Ledger.Conway.Governance.Procedures.hs`:
    //   encCBOR govPurpose@(GovRelation _ _ _ _) =
    //     let GovRelation {..} = govPurpose
    //      in encodeListLen 4
    //           <> encCBOR grPParamUpdate    -- [0]
    //           <> encCBOR grHardFork        -- [1]
    //           <> encCBOR grCommittee       -- [2]
    //           <> encCBOR grConstitution    -- [3]
    //
    // Each element is `StrictMaybe (GovPurposeId p)`; `GovPurposeId` is a
    // newtype over `GovActionId` with a derived-newtype `EncCBOR`, so it is
    // on the wire exactly as a bare `GovActionId` (`array(2) [hash32, uint]`).
    // `StrictMaybe` encodes as `array(0)` for `SNothing` and `array(1) [x]`
    // for `SJust x`.
    let roots = decode_gov_roots(&mut r)?;

    // ── Element [1]: omap — `StrictSeq<GovActionState>` ─────────────────
    //
    // Haskell's `variableListLen` emits a definite-length array if N ≤ 23
    // and an indefinite-length array (`0x9f … 0xff`) otherwise; the
    // `for_each_array_item` helper transparently handles both.
    let mut actions: Vec<HaskellGovActionState> = Vec::new();
    let mut count = 0usize;
    r.for_each_array_item(|r| {
        if count >= MAX_PROPOSALS {
            return Err(SerializationError::CborDecode(format!(
                "Proposals: more than {MAX_PROPOSALS} entries (allocation bomb?)"
            )));
        }
        actions.push(decode_gov_action_state(r)?);
        count += 1;
        Ok(())
    })?;
    Ok(HaskellProposals { roots, actions })
}

/// Decode a `GovRelation StrictMaybe`: `array(4)` of
/// `StrictMaybe GovActionId`, in field order PParamUpdate, HardFork, Committee,
/// Constitution. Shared by `Proposals` roots and `EnactState.ensPrevGovActionIds`.
fn decode_gov_roots(
    r: &mut crate::decode::reader::Reader<'_>,
) -> Result<HaskellGovRoots, SerializationError> {
    let roots_len = r.read_array_header()?;
    if roots_len != Some(4) {
        return Err(SerializationError::CborDecode(format!(
            "GovRelation: expected array(4), got {roots_len:?}"
        )));
    }
    let pparam_update = decode_strict_maybe_gov_action_id(r, "grPParamUpdate")?;
    let hard_fork = decode_strict_maybe_gov_action_id(r, "grHardFork")?;
    let committee = decode_strict_maybe_gov_action_id(r, "grCommittee")?;
    let constitution = decode_strict_maybe_gov_action_id(r, "grConstitution")?;
    Ok(HaskellGovRoots {
        pparam_update,
        hard_fork,
        committee,
        constitution,
    })
}

/// Decode a `StrictMaybe (GovPurposeId p)`: `array(0)` = `SNothing`,
/// `array(1) [GovActionId]` = `SJust`.
fn decode_strict_maybe_gov_action_id(
    r: &mut crate::decode::reader::Reader<'_>,
    field: &'static str,
) -> Result<Option<HaskellGovActionId>, SerializationError> {
    match r.read_array_header()? {
        Some(0) => Ok(None),
        Some(1) => Ok(Some(decode_gov_action_id(r)?)),
        other => Err(SerializationError::CborDecode(format!(
            "Proposals.roots.{field}: StrictMaybe expected array(0) or array(1), got {other:?}"
        ))),
    }
}

fn decode_gov_action_state(
    r: &mut crate::decode::reader::Reader<'_>,
) -> Result<HaskellGovActionState, SerializationError> {
    let arr_len = r.read_array_header()?;
    if arr_len != Some(7) {
        return Err(SerializationError::CborDecode(format!(
            "GovActionState: expected array(7), got {arr_len:?}"
        )));
    }

    // [0] gasId — array(2) [tx_hash(32), index(uint)]
    let gas_id = decode_gov_action_id(r)?;

    // [1] gasCommitteeVotes — Map (Credential 'HotCommitteeRole) Vote
    let committee_votes = decode_credential_vote_map(r)?;

    // [2] gasDRepVotes — Map (Credential 'DRepRole) Vote
    let drep_votes = decode_credential_vote_map(r)?;

    // [3] gasStakePoolVotes — Map (KeyHash 'StakePool) Vote
    let pool_votes = decode_pool_vote_map(r)?;

    // [4] gasProposalProcedure — array(4) [deposit, return_addr, gov_action, anchor]
    // Mirrors the tx-body encoding; reuse the existing decoder. This module
    // decodes `ConwayGovState` specifically (see the module doc comment), so
    // the embedded `protocol_param_update`'s valid key set (issue #1013) is
    // Conway's (0-11, 16-33) — a Haskell-dumped fixture legitimately using a
    // Dijkstra-only key (34+) here would mean the fixture is not actually a
    // ConwayGovState, which should surface as a decode error, not be silently
    // widened to accept it.
    let procedure =
        crate::decode::era_conway::read_proposal_procedure(r, dugite_primitives::Era::Conway)?;

    // [5] gasProposedIn — uint
    let proposed_in = EpochNo(r.read_uint()?);

    // [6] gasExpiresAfter — uint
    let expires_after = EpochNo(r.read_uint()?);

    Ok(HaskellGovActionState {
        gas_id,
        committee_votes,
        drep_votes,
        pool_votes,
        procedure,
        proposed_in,
        expires_after,
    })
}

fn decode_gov_action_id(
    r: &mut crate::decode::reader::Reader<'_>,
) -> Result<HaskellGovActionId, SerializationError> {
    use dugite_primitives::hash::Hash32;
    let arr_len = r.read_array_header()?;
    if arr_len != Some(2) {
        return Err(SerializationError::CborDecode(format!(
            "GovActionId: expected array(2), got {arr_len:?}"
        )));
    }
    let bytes = r.read_bytes()?;
    if bytes.len() != 32 {
        return Err(SerializationError::CborDecode(format!(
            "GovActionId.tx_hash: expected 32 bytes, got {}",
            bytes.len()
        )));
    }
    let mut h = [0u8; 32];
    h.copy_from_slice(bytes);
    let tx_hash = Hash32::from_bytes(h);
    let index = r.read_uint()?;
    Ok(HaskellGovActionId { tx_hash, index })
}

/// Upper bound on the votes of one kind on one action: headroom against a tampered
/// snapshot, not a protocol limit.
const MAX_VOTES: usize = 4_000_000;

/// Read a `Map` as cardano-ledger writes and reads it, its entries in wire order.
///
/// cardano-ledger-binary rev 8af7a3a915: `encodeMap` (`Encoding/Encoder.hs` L397-407) writes
/// a definite map up to `lengthThreshold = 23` entries (L442-443) and an indefinite
/// `bf .. ff` map above it. `decodeMapByKey` (`Decoding/Decoder.hs` L800-820) reads both forms
/// at any size, and refuses a repeated key from version 9 on, the version of a Conway state.
///
/// `max_len` bounds the count of entries in both forms.
fn read_bounded_map<'b, K: Ord, V>(
    r: &mut Reader<'b>,
    what: &str,
    max_len: usize,
    mut entry: impl FnMut(&mut Reader<'b>) -> Result<(K, V), SerializationError>,
) -> Result<Vec<(K, V)>, SerializationError> {
    let error = |why: String| SerializationError::CborDecode(format!("{what}: {why}"));
    let mut out = Vec::new();
    match r.read_map_header()? {
        Some(len) => {
            let len = usize::try_from(len).unwrap_or(usize::MAX);
            out.reserve_exact(bounded_alloc_capacity(len, max_len, r.remaining())?);
            for _ in 0..len {
                out.push(entry(r)?);
            }
        }
        None => {
            while r.peek_major()? != Type::Break {
                if out.len() >= max_len {
                    return Err(error(format!("more than {max_len} entries")));
                }
                out.push(entry(r)?);
            }
            r.expect_break()?;
        }
    }
    let distinct = out.iter().map(|(k, _)| k).collect::<BTreeSet<_>>().len();
    if distinct != out.len() {
        return Err(error(format!(
            "{} entries with {distinct} different keys",
            out.len()
        )));
    }
    Ok(out)
}

/// A `KeyHash` or `ScriptHash`: 28 bytes.
fn read_hash28(r: &mut Reader<'_>) -> Result<Hash28, SerializationError> {
    let bytes = r.read_bytes()?;
    let bytes: [u8; 28] = bytes
        .try_into()
        .map_err(|_| SerializationError::InvalidLength {
            expected: 28,
            got: bytes.len(),
        })?;
    Ok(Hash28::from_bytes(bytes))
}

/// A `Credential`: `array(2) [0 = key | 1 = script, hash28]`.
fn read_credential(r: &mut Reader<'_>) -> Result<(u8, Hash28), SerializationError> {
    let len = r.read_array_header()?;
    if len != Some(2) {
        return Err(SerializationError::CborDecode(format!(
            "credential: expected array(2), got {len:?}"
        )));
    }
    let tag = match r.read_uint()? {
        0 => 0,
        1 => 1,
        other => {
            return Err(SerializationError::CborDecode(format!(
                "credential: unknown tag {other}"
            )))
        }
    };
    Ok((tag, read_hash28(r)?))
}

/// An entry of [`decode_credential_vote_map`]: `((credential tag, hash28), vote)`, tag 0 for a
/// key and 1 for a script.
type CredentialVoteRow = ((u8, Hash28), HaskellVote);

/// `gasCommitteeVotes` and `gasDRepVotes`: `Map (Credential r) Vote`
/// (`Conway/Governance/Procedures.hs` L234-235).
fn decode_credential_vote_map(
    r: &mut Reader<'_>,
) -> Result<Vec<CredentialVoteRow>, SerializationError> {
    read_bounded_map(r, "votes by credential", MAX_VOTES, |r| {
        Ok((read_credential(r)?, decode_vote(r)?))
    })
}

/// `gasStakePoolVotes`: `Map (KeyHash StakePool) Vote` (`Procedures.hs` L236).
fn decode_pool_vote_map(
    r: &mut Reader<'_>,
) -> Result<Vec<(Hash28, HaskellVote)>, SerializationError> {
    read_bounded_map(r, "votes by pool", MAX_VOTES, |r| {
        Ok((read_hash28(r)?, decode_vote(r)?))
    })
}

fn decode_vote(
    r: &mut crate::decode::reader::Reader<'_>,
) -> Result<HaskellVote, SerializationError> {
    let v = r.read_uint()?;
    match v {
        0 => Ok(HaskellVote::No),
        1 => Ok(HaskellVote::Yes),
        2 => Ok(HaskellVote::Abstain),
        other => Err(SerializationError::CborDecode(format!(
            "vote: expected 0/1/2, got {other}"
        ))),
    }
}

pub fn decode_committee(data: &[u8]) -> Result<(HaskellCommittee, usize), SerializationError> {
    let mut off = 0;

    // outer array(2)
    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "Committee: expected array(2), got array({arr_len})"
        )));
    }

    // [0] committeeMembers: `Map (Credential ColdCommitteeRole) EpochNo`
    // (`Conway/Governance/Procedures.hs` L611-616, written at L649-654).
    let mut r = Reader::new(&data[off..]);
    let members: Vec<CommitteeMember> =
        read_bounded_map(&mut r, "Committee.members", MAX_COMMITTEE_MEMBERS, |r| {
            Ok((read_credential(r)?, r.read_uint()?))
        })?;
    off += r.position();

    // [1] committeeThreshold — tag(30) array(2) [uint, uint].  `decode_rational`
    // accepts both tagged and untagged forms; Conway's `Committee` always tags
    // it but we tolerate either for forward-compat.
    let (threshold, n) = decode_rational(&data[off..])?;
    off += n;

    Ok((HaskellCommittee { members, threshold }, off))
}

// ── DRepPulsingState (cgsDRepPulsingState) ──────────────────────────────────

/// Upper bound on entries in any single pulser collection. Mainnet's DRep
/// distribution and pool distribution are in the low tens of thousands; this is
/// generous headroom against a tampered snapshot, not a protocol limit.
const MAX_PULSER_ENTRIES: usize = 4_000_000;

/// Decode `DRepPulsingState`, always the `DRComplete` form:
///
/// ```text
/// DRComplete = array(2) [PulsingSnapshot, RatifyState]
/// ```
///
/// cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`,
/// `Conway/Governance/DRepPulser.hs` L468-489. Returns the value and the bytes
/// consumed.
pub fn decode_drep_pulsing_state(
    data: &[u8],
) -> Result<(HaskellDRepPulsingState, usize), SerializationError> {
    let mut off = 0;
    let (len, n) = decode_array_len(&data[off..])?;
    off += n;
    if len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "DRepPulsingState: expected array(2) [PulsingSnapshot, RatifyState], got array({len})"
        )));
    }

    // ── PulsingSnapshot = array(4) (DRepPulser.hs L147-154) ────────────────
    let (len, n) = decode_array_len(&data[off..])?;
    off += n;
    if len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "PulsingSnapshot: expected array(4), got array({len})"
        )));
    }
    let (ps_proposals, n) = decode_gov_action_state_seq(&data[off..])?;
    off += n;

    let mut ps_drep_distr = Vec::new();
    let (mut map, n) = MapReader::new(&data[off..])?;
    off += n;
    while map.has_next(&data[off..])? {
        if ps_drep_distr.len() >= MAX_PULSER_ENTRIES {
            return Err(SerializationError::CborDecode(
                "psDRepDistr: too many entries".into(),
            ));
        }
        let (drep, n) = decode_drep(&data[off..])?;
        off += n;
        let (stake, n) = decode_uint(&data[off..])?;
        off += n;
        ps_drep_distr.push((drep, stake));
    }
    off += map.finish(&data[off..])?;

    let mut ps_drep_state = Vec::new();
    let (mut map, n) = MapReader::new(&data[off..])?;
    off += n;
    while map.has_next(&data[off..])? {
        if ps_drep_state.len() >= MAX_PULSER_ENTRIES {
            return Err(SerializationError::CborDecode(
                "psDRepState: too many entries".into(),
            ));
        }
        let (cred, n) = decode_credential(&data[off..])?;
        off += n;
        let (state, n) = decode_drep_state(&data[off..])?;
        off += n;
        ps_drep_state.push((cred, state));
    }
    off += map.finish(&data[off..])?;

    let mut ps_pool_distr = Vec::new();
    let (mut map, n) = MapReader::new(&data[off..])?;
    off += n;
    while map.has_next(&data[off..])? {
        if ps_pool_distr.len() >= MAX_PULSER_ENTRIES {
            return Err(SerializationError::CborDecode(
                "psPoolDistr: too many entries".into(),
            ));
        }
        let (pool, n) = decode_hash28(&data[off..])?;
        off += n;
        let (stake, n) = decode_uint(&data[off..])?;
        off += n;
        ps_pool_distr.push((pool, stake));
    }
    off += map.finish(&data[off..])?;

    // ── RatifyState = array(4) (Governance/Internal.hs L670-678) ───────────
    let (len, n) = decode_array_len(&data[off..])?;
    off += n;
    if len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "RatifyState: expected array(4), got array({len})"
        )));
    }
    let (rs_enact_state, n) = decode_enact_state(&data[off..])?;
    off += n;
    let (rs_enacted, n) = decode_gov_action_state_seq(&data[off..])?;
    off += n;

    // rsExpired :: Set GovActionId — `encodeSet`: tag 258 at PV >= 9, then a
    // definite or indefinite array. Tolerate the untagged form too.
    let mut p = off;
    if data[p..].starts_with(&[0xd9, 0x01, 0x02]) {
        p += 3;
    }
    let (rs_expired, n) = decode_seq(&data[p..], MAX_PROPOSALS, |d| {
        let mut r = crate::decode::reader::Reader::new(d);
        let id = decode_gov_action_id(&mut r)?;
        Ok((id, r.position()))
    })?;
    off = p + n;

    let rs_delayed = match data.get(off) {
        Some(0xf4) => false,
        Some(0xf5) => true,
        other => {
            return Err(SerializationError::CborDecode(format!(
                "rsDelayed: expected bool, got {other:?}"
            )))
        }
    };
    off += 1;

    Ok((
        HaskellDRepPulsingState {
            ps_proposals,
            ps_drep_distr,
            ps_drep_state,
            ps_pool_distr,
            rs_enact_state,
            rs_enacted,
            rs_expired,
            rs_delayed,
        },
        off,
    ))
}

/// A `Seq`/`StrictSeq` of `GovActionState`, definite or indefinite.
fn decode_gov_action_state_seq(
    data: &[u8],
) -> Result<(Vec<HaskellGovActionState>, usize), SerializationError> {
    decode_seq(data, MAX_PROPOSALS, |d| {
        let mut r = crate::decode::reader::Reader::new(d);
        let gas = decode_gov_action_state(&mut r)?;
        Ok((gas, r.position()))
    })
}

/// `EnactState = array(7)` (Governance/Internal.hs L235-245):
/// `[ensCommittee, ensConstitution, ensCurPParams, ensPrevPParams, ensTreasury,
///   ensWithdrawals, ensPrevGovActionIds]`.
fn decode_enact_state(data: &[u8]) -> Result<(HaskellEnactState, usize), SerializationError> {
    let mut off = 0;
    let (len, n) = decode_array_len(&data[off..])?;
    off += n;
    if len != 7 {
        return Err(SerializationError::CborDecode(format!(
            "EnactState: expected array(7), got array({len})"
        )));
    }

    // [0] ensCommittee :: StrictMaybe (Committee era)
    let committee_raw = decode_strict_maybe_raw(&data[off..])?;
    off += skip_cbor_value(&data[off..])?;
    let committee = match committee_raw {
        Some(raw) => Some(decode_committee(&raw)?.0),
        None => None,
    };

    // [1] ensConstitution
    let (constitution, n) = decode_constitution(&data[off..])?;
    off += n;

    // [2], [3] ensCurPParams, ensPrevPParams
    let (cur_pparams, n) = decode_pparams(&data[off..])?;
    off += n;
    let (prev_pparams, n) = decode_pparams(&data[off..])?;
    off += n;

    // [4] ensTreasury :: Coin
    let (treasury, n) = decode_uint(&data[off..])?;
    off += n;

    // [5] ensWithdrawals :: Map (Credential Staking) Coin
    let mut withdrawals = Vec::new();
    let (mut map, n) = MapReader::new(&data[off..])?;
    off += n;
    while map.has_next(&data[off..])? {
        if withdrawals.len() >= MAX_PULSER_ENTRIES {
            return Err(SerializationError::CborDecode(
                "ensWithdrawals: too many entries".into(),
            ));
        }
        let (cred, n) = decode_credential(&data[off..])?;
        off += n;
        let (coin, n) = decode_uint(&data[off..])?;
        off += n;
        withdrawals.push((cred, coin));
    }
    off += map.finish(&data[off..])?;

    // [6] ensPrevGovActionIds :: GovRelation StrictMaybe
    let mut r = crate::decode::reader::Reader::new(&data[off..]);
    let prev_gov_action_ids = decode_gov_roots(&mut r)?;
    off += r.position();

    Ok((
        HaskellEnactState {
            committee,
            constitution,
            cur_pparams,
            prev_pparams,
            treasury,
            withdrawals,
            prev_gov_action_ids,
        },
        off,
    ))
}

#[cfg(test)]
mod proposals_roots_tests {
    use super::*;

    /// A vote map declaring 2^50 entries with nothing after the header must be
    /// a decode error from the function holding each allocation site.
    #[test]
    fn vote_maps_with_lying_length_are_errors() {
        // map(2^50 entries) header, then nothing.
        let bytes = [0xbb, 0, 4, 0, 0, 0, 0, 0, 0];
        let mut r = crate::decode::reader::Reader::new(&bytes);
        assert!(decode_credential_vote_map(&mut r).is_err());
        let mut r = crate::decode::reader::Reader::new(&bytes);
        assert!(decode_pool_vote_map(&mut r).is_err());
    }

    /// `n` as the head of a CBOR item of `major`.
    fn head(major: u8, n: usize) -> Vec<u8> {
        match n {
            0..=23 => vec![(major << 5) | n as u8],
            24..=0xff => vec![(major << 5) | 24, n as u8],
            _ => [&[(major << 5) | 25][..], &(n as u16).to_be_bytes()].concat(),
        }
    }

    /// The `i`-th hash in ascending order.
    fn hash(i: usize) -> Hash28 {
        let mut bytes = [0xa5; 28];
        bytes[..2].copy_from_slice(&(i as u16).to_be_bytes());
        Hash28::from_bytes(bytes)
    }

    /// The `i`-th of `n` credentials in Haskell's order, `ScriptHashObj` first.
    fn credential(i: usize, n: usize) -> (u8, Hash28) {
        (u8::from(i < n / 3), hash(i))
    }

    fn credential_bytes((tag, hash): (u8, Hash28)) -> Vec<u8> {
        [&[0x82, tag, 0x58, 0x1c][..], hash.as_bytes()].concat()
    }

    /// The three maps with `n` entries: votes by credential, votes by pool, and members.
    fn entries(n: usize) -> [Vec<Vec<u8>>; 3] {
        let key = |i| credential_bytes(credential(i, n));
        let vote = |i: usize| vec![(i % 3) as u8];
        [
            (0..n).map(|i| [key(i), vote(i)].concat()).collect(),
            (0..n)
                .map(|i| [&[0x58, 0x1c][..], hash(i).as_bytes(), &vote(i)].concat())
                .collect(),
            (0..n)
                .map(|i| [key(i), head(0, 500 + i)].concat())
                .collect(),
        ]
    }

    fn definite(entries: &[Vec<u8>]) -> Vec<u8> {
        [head(5, entries.len()), entries.concat()].concat()
    }

    fn indefinite(entries: &[Vec<u8>]) -> Vec<u8> {
        [&[0xbf][..], &entries.concat(), &[0xff]].concat()
    }

    /// `encodeMap` from version 2 on: definite up to 23 entries, indefinite above.
    fn encode_map(entries: &[Vec<u8>]) -> Vec<u8> {
        if entries.len() <= 23 {
            definite(entries)
        } else {
            indefinite(entries)
        }
    }

    fn committee_of(members: &[u8]) -> Vec<u8> {
        [&[0x82][..], members, &[0xd8, 0x1e, 0x82, 2, 3]].concat()
    }

    /// Read `map` with the `which`-th of the three readers. All of the bytes must be read, and
    /// the number of entries is returned.
    fn read_whole(which: usize, map: &[u8]) -> Result<usize, String> {
        let (count, read, len) = if which == 2 {
            let bytes = committee_of(map);
            let (committee, read) = decode_committee(&bytes).map_err(|e| e.to_string())?;
            (committee.members.len(), read, bytes.len())
        } else {
            let mut r = Reader::new(map);
            let count = if which == 0 {
                decode_credential_vote_map(&mut r).map(|v| v.len())
            } else {
                decode_pool_vote_map(&mut r).map(|v| v.len())
            };
            (count.map_err(|e| e.to_string())?, r.position(), map.len())
        };
        if read != len {
            return Err(format!("read {read} of {len} bytes"));
        }
        Ok(count)
    }

    /// Votes and committee members are read whole and in order, in the form cardano-ledger
    /// writes for their number and in the other form, which its decoder takes too.
    #[test]
    fn votes_and_members_are_read_in_both_forms_of_a_map() {
        for n in [0, 1, 22, 23, 24, 25, 255, 256, 300] {
            let votes = [HaskellVote::No, HaskellVote::Yes, HaskellVote::Abstain];
            let vote = |i: usize| votes[i % 3];
            let [by_credential, by_pool, members] = entries(n);
            assert_eq!(encode_map(&by_pool)[0] == 0xbf, n > 23);
            for form in [encode_map, definite, indefinite] {
                let bytes = form(&by_credential);
                let mut r = Reader::new(&bytes);
                assert_eq!(
                    decode_credential_vote_map(&mut r).unwrap(),
                    (0..n)
                        .map(|i| (credential(i, n), vote(i)))
                        .collect::<Vec<_>>(),
                    "{n} votes by credential"
                );
                assert_eq!(r.position(), bytes.len());

                let bytes = form(&by_pool);
                let mut r = Reader::new(&bytes);
                assert_eq!(
                    decode_pool_vote_map(&mut r).unwrap(),
                    (0..n).map(|i| (hash(i), vote(i))).collect::<Vec<_>>(),
                    "{n} votes by pool"
                );
                assert_eq!(r.position(), bytes.len());

                let bytes = committee_of(&form(&members));
                let (committee, read) = decode_committee(&bytes).unwrap();
                assert_eq!(
                    committee.members,
                    (0..n)
                        .map(|i| (credential(i, n), 500 + i as u64))
                        .collect::<Vec<_>>(),
                    "{n} members"
                );
                assert_eq!(committee.threshold, (2, 3));
                assert_eq!(read, bytes.len());
            }
        }
    }

    /// A map without its end, with an end in the wrong place, or with another number of
    /// entries than it declares is refused.
    #[test]
    fn a_map_with_a_missing_or_wrong_end_is_refused() {
        for n in [1, 23, 24, 300] {
            for (which, entries) in entries(n).iter().enumerate() {
                assert_eq!(read_whole(which, &indefinite(entries)), Ok(n));
                assert_eq!(read_whole(which, &definite(entries)), Ok(n));

                let body = entries.concat();
                let value = if which == 2 { 3 } else { 1 };
                let bad = [
                    // No break: for the committee, its threshold follows.
                    [&[0xbf][..], &body].concat(),
                    // Another "simple" value in the place of the break.
                    [&[0xbf][..], &body, &[0xf6]].concat(),
                    // The break in the place of the last value.
                    [&[0xbf][..], &body[..body.len() - value], &[0xff]].concat(),
                    // Two breaks, and a break after a definite map.
                    [&[0xbf][..], &body, &[0xff, 0xff]].concat(),
                    [&definite(entries)[..], &[0xff]].concat(),
                    // One entry more and one entry less than declared.
                    [head(5, n + 1), body.clone()].concat(),
                    [head(5, n - 1), body.clone()].concat(),
                    // An array.
                    [&[0x9f][..], &body, &[0xff]].concat(),
                ];
                for (i, bytes) in bad.iter().enumerate() {
                    assert!(read_whole(which, bytes).is_err(), "{which}, {n}, {i}");
                }
                // Cut short anywhere. A committee has its threshold after the map.
                if which < 2 {
                    let whole = indefinite(entries);
                    for end in 0..whole.len() {
                        assert!(
                            read_whole(which, &whole[..end]).is_err(),
                            "{which}, {n}, {end}"
                        );
                    }
                }
            }
        }
    }

    /// From version 9 on `decodeMap` refuses a repeated key, also with the same value.
    #[test]
    fn a_repeated_key_is_refused_in_both_forms() {
        for n in [2, 23, 24, 300] {
            for (which, mut entries) in entries(n).into_iter().enumerate() {
                entries[n - 1] = entries[0].clone();
                for form in [definite, indefinite] {
                    let error = read_whole(which, &form(&entries)).unwrap_err();
                    let want = format!("{n} entries with {} different keys", n - 1);
                    assert!(error.contains(&want), "{which}, {n}: {error}");
                }
            }
        }
    }

    /// The same bound holds for a declared count and for entries as they come.
    #[test]
    fn a_map_with_more_entries_than_the_bound_is_refused_in_both_forms() {
        let read = |bytes: &[u8]| {
            let mut r = Reader::new(bytes);
            read_bounded_map(&mut r, "test", 30, |r| Ok((r.read_uint()?, r.read_uint()?)))
                .map(|entries| entries.len())
        };
        for form in [definite, indefinite] {
            let entries: Vec<_> = (0..31).map(|i| [head(0, i), vec![0]].concat()).collect();
            assert_eq!(read(&form(&entries[..30])).unwrap(), 30);
            assert!(read(&form(&entries)).is_err());
        }

        let member = |i| [credential_bytes((0, hash(i))), vec![7]].concat();
        let members: Vec<_> = (0..=MAX_COMMITTEE_MEMBERS).map(member).collect();
        for form in [definite, indefinite] {
            assert_eq!(
                read_whole(2, &form(&members[1..])),
                Ok(MAX_COMMITTEE_MEMBERS)
            );
            assert!(read_whole(2, &form(&members)).is_err());
        }
    }

    /// `Credential` has the tags 0 and 1. 256 is not 0.
    #[test]
    fn a_credential_with_another_tag_is_refused() {
        for tag in [&[0x02][..], &[0x19, 0x01, 0x00]] {
            let entry = [&[0x82][..], tag, &[0x58, 0x1c], &[7; 28], &[1]].concat();
            for which in [0, 2] {
                assert!(read_whole(which, &definite(std::slice::from_ref(&entry))).is_err());
            }
        }
    }

    /// Build `array(1) [ array(2) [ bytes(32), uint ] ]` — a `SJust GovPurposeId`.
    fn sjust(fill: u8, index: u8) -> Vec<u8> {
        let mut v = vec![0x81, 0x82, 0x58, 0x20];
        v.extend_from_slice(&[fill; 32]);
        v.push(index); // small uint, 0..=23
        v
    }

    /// `array(0)` — `SNothing`.
    const SNOTHING: [u8; 1] = [0x80];

    /// `Proposals = array(2) [ GovRelation StrictMaybe (array(4)), omap ]`.
    fn proposals_cbor(roots: [Option<(u8, u8)>; 4], omap: &[u8]) -> Vec<u8> {
        let mut v = vec![0x82, 0x84];
        for r in roots {
            match r {
                None => v.extend_from_slice(&SNOTHING),
                Some((fill, idx)) => v.extend_from_slice(&sjust(fill, idx)),
            }
        }
        v.extend_from_slice(omap);
        v
    }

    /// #898 — the four `GovRelation` roots must land in the right fields.
    ///
    /// Canonical order (`Cardano.Ledger.Conway.Governance.Procedures.hs`):
    /// ```haskell
    /// encCBOR govPurpose@(GovRelation _ _ _ _) =
    ///   let GovRelation {..} = govPurpose
    ///    in encodeListLen 4
    ///         <> encCBOR grPParamUpdate    -- [0]
    ///         <> encCBOR grHardFork        -- [1]
    ///         <> encCBOR grCommittee       -- [2]
    ///         <> encCBOR grConstitution    -- [3]
    /// ```
    ///
    /// Every root gets a distinct fill byte and index so a transposition of any
    /// two positions fails this test. A wrong order is strictly worse than the
    /// pre-fix `None`: it would make the GOV rule accept proposals chaining onto
    /// the wrong purpose's root.
    #[test]
    fn govrelation_roots_decode_in_canonical_field_order() {
        let cbor = proposals_cbor(
            [
                Some((0x11, 1)), // grPParamUpdate
                Some((0x22, 2)), // grHardFork
                Some((0x33, 3)), // grCommittee
                Some((0x44, 4)), // grConstitution
            ],
            &[0x80], // empty omap
        );
        let p = decode_proposals_with_roots(&cbor).expect("decode");
        assert!(p.actions.is_empty(), "omap was empty");

        let got = |o: &Option<HaskellGovActionId>| {
            o.as_ref()
                .map(|i| (i.tx_hash.as_bytes()[0], i.index))
                .expect("root must be present")
        };
        assert_eq!(
            got(&p.roots.pparam_update),
            (0x11, 1),
            "grPParamUpdate is [0]"
        );
        assert_eq!(got(&p.roots.hard_fork), (0x22, 2), "grHardFork is [1]");
        assert_eq!(got(&p.roots.committee), (0x33, 3), "grCommittee is [2]");
        assert_eq!(
            got(&p.roots.constitution),
            (0x44, 4),
            "grConstitution is [3]"
        );
    }

    /// `SNothing` (`array(0)`) decodes to `None`, and mixes correctly with
    /// `SJust` siblings — the real preview snapshot has exactly this shape
    /// (a committee root present, others absent or present independently).
    #[test]
    fn govrelation_roots_handle_snothing_per_position() {
        let cbor = proposals_cbor([None, None, Some((0xab, 7)), None], &[0x80]);
        let p = decode_proposals_with_roots(&cbor).expect("decode");
        assert_eq!(p.roots.pparam_update, None);
        assert_eq!(p.roots.hard_fork, None);
        assert_eq!(
            p.roots
                .committee
                .as_ref()
                .map(|i| (i.tx_hash.as_bytes()[0], i.index)),
            Some((0xab, 7)),
            "only grCommittee is SJust"
        );
        assert_eq!(p.roots.constitution, None);
    }

    /// A `StrictMaybe` may only be `array(0)` or `array(1)`; anything else is a
    /// malformed snapshot and must be rejected rather than silently skipped.
    #[test]
    fn govrelation_root_rejects_malformed_strict_maybe() {
        // array(2) where a StrictMaybe belongs.
        let mut cbor = vec![0x82, 0x84, 0x82, 0x00, 0x00];
        cbor.extend_from_slice(&SNOTHING);
        cbor.extend_from_slice(&SNOTHING);
        cbor.extend_from_slice(&SNOTHING);
        cbor.push(0x80);
        let err = decode_proposals_with_roots(&cbor).expect_err("must reject array(2)");
        let msg = err.to_string();
        assert!(
            msg.contains("grPParamUpdate") && msg.contains("StrictMaybe"),
            "error must name the offending field: {msg}"
        );
    }

    /// All-`SNothing` roots with an empty omap is the legitimate shape for a
    /// chain that has never enacted anything (e.g. a fresh devnet).
    #[test]
    fn all_snothing_roots_decode_to_an_empty_proposals_set() {
        let p = decode_proposals_with_roots(&proposals_cbor([None; 4], &[0x80])).expect("decode");
        assert!(p.actions.is_empty());
        assert_eq!(p.roots, HaskellGovRoots::default());
    }
}
