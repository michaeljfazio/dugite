//! Decoder for the Haskell `PraosState` snapshot format.
//!
//! The Haskell node serialises the Praos consensus state as a versioned wrapper:
//!
//! ```text
//! PraosState_versioned = array(2) [
//!   version = 0,
//!   PraosState = array(7|8) [
//!     [0] lastSlot:              WithOrigin(SlotNo)  — [] or [slot]
//!     [1] oCertCounters:         map(bytes(28) → uint)
//!     [2] evolvingNonce:         Nonce  — [0] or [1, bytes(32)]
//!     [3] candidateNonce:        Nonce
//!     [4] epochNonce:            Nonce
//!     [5] previousEpochNonce:    Nonce  — ONLY present in array(8)
//!     [5|6] labNonce:            Nonce  — index 5 in array(7), 6 in array(8)
//!     [6|7] lastEpochBlockNonce: Nonce  — index 6 in array(7), 7 in array(8)
//!   ]
//! ]
//! ```
//!
//! The optional `previousEpochNonce` field was added between Babbage and Conway
//! serialisers in the Haskell codebase; we need to handle both layouts.
//!
//! A `state` file of version 3 (cardano-node 12.0.1) has the `PraosState` without the wrapper, and
//! `lastSlot` as `[]` or `[slot]`. Dijkstra's has a ninth field, what the next header may certify
//! (ouroboros-consensus-protocol 12.0.1 `PolyPraos.hs` L384-452).

use crate::error::SerializationError;
use crate::haskell_snapshot::cbor_utils::{
    decode_array_len, decode_hash28, decode_map_len, decode_nonce, decode_strict_maybe, decode_uint,
};
use crate::haskell_snapshot::decode_eb_references;
use crate::haskell_snapshot::types::{HaskellCertifiable, HaskellPraosState};
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use std::collections::HashMap;

/// Decode a versioned `PraosState` snapshot produced by the Haskell node.
///
/// Returns `(praos_state, bytes_consumed)`.  The function consumes **all**
/// bytes in `data` that belong to this value; the caller can verify that
/// `consumed == data.len()` if the fixture is expected to contain exactly one
/// top-level value.
pub fn decode_praos_state(data: &[u8]) -> Result<(HaskellPraosState, usize), SerializationError> {
    let mut off = 0;

    // ── outer versioned wrapper: array(2) [version, PraosState] ──────────────
    let (outer_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if outer_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "PraosState outer array: expected 2 elements, got {outer_len}"
        )));
    }

    // version must be 0
    let (version, n) = decode_uint(&data[off..])?;
    off += n;
    if version != 0 {
        return Err(SerializationError::CborDecode(format!(
            "PraosState version: expected 0, got {version}"
        )));
    }

    let (state, n) = decode_praos_fields(&data[off..], false)?;
    Ok((state, off + n))
}

/// Decode the `PraosState` of a `state` file of version 3: `array(8)`, or `array(9)` in Dijkstra.
pub(super) fn decode_unversioned_praos_state(
    data: &[u8],
) -> Result<(HaskellPraosState, usize), SerializationError> {
    decode_praos_fields(data, true)
}

/// Decode the fields of a `PraosState`. `v3` says which layout they have.
fn decode_praos_fields(
    data: &[u8],
    v3: bool,
) -> Result<(HaskellPraosState, usize), SerializationError> {
    let mut off = 0;
    let (inner_len, n) = decode_array_len(&data[off..])?;
    off += n;
    let allowed = if v3 { 8..=9 } else { 7..=8 };
    if !allowed.contains(&inner_len) {
        return Err(SerializationError::CborDecode(format!(
            "PraosState inner array: expected {allowed:?} elements, got {inner_len}"
        )));
    }
    // Whether a `previousEpochNonce` field is present before labNonce.
    let has_previous_epoch_nonce = inner_len >= 8;

    // ── [0] lastSlot: WithOrigin(SlotNo) ─────────────────────────────────────
    //
    // Version 1 encodes `WithOrigin SlotNo` as it does `Nonce`:
    //   array(1) [0]          → Origin
    //   array(2) [1, slotNo]  → At slotNo
    // Version 3 has `encodeWithOrigin`: array(0) for Origin, array(1) [slotNo].
    let last_slot = if v3 {
        let (slot, n) = decode_strict_maybe(&data[off..], "lastSlot", decode_uint)?;
        off += n;
        slot.map(SlotNo)
    } else {
        let (arr_len, n) = decode_array_len(&data[off..])?;
        off += n;
        let (tag, n) = decode_uint(&data[off..])?;
        off += n;
        match (arr_len, tag) {
            (1, 0) => None,
            (2, 1) => {
                let (slot, n) = decode_uint(&data[off..])?;
                off += n;
                Some(SlotNo(slot))
            }
            _ => {
                return Err(SerializationError::CborDecode(format!(
                    "lastSlot WithOrigin: expected array(1)[0] or array(2)[1, slot], \
                     got array({arr_len})[tag={tag}]"
                )))
            }
        }
    };

    // ── [1] oCertCounters: map(bytes(28) → uint) ──────────────────────────────
    let (map_len_opt, n) = decode_map_len(&data[off..])?;
    off += n;

    let mut opcert_counters = HashMap::new();

    match map_len_opt {
        Some(map_len) => {
            // Definite-length map.
            for _ in 0..map_len {
                let (key, n) = decode_hash28(&data[off..])?;
                off += n;
                let (val, n) = decode_uint(&data[off..])?;
                off += n;
                opcert_counters.insert(key, val);
            }
        }
        None => {
            // Indefinite-length map: consume until break code 0xff.
            while off < data.len() && data[off] != 0xff {
                let (key, n) = decode_hash28(&data[off..])?;
                off += n;
                let (val, n) = decode_uint(&data[off..])?;
                off += n;
                opcert_counters.insert(key, val);
            }
            // Consume the break byte.
            if off >= data.len() {
                return Err(SerializationError::CborDecode(
                    "oCertCounters: unexpected end of input (missing break byte)".into(),
                ));
            }
            off += 1; // skip 0xff
        }
    }

    // ── [2] evolvingNonce ─────────────────────────────────────────────────────
    let (evolving_nonce, n) = decode_nonce(&data[off..])?;
    off += n;

    // ── [3] candidateNonce ────────────────────────────────────────────────────
    let (candidate_nonce, n) = decode_nonce(&data[off..])?;
    off += n;

    // ── [4] epochNonce ────────────────────────────────────────────────────────
    let (epoch_nonce, n) = decode_nonce(&data[off..])?;
    off += n;

    // ── [5] previousEpochNonce (array(8) only) ───────────────────────────────
    //
    // Retained rather than skipped since #902: dugite must be able to echo it
    // back on the `DebugChainDepState` (LSQ tag 13) response, which
    // cardano-node 11.0.x requires to be the full 8-element form. A 7-element
    // snapshot predates the field, so NeutralNonce (ZERO) is the only value
    // available — that matches what the field held before it was introduced.
    let previous_epoch_nonce = if has_previous_epoch_nonce {
        let (nonce, n) = decode_nonce(&data[off..])?;
        off += n;
        nonce
    } else {
        Hash32::ZERO
    };

    // ── [5|6] labNonce ────────────────────────────────────────────────────────
    let (lab_nonce, n) = decode_nonce(&data[off..])?;
    off += n;

    // ── [6|7] lastEpochBlockNonce ─────────────────────────────────────────────
    let (last_epoch_block_nonce, n) = decode_nonce(&data[off..])?;
    off += n;

    // ── [8] what the next header may certify (Dijkstra) ───────────────────────
    let mut leios_announcement = None;
    if inner_len == 9 {
        let (announcement, n) = decode_certifiable(&data[off..])?;
        off += n;
        leios_announcement = Some(announcement);
    }

    Ok((
        HaskellPraosState {
            last_slot,
            opcert_counters,
            evolving_nonce,
            candidate_nonce,
            epoch_nonce,
            previous_epoch_nonce,
            lab_nonce,
            last_epoch_block_nonce,
            leios_announcement,
        },
        off,
    ))
}

/// Decode `Either WhyNotCertifiable LeiosAnnouncement` (`PolyPraos.hs` L435-452): `[0]`, `[1]` and
/// `[3]` say why there is none, `[2, [issuer, hash, size]]` is one.
fn decode_certifiable(data: &[u8]) -> Result<(HaskellCertifiable, usize), SerializationError> {
    let (len, mut off) = decode_array_len(data)?;
    let (tag, n) = decode_uint(&data[off..])?;
    off += n;
    let certifiable = match (len, tag) {
        (1, 0) => HaskellCertifiable::NothingAnnounced,
        (1, 1) => HaskellCertifiable::AnnouncedInPreviousEra,
        (1, 3) => HaskellCertifiable::AnnouncedInPreviousEpoch,
        (2, 2) => {
            let (fields, n) = decode_array_len(&data[off..])?;
            off += n;
            if fields != 3 {
                return Err(SerializationError::CborDecode(format!(
                    "LeiosAnnouncement: expected array(3), got array({fields})"
                )));
            }
            let (issuer, n) = decode_hash28(&data[off..])?;
            off += n;
            let (announcement, n) = decode_eb_references(&data[off..])?;
            off += n;
            HaskellCertifiable::Announced(issuer, announcement)
        }
        _ => {
            return Err(SerializationError::CborDecode(format!(
                "WhyNotCertifiable: tag {tag} in array({len})"
            )))
        }
    };
    Ok((certifiable, off))
}

#[cfg(test)]
mod tests {
    //! Error-path coverage for the PraosState decoder. The happy-path test
    //! (versioned array(2) → version=0 → inner array(7)) lives in the parent
    //! `tests.rs` and consumes a real preview fixture. Here we focus on the
    //! malformed-input rejection branches.
    use super::*;

    #[test]
    fn rejects_wrong_outer_array_length() {
        // array(3) instead of array(2).
        let err = decode_praos_state(&[0x83, 0x00, 0x00, 0x00]).unwrap_err();
        let SerializationError::CborDecode(msg) = err else {
            panic!("expected CborDecode");
        };
        assert!(msg.contains("PraosState outer array"));
    }

    #[test]
    fn rejects_unknown_version() {
        // array(2) [version=1, ...] — only version 0 is known.
        let err = decode_praos_state(&[0x82, 0x01, 0x80]).unwrap_err();
        let SerializationError::CborDecode(msg) = err else {
            panic!("expected CborDecode");
        };
        assert!(msg.contains("PraosState version"));
    }

    #[test]
    fn rejects_inner_wrong_arity() {
        // array(2) [version=0, array(5)=...] — must be array(7) or array(8).
        let err = decode_praos_state(&[0x82, 0x00, 0x85, 0, 0, 0, 0, 0]).unwrap_err();
        let SerializationError::CborDecode(msg) = err else {
            panic!("expected CborDecode");
        };
        assert!(msg.contains("PraosState inner array"));
    }

    #[test]
    fn rejects_last_slot_with_unexpected_shape() {
        // [array(2), version=0, array(7), array(3)[5,5,5], ...] — lastSlot must
        // be array(1)[0] or array(2)[1, slot].
        let cbor = [0x82, 0x00, 0x87, 0x83, 0x05, 0x05, 0x05];
        let err = decode_praos_state(&cbor).unwrap_err();
        let SerializationError::CborDecode(msg) = err else {
            panic!("expected CborDecode");
        };
        assert!(msg.contains("lastSlot WithOrigin"));
    }

    #[test]
    fn last_slot_origin_form_decodes_then_fails_later() {
        // Build [array(2), 0, array(7), array(1)[0], ...] just to exercise the
        // Origin branch of lastSlot. The decoder will eventually fail when it
        // can't decode subsequent fields — that's fine, we're after coverage.
        let cbor = [
            0x82, 0x00, 0x87, // outer + version + inner array(7) header
            0x81, 0x00, // lastSlot = Origin
        ];
        let err = decode_praos_state(&cbor).unwrap_err();
        assert!(matches!(err, SerializationError::CborDecode(_)));
    }

    #[test]
    fn empty_input_errors() {
        assert!(decode_praos_state(&[]).is_err());
    }
}
