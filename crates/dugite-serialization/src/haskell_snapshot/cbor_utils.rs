//! Low-level CBOR decoding utilities for Haskell ledger state snapshots.
//!
//! These functions consume CBOR bytes and return `(decoded_value, bytes_consumed)`.
//! They follow the existing pattern in `crate::cbor` but add array/map/rational
//! decoders needed for the Haskell ExtLedgerState format.

use super::types::HaskellBlsKey;
use crate::error::SerializationError;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::PoolBlsKey;

/// Decode a CBOR unsigned integer (major type 0).
pub fn decode_uint(data: &[u8]) -> Result<(u64, usize), SerializationError> {
    if data.is_empty() {
        return Err(SerializationError::CborDecode("empty input".into()));
    }
    let major = data[0] >> 5;
    let info = data[0] & 0x1f;
    if major != 0 {
        return Err(SerializationError::CborDecode(format!(
            "expected uint (major 0), got major {major} at byte {:#04x}",
            data[0]
        )));
    }
    decode_uint_info(data, info)
}

/// Decode a CBOR integer that could be unsigned (major 0) or negative (major 1). One outside
/// the 64 bits of an `i64` is refused, not cut.
pub fn decode_int(data: &[u8]) -> Result<(i64, usize), SerializationError> {
    if data.is_empty() {
        return Err(SerializationError::CborDecode("empty input".into()));
    }
    let major = data[0] >> 5;
    let info = data[0] & 0x1f;
    match major {
        0 => {
            let (v, n) = decode_uint_info(data, info)?;
            Ok((int64(v)?, n))
        }
        1 => {
            let (v, n) = decode_uint_info(data, info)?;
            Ok((-1 - int64(v)?, n))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "expected int, got major {major}"
        ))),
    }
}

fn int64(v: u64) -> Result<i64, SerializationError> {
    i64::try_from(v).map_err(|_| {
        SerializationError::CborDecode(format!("integer of the size {v} is outside 64 signed bits"))
    })
}

/// Internal: decode the integer value given the already-checked major type byte and
/// `info` bits. `data` must still point at the initial header byte.
fn decode_uint_info(data: &[u8], info: u8) -> Result<(u64, usize), SerializationError> {
    match info {
        0..=23 => Ok((info as u64, 1)),
        24 => {
            if data.len() < 2 {
                return Err(eof());
            }
            Ok((data[1] as u64, 2))
        }
        25 => {
            if data.len() < 3 {
                return Err(eof());
            }
            Ok((u16::from_be_bytes([data[1], data[2]]) as u64, 3))
        }
        26 => {
            if data.len() < 5 {
                return Err(eof());
            }
            Ok((
                u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as u64,
                5,
            ))
        }
        27 => {
            if data.len() < 9 {
                return Err(eof());
            }
            Ok((
                u64::from_be_bytes([
                    data[1], data[2], data[3], data[4], data[5], data[6], data[7], data[8],
                ]),
                9,
            ))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "invalid additional info {info}"
        ))),
    }
}

/// Decode a CBOR bigint (tag 2 = positive bignum wrapping a bytestring).
/// Falls back to regular uint if no tag is present.
///
/// # D6 / audit #544 — bignum saturation replaced with hard rejection
///
/// The previous implementation silently saturated to `u64::MAX` when the bignum
/// byte string exceeded 8 bytes.  A malformed or adversarial Haskell ledger
/// snapshot could thus inject `u64::MAX` into protocol parameter fields (e.g.
/// `max_tx_ex_steps`) without any diagnostic.  We now reject such values
/// outright — a bignum of 9+ bytes cannot be represented in `u64`.
pub fn decode_bigint_or_uint(data: &[u8]) -> Result<(u64, usize), SerializationError> {
    if data.is_empty() {
        return Err(eof());
    }
    let major = data[0] >> 5;
    if major == 0 {
        return decode_uint(data);
    }
    // Tag 2 (positive bignum): 0xc2 + bytestring
    if data[0] == 0xc2 {
        let (bytes, n) = decode_bytes(&data[1..])?;
        // u64 holds at most 8 bytes.  Reject bignums that exceed u64 range
        // rather than silently saturating to u64::MAX (D6, audit #544).
        if bytes.len() > 8 {
            return Err(SerializationError::CborDecode(format!(
                "bignum too large for u64: {} bytes (max 8)",
                bytes.len()
            )));
        }
        let mut val = 0u64;
        for &b in bytes {
            val = (val << 8) | b as u64;
        }
        return Ok((val, 1 + n));
    }
    Err(SerializationError::CborDecode(format!(
        "expected uint or bigint, got {:#04x}",
        data[0]
    )))
}

/// Decode a CBOR definite-length array header, returning `(length, bytes_consumed)`.
///
/// Returns an error on indefinite-length arrays (`0x9f`).  Use
/// [`skip_cbor_value`] to skip indefinite arrays without knowing their length.
pub fn decode_array_len(data: &[u8]) -> Result<(usize, usize), SerializationError> {
    if data.is_empty() {
        return Err(eof());
    }
    let major = data[0] >> 5;
    let info = data[0] & 0x1f;
    if major != 4 {
        return Err(SerializationError::CborDecode(format!(
            "expected array (major 4), got major {major} at byte {:#04x}",
            data[0]
        )));
    }
    if info == 31 {
        return Err(SerializationError::CborDecode(
            "expected definite-length array, got indefinite (0x9f)".into(),
        ));
    }
    let (len, consumed) = decode_uint_info(data, info)?;
    Ok((len as usize, consumed))
}

/// Decode a `StrictMaybe`: `array(0)`, or `array(1)` with what `decode` reads. `what` names the
/// field in an error.
pub fn decode_strict_maybe<T>(
    data: &[u8],
    what: &str,
    decode: impl FnOnce(&[u8]) -> Result<(T, usize), SerializationError>,
) -> Result<(Option<T>, usize), SerializationError> {
    let (len, n) = decode_array_len(data)
        .map_err(|e| SerializationError::CborDecode(format!("{what}: not a StrictMaybe: {e}")))?;
    match len {
        0 => Ok((None, n)),
        1 => {
            let (value, m) = decode(&data[n..])?;
            Ok((Some(value), n + m))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "{what}: a StrictMaybe has 0 or 1 elements, got {len}"
        ))),
    }
}

/// Decode an uncompressed point of `size` bytes: a BLS public key or a proof of possession.
/// Whether it is a point of the curve is not looked at: the node that wrote the state did.
fn decode_bls_point(data: &[u8], size: usize) -> Result<(Vec<u8>, usize), SerializationError> {
    let (bytes, n) = decode_bytes(data)?;
    if bytes.len() != size {
        return Err(SerializationError::CborDecode(format!(
            "BLS point: expected {size} bytes, got {}",
            bytes.len()
        )));
    }
    Ok((bytes.to_vec(), n))
}

/// Decode a `StrictMaybe` BLS public key, as a `LeiosSeat` has it.
pub fn decode_optional_bls_public_key(
    data: &[u8],
    what: &str,
) -> Result<(Option<Vec<u8>>, usize), SerializationError> {
    decode_strict_maybe(data, what, |d| {
        decode_bls_point(d, PoolBlsKey::PUBLIC_KEY_SIZE)
    })
}

/// Decode a `StrictMaybe BlsKeyState`, `spsBlsKey` or `spssBlsKey`: the public key and the epoch
/// of its registration (cardano-ledger-core 12.0.1 `State/StakePool.hs` L611-623).
pub fn decode_optional_bls_key_state(
    data: &[u8],
    what: &str,
) -> Result<(Option<HaskellBlsKey>, usize), SerializationError> {
    decode_strict_maybe(data, what, |d| {
        let mut off = expect_pair(d, "BlsKeyState")?;
        let (public_key, n) = decode_bls_point(&d[off..], PoolBlsKey::PUBLIC_KEY_SIZE)?;
        off += n;
        let (epoch, n) = decode_uint(&d[off..])?;
        off += n;
        let key = HaskellBlsKey::State {
            public_key,
            registered_in: EpochNo(epoch),
        };
        Ok((key, off))
    })
}

/// Decode a `BlsKey`, `sppBlsKey` of future pool parameters: the public key and the proof of
/// possession (cardano-ledger-core 12.0.1 `State/StakePool.hs` L584-594).
pub fn decode_bls_key(data: &[u8]) -> Result<(HaskellBlsKey, usize), SerializationError> {
    let mut off = expect_pair(data, "BlsKey")?;
    let (public_key, n) = decode_bls_point(&data[off..], PoolBlsKey::PUBLIC_KEY_SIZE)?;
    off += n;
    let (possession_proof, n) = decode_bls_point(&data[off..], PoolBlsKey::POSSESSION_PROOF_SIZE)?;
    off += n;
    let key = PoolBlsKey {
        public_key,
        possession_proof,
    };
    Ok((HaskellBlsKey::Certified(key), off))
}

/// Read the header of an `array(2)`.
fn expect_pair(data: &[u8], what: &str) -> Result<usize, SerializationError> {
    match decode_array_len(data)? {
        (2, n) => Ok(n),
        (len, _) => Err(SerializationError::CborDecode(format!(
            "{what}: expected array(2), got array({len})"
        ))),
    }
}

/// Decode a CBOR map header, returning `(Some(length), bytes_consumed)` for a
/// definite-length map or `(None, 1)` for an indefinite-length map.
pub fn decode_map_len(data: &[u8]) -> Result<(Option<usize>, usize), SerializationError> {
    if data.is_empty() {
        return Err(eof());
    }
    let major = data[0] >> 5;
    let info = data[0] & 0x1f;
    if major != 5 {
        return Err(SerializationError::CborDecode(format!(
            "expected map (major 5), got major {major} at byte {:#04x}",
            data[0]
        )));
    }
    // Indefinite-length map
    if info == 31 {
        return Ok((None, 1));
    }
    let (len, consumed) = decode_uint_info(data, info)?;
    Ok((Some(len as usize), consumed))
}

/// Decode a CBOR byte string, returning `(&[u8], bytes_consumed)`.
pub fn decode_bytes(data: &[u8]) -> Result<(&[u8], usize), SerializationError> {
    if data.is_empty() {
        return Err(eof());
    }
    let major = data[0] >> 5;
    let info = data[0] & 0x1f;
    if major != 2 {
        return Err(SerializationError::CborDecode(format!(
            "expected bytes (major 2), got major {major} at byte {:#04x}",
            data[0]
        )));
    }
    let (len, hdr) = decode_uint_info(data, info)?;
    let len = len as usize;
    if data.len() < hdr + len {
        return Err(eof());
    }
    Ok((&data[hdr..hdr + len], hdr + len))
}

/// The length, with its header, of the CBOR byte string that `data` starts with, whose
/// content may be longer than `data`. `None` when `data` does not start with the header of
/// one.
pub(crate) fn byte_string_len(data: &[u8]) -> Option<usize> {
    let first = *data.first()?;
    if first >> 5 != 2 {
        return None;
    }
    let (len, header) = decode_uint_info(data, first & 0x1f).ok()?;
    usize::try_from(len).ok()?.checked_add(header)
}

/// Decode a CBOR text string, returning `(&str, bytes_consumed)`.
pub fn decode_text(data: &[u8]) -> Result<(&str, usize), SerializationError> {
    if data.is_empty() {
        return Err(eof());
    }
    let major = data[0] >> 5;
    let info = data[0] & 0x1f;
    if major != 3 {
        return Err(SerializationError::CborDecode(format!(
            "expected text (major 3), got major {major}",
        )));
    }
    let (len, hdr) = decode_uint_info(data, info)?;
    let len = len as usize;
    if data.len() < hdr + len {
        return Err(eof());
    }
    let s = std::str::from_utf8(&data[hdr..hdr + len])
        .map_err(|e| SerializationError::CborDecode(format!("invalid utf8: {e}")))?;
    Ok((s, hdr + len))
}

/// Decode a 28-byte CBOR bytestring into a `Hash28`.
pub fn decode_hash28(data: &[u8]) -> Result<(Hash28, usize), SerializationError> {
    let (bytes, n) = decode_bytes(data)?;
    if bytes.len() != 28 {
        return Err(SerializationError::InvalidLength {
            expected: 28,
            got: bytes.len(),
        });
    }
    Ok((Hash28::from_bytes(bytes.try_into().unwrap()), n))
}

/// Decode a 32-byte CBOR bytestring into a `Hash32`.
pub fn decode_hash32(data: &[u8]) -> Result<(Hash32, usize), SerializationError> {
    let (bytes, n) = decode_bytes(data)?;
    if bytes.len() != 32 {
        // Diagnostic: log the surrounding CBOR header so we can see what was
        // actually presented when the decoder hits a 28-byte field where it
        // expected a 32-byte one (issue #504). The header bytes pin the exact
        // CBOR major-type / length encoding the caller passed in.
        let preview_len = data.len().min(16);
        let preview = hex::encode(&data[..preview_len]);
        tracing::warn!(
            got = bytes.len(),
            data_len = data.len(),
            header_hex = %preview,
            "decode_hash32 received non-32 bytestring"
        );
        return Err(SerializationError::InvalidLength {
            expected: 32,
            got: bytes.len(),
        });
    }
    Ok((Hash32::from_bytes(bytes.try_into().unwrap()), n))
}

/// Decode a Haskell `Nonce`:
/// - `[0]` → `NeutralNonce` mapped to the zero `Hash32`
/// - `[1, bytes(32)]` → `Nonce` carrying the 32-byte hash
pub fn decode_nonce(data: &[u8]) -> Result<(Hash32, usize), SerializationError> {
    let (arr_len, mut off) = decode_array_len(data)?;
    let (tag, n) = decode_uint(&data[off..])?;
    off += n;
    match (arr_len, tag) {
        (1, 0) => Ok((Hash32::ZERO, off)),
        (2, 1) => {
            let (hash, n) = decode_hash32(&data[off..])?;
            off += n;
            Ok((hash, off))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "invalid nonce: array({arr_len}), tag {tag}"
        ))),
    }
}

/// Decode a Haskell `Credential`:
/// - `[0, bytes(28)]` → KeyHash
/// - `[1, bytes(28)]` → ScriptHash
///
/// Any other tag is refused, as cardano-ledger 8af7a3a915 does (`Credential.hs` L327-343).
///
/// Returns `((tag, hash28), bytes_consumed)`.
pub fn decode_credential(data: &[u8]) -> Result<((u8, Hash28), usize), SerializationError> {
    let (arr_len, mut off) = decode_array_len(data)?;
    if arr_len != 2 {
        return Err(SerializationError::InvalidLength {
            expected: 2,
            got: arr_len,
        });
    }
    let (tag, n) = decode_uint(&data[off..])?;
    off += n;
    let tag = match tag {
        0 => 0,
        1 => 1,
        other => {
            return Err(SerializationError::CborDecode(format!(
                "credential: unknown tag {other}"
            )))
        }
    };
    let (hash, n) = decode_hash28(&data[off..])?;
    off += n;
    Ok(((tag, hash), off))
}

/// Decode a raw reward address (`AccountAddress`): `bytes(29)` with the header of one.
pub(super) fn decode_reward_address(data: &[u8]) -> Result<(Vec<u8>, usize), SerializationError> {
    let (address, n) = decode_bytes(data)?;
    crate::decode::reader::check_reward_account(address)?;
    Ok((address.to_vec(), n))
}

/// Decode the port of a relay, null for none: a `Word16` (`newtype Port`, cardano-ledger
/// 8af7a3a915, `BaseTypes.hs` L700).
pub(super) fn decode_relay_port(data: &[u8]) -> Result<(Option<u16>, usize), SerializationError> {
    if let (true, n) = decode_null(data)? {
        return Ok((None, n));
    }
    let (port, n) = decode_uint(data)?;
    let port = u16::try_from(port).map_err(|_| {
        SerializationError::CborDecode(format!("relay port: {port} is above 65535"))
    })?;
    Ok((Some(port), n))
}

/// Decode the IPv4 (`N` = 4) or IPv6 (`N` = 16) address of a relay, null for none. As in
/// cardano-ledger, no other length is an address: too few bytes and bytes left over are both
/// errors (`binaryGetDecoder`, 8af7a3a915, `Binary/Decoding/DecCBOR.hs` L227-268).
pub(super) fn decode_relay_ip<const N: usize>(
    data: &[u8],
) -> Result<(Option<[u8; N]>, usize), SerializationError> {
    if let (true, n) = decode_null(data)? {
        return Ok((None, n));
    }
    let (address, n) = decode_bytes(data)?;
    let address: [u8; N] = address.try_into().map_err(|_| {
        SerializationError::CborDecode(format!(
            "relay IP address: expected {N} bytes, got {}",
            address.len()
        ))
    })?;
    Ok((Some(address), n))
}

/// Decode a Haskell `WithOrigin<T>` array header:
/// - `[]` (array of 0) → `None` (Origin)
/// - `[v]` (array of 1) → `Some(1)` — caller must then decode the inner value
///
/// Returns `(inner_element_count, bytes_of_array_header_consumed)`.
pub fn decode_with_origin_len(data: &[u8]) -> Result<(Option<usize>, usize), SerializationError> {
    let (arr_len, off) = decode_array_len(data)?;
    match arr_len {
        0 => Ok((None, off)),
        1 => Ok((Some(1), off)),
        n => Err(SerializationError::CborDecode(format!(
            "WithOrigin: expected array(0) or array(1), got array({n})"
        ))),
    }
}

/// Decode a Haskell `Rational` encoded as either:
/// - CBOR tag 30 followed by `[numerator, denominator]`, or
/// - plain `[numerator, denominator]` (no tag).
///
/// Each integer is decoded with `decode_bigint_or_uint` to handle bignum encoding.
pub fn decode_rational(data: &[u8]) -> Result<((u64, u64), usize), SerializationError> {
    let mut off = 0;
    // Skip tag 30 (0xd8 0x1e) if present
    if data.len() >= 2 && data[0] == 0xd8 && data[1] == 0x1e {
        off += 2;
    }
    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 2 {
        return Err(SerializationError::InvalidLength {
            expected: 2,
            got: arr_len,
        });
    }
    let (num, n) = decode_bigint_or_uint(&data[off..])?;
    off += n;
    let (den, n) = decode_bigint_or_uint(&data[off..])?;
    off += n;
    Ok(((num, den), off))
}

/// Check whether the next byte is CBOR null (`0xf6`).
///
/// Returns `(true, 1)` if the byte is null (consuming it), or `(false, 0)` if not
/// (leaving the cursor unchanged so the caller can decode the actual value).
pub fn decode_null(data: &[u8]) -> Result<(bool, usize), SerializationError> {
    if data.is_empty() {
        return Err(eof());
    }
    if data[0] == 0xf6 {
        Ok((true, 1))
    } else {
        Ok((false, 0))
    }
}

/// One open container on the explicit work stack of [`skip_cbor_value`].
enum SkipFrame {
    /// A definite-length container with this many items (map keys and values
    /// counted separately, a tag as one item) still to be skipped.
    Definite(u64),
    /// An indefinite-length array, map or chunked string. `at_value` is only
    /// meaningful for a map: it is `true` while the next item is a map value,
    /// the one position where a break byte is not a terminator.
    Indef { is_map: bool, at_value: bool },
}

/// Skip over any single CBOR value, returning the number of bytes consumed.
///
/// Used for fields we don't need to fully decode (e.g., NonMyopic, pulsingRewUpdate)
/// and to capture the raw span of every block, transaction body, witness set and
/// auxiliary-data value.
///
/// # Stack safety without a depth limit
///
/// The walk uses an explicit, heap-allocated work stack, so it is bounded by the
/// input length and not by the native stack. Haskell's `cborg` has no nesting
/// limit either (`decodeMetadatum` in `cardano-ledger-core` `Metadata.hs:153`
/// recurses unconditionally, and the only bound on a transaction is its size),
/// so a depth cap here is a consensus divergence: preview block 4,821,137
/// carries a valid transaction whose metadata is about 16,000 arrays deep.
/// A recursive version with a cap of 1024 (audit #544) rejected that block and
/// halted every node; the cap is gone, the stack-overflow protection is kept.
pub fn skip_cbor_value(data: &[u8]) -> Result<usize, SerializationError> {
    skip_cbor_value_impl(data, &mut false)
}

/// [`skip_cbor_value`], also reporting whether the walk met an EMPTY INDEFINITE ARRAY
/// (`9f ff`) at an item position.
///
/// `9f ff` is the one place a structural walk and the typed decoder can disagree about where a
/// value ends. Below decoder version 12 Haskell's `RecD` records read their break right after
/// the head and their fields afterwards (`9f ff <f1> <f2>`), so the structural walk sees a
/// complete empty array followed by stray siblings. A walk that never meets an empty
/// indefinite array is exact; one that does must be re-measured by the typed decoder.
///
/// The flag is returned even when the walk fails: a walk that errors in the same call that met
/// `9f ff` has still met it.
pub fn skip_cbor_value_flagged(data: &[u8]) -> (Result<usize, SerializationError>, bool) {
    let mut saw = false;
    let result = skip_cbor_value_impl(data, &mut saw);
    (result, saw)
}

fn skip_cbor_value_impl(
    data: &[u8],
    saw_empty_indefinite_array: &mut bool,
) -> Result<usize, SerializationError> {
    let mut off = 0usize;
    let mut started = false;
    let mut stack: Vec<SkipFrame> = Vec::new();
    loop {
        // Close every container that is complete at this position.
        loop {
            match stack.last() {
                Some(SkipFrame::Definite(0)) => {
                    stack.pop();
                }
                Some(SkipFrame::Indef {
                    at_value: false, ..
                }) if off < data.len() && data[off] == 0xff => {
                    off += 1;
                    stack.pop();
                }
                _ => break,
            }
        }
        if started && stack.is_empty() {
            return Ok(off);
        }
        started = true;

        let rest = &data[off.min(data.len())..];
        if rest.is_empty() {
            return Err(eof());
        }
        // This value is the next item of the enclosing container.
        match stack.last_mut() {
            Some(SkipFrame::Definite(n)) => *n -= 1,
            Some(SkipFrame::Indef {
                is_map: true,
                at_value,
            }) => *at_value = !*at_value,
            Some(SkipFrame::Indef { .. }) | None => {}
        }

        let major = rest[0] >> 5;
        let info = rest[0] & 0x1f;
        match major {
            // Unsigned or negative integer
            0 | 1 => {
                let (_, n) = decode_uint_info(rest, info)?;
                off += n;
            }
            // Byte string or text string
            2 | 3 => {
                if info == 31 {
                    // D15 / audit #544: indefinite-length chunked byte/text string
                    // (CBOR 2.2): items up to the break byte.
                    off += 1;
                    stack.push(SkipFrame::Indef {
                        is_map: false,
                        at_value: false,
                    });
                } else {
                    let hdr_len = match info {
                        0..=23 => 1usize,
                        24 => 2,
                        25 => 3,
                        26 => 5,
                        27 => 9,
                        _ => {
                            return Err(SerializationError::CborDecode(
                                "invalid string length encoding".into(),
                            ))
                        }
                    };
                    let (payload_len, _) = decode_uint_info(rest, info)?;
                    let payload_len = usize::try_from(payload_len).map_err(|_| {
                        SerializationError::CborDecode("string length encoding overflow".into())
                    })?;
                    // The declared payload must actually be present in the buffer.
                    // Without this check a consumed count past the end of `data`
                    // would leave the caller's `set_position` in an invalid state
                    // and a later `slice_from` would panic (audit #544 follow-up;
                    // fuzz-discovered).
                    let total = hdr_len.checked_add(payload_len).ok_or_else(|| {
                        SerializationError::CborDecode("string length encoding overflow".into())
                    })?;
                    if total > rest.len() {
                        return Err(eof());
                    }
                    off += total;
                }
            }
            // Array / map
            4 | 5 => {
                let is_map = major == 5;
                if info == 31 {
                    if !is_map && rest.get(1) == Some(&0xff) {
                        *saw_empty_indefinite_array = true;
                    }
                    off += 1;
                    stack.push(SkipFrame::Indef {
                        is_map,
                        at_value: false,
                    });
                } else {
                    let (count, n) = decode_uint_info(rest, info)?;
                    off += n;
                    // A map holds `count` keys and `count` values. A count this
                    // large cannot be satisfied by any buffer, so saturating is
                    // exact: the walk fails with end-of-input first.
                    stack.push(SkipFrame::Definite(if is_map {
                        count.saturating_mul(2)
                    } else {
                        count
                    }));
                }
            }
            // Tag: skip the tag header, then exactly one tagged value
            6 => {
                let (_, n) = decode_uint_info(rest, info)?;
                off += n;
                stack.push(SkipFrame::Definite(1));
            }
            // Simple values and floats
            7 => {
                let size = match info {
                    0..=23 => 1usize, // simple value (null=22, true=21, false=20, etc.)
                    24 => 2,
                    25 => 3, // float16
                    26 => 5, // float32
                    27 => 9, // float64
                    31 => 1, // break code (should not appear here, but handle gracefully)
                    _ => {
                        return Err(SerializationError::CborDecode(
                            "invalid simple/float encoding".into(),
                        ))
                    }
                };
                // Validate that the declared payload is actually present in the
                // buffer, otherwise the consumed count runs past the end.
                if size > rest.len() {
                    return Err(eof());
                }
                off += size;
            }
            _ => unreachable!("CBOR major type is 3 bits, range 0-7"),
        }
    }
}

/// Decode a CBOR array header, returning `(Some(length), bytes_consumed)` for a
/// definite-length array, or `(None, 1)` for an indefinite-length array (`0x9f`).
///
/// Use this instead of [`decode_array_len`] when the caller can handle both
/// definite and indefinite arrays.
pub fn decode_array_len_or_indef(
    data: &[u8],
) -> Result<(Option<usize>, usize), SerializationError> {
    if data.is_empty() {
        return Err(eof());
    }
    let major = data[0] >> 5;
    let info = data[0] & 0x1f;
    if major != 4 {
        return Err(SerializationError::CborDecode(format!(
            "expected array (major 4), got major {major} at byte {:#04x}",
            data[0]
        )));
    }
    if info == 31 {
        return Ok((None, 1));
    }
    let (len, consumed) = decode_uint_info(data, info)?;
    Ok((Some(len as usize), consumed))
}

/// Decode a `Set (KeyHash r)` of 28-byte hashes (pool owners) as Haskell's
/// `encodeSet` writes it, returning the hashes in wire order and the bytes
/// consumed.
///
/// cardano-ledger-binary rev 95b369053fd3, `Encoding/Encoder.hs` L479-490:
/// `encodeSet` writes `tag(258)` (PV >= 9; absent at 2 <= PV < 9) then
/// `variableListLenEncoding` (L464-467), which is a definite array up to
/// `lengthThreshold = 23` elements (L442-443) and an indefinite `9f .. ff`
/// array above it. A real ledger state with a pool of 24 or more owners
/// therefore carries the indefinite form, which a definite-only reader refuses.
///
/// The count has no limit of its own, see [`decode_seq`].
pub fn decode_hash28_set(data: &[u8]) -> Result<(Vec<Hash28>, usize), SerializationError> {
    let tag = if data.starts_with(&[0xd9, 0x01, 0x02]) {
        3
    } else {
        0
    };
    let (hashes, n) = decode_seq(&data[tag..], decode_hash28)?;
    Ok((hashes, tag + n))
}

/// Decode a Haskell `StrictSeq`/`Seq` (no set tag) as `encodeSeq` writes it,
/// returning the decoded elements in wire order and the bytes consumed.
///
/// cardano-ledger-binary rev 95b369053fd3, `Encoding/Encoder.hs` L512-518:
/// `encodeSeq` is `variableListLenEncoding` (L464-467), a definite array up to
/// `lengthThreshold = 23` elements (L442-443) and an indefinite `9f .. ff`
/// array above it. `StakePoolParams`'s `ppRelays` (`State/StakePool.hs` L470,
/// written at L724) is one, so a pool with 24 or more relays carries the
/// indefinite form, which a definite-only reader refuses.
///
/// The count has no limit of its own: what a transaction can put on the chain, or the ledger
/// rules allow, must not make the import fail (#2201). The size of the input bounds it, as
/// every element takes at least one byte, and [`list_capacity`] what is reserved in advance.
pub fn decode_seq<T>(
    data: &[u8],
    mut decode_elem: impl FnMut(&[u8]) -> Result<(T, usize), SerializationError>,
) -> Result<(Vec<T>, usize), SerializationError> {
    let (len, mut off) = decode_array_len_or_indef(data)?;
    let mut out = Vec::new();
    match len {
        Some(len) => {
            out.reserve(list_capacity(len, data.len().saturating_sub(off))?);
            for _ in 0..len {
                let (elem, n) = decode_elem(&data[off..])?;
                off += n;
                out.push(elem);
            }
        }
        None => loop {
            match data.get(off) {
                None => return Err(eof()),
                Some(0xff) => {
                    off += 1;
                    break;
                }
                Some(_) => {
                    let (elem, n) = decode_elem(&data[off..])?;
                    off += n;
                    out.push(elem);
                }
            }
        },
    }
    Ok((out, off))
}

/// State for iterating over a CBOR map, supporting both definite-length and
/// indefinite-length encodings.
///
/// Usage:
/// ```ignore
/// let (mut reader, n) = MapReader::new(data)?;
/// off += n;
/// while reader.has_next(&data[off..])? {
///     // decode key-value pair ...
///     off += consumed;
/// }
/// off += reader.finish(&data[off..])?;
/// ```
pub struct MapReader {
    remaining: Option<usize>, // None = indefinite
}

impl MapReader {
    /// Decode a CBOR map header (definite or indefinite) and return a `MapReader`.
    ///
    /// Returns `(reader, bytes_consumed_by_header)`.
    pub fn new(data: &[u8]) -> Result<(Self, usize), SerializationError> {
        let (opt_len, n) = decode_map_len(data)?;
        Ok((MapReader { remaining: opt_len }, n))
    }

    /// Check whether there is another key-value pair to read.
    ///
    /// For definite-length maps this decrements the remaining count.
    /// For indefinite maps this peeks for the break byte (0xff).
    pub fn has_next(&mut self, data: &[u8]) -> Result<bool, SerializationError> {
        match &mut self.remaining {
            Some(count) => {
                if *count == 0 {
                    Ok(false)
                } else {
                    *count -= 1;
                    Ok(true)
                }
            }
            None => {
                if data.is_empty() {
                    Err(eof())
                } else {
                    Ok(data[0] != 0xff)
                }
            }
        }
    }

    /// Consume the trailing break byte for indefinite-length maps.
    /// Returns 0 for definite-length maps, 1 for indefinite (the 0xff byte).
    pub fn finish(&self, data: &[u8]) -> Result<usize, SerializationError> {
        match self.remaining {
            Some(_) => Ok(0),
            None => {
                if data.is_empty() || data[0] != 0xff {
                    Err(SerializationError::CborDecode(
                        "expected break byte (0xff) at end of indefinite map".into(),
                    ))
                } else {
                    Ok(1)
                }
            }
        }
    }

    /// Hint for pre-allocating collections.  Returns 0 for indefinite maps.
    ///
    /// **Cap (#554):** the value is clamped to `MAP_SIZE_HINT_CAP` to
    /// prevent untrusted CBOR (corrupted snapshot, peer-controlled gov
    /// state) from forcing a huge `HashMap::with_capacity` allocation. The
    /// actual decode loop drives `has_next`, so clamping the *hint* never
    /// truncates real data — it only bounds the initial allocation.
    pub fn size_hint(&self) -> usize {
        self.remaining.unwrap_or(0).min(MAP_SIZE_HINT_CAP)
    }
}

/// Cap on the initial `HashMap::with_capacity` allocation when a CBOR map's
/// declared length is used as a size hint. The Cardano ledger snapshot
/// contains some genuinely large maps (millions of UTxOs, hundreds of
/// thousands of stake credentials), so the cap must be generous enough to
/// allow them — but it MUST exist, because the declared length comes from
/// CBOR header bytes that an attacker (e.g. via a tampered Mithril snapshot)
/// can manipulate.
///
/// 8M entries × HashMap's per-entry overhead (~48 bytes on x86_64) ≈ 384 MiB.
/// That's a realistic memory budget for the largest known maps. Anything
/// beyond that is rejected and the decoder falls back to organic growth.
pub const MAP_SIZE_HINT_CAP: usize = 8 * 1024 * 1024;

/// What to reserve for a list or map that declares `declared` entries, with `remaining` bytes
/// of input left. More entries than bytes is an error, as each takes at least one byte. The
/// rest grows as the entries come: a false count cannot ask for more memory than this.
pub fn list_capacity(declared: usize, remaining: usize) -> Result<usize, SerializationError> {
    const MAX_RESERVED: usize = 1024;
    Ok(bounded_alloc_capacity(declared, usize::MAX, remaining)?.min(MAX_RESERVED))
}

/// Compute a safe `Vec::with_capacity` value for an array whose declared
/// length came from peer-controlled / untrusted CBOR.
///
/// Caps the value at the smaller of:
///   - the declared length (the natural value),
///   - the protocol-spec `max_allowed` (or `usize::MAX` if unbounded),
///   - `remaining_bytes / MIN_BYTES_PER_ELEMENT`, since every CBOR value is
///     at least 1 byte and a declared length larger than the input cannot
///     possibly be honest.
///
/// Returns `Err` if the declared length exceeds `max_allowed`.
///
/// This is the canonical pre-flight for the systemic pattern #5 from audit
/// #548 / #554. Use it at every site where `Vec::with_capacity(arr_len)` or
/// `Vec::reserve(arr_len)` is called with `arr_len` derived from CBOR.
pub fn bounded_alloc_capacity(
    declared_len: usize,
    max_allowed: usize,
    remaining_bytes: usize,
) -> Result<usize, SerializationError> {
    if declared_len > max_allowed {
        return Err(SerializationError::CborDecode(format!(
            "declared length {declared_len} exceeds protocol-spec max {max_allowed}"
        )));
    }
    if declared_len > remaining_bytes {
        return Err(SerializationError::CborDecode(format!(
            "declared length {declared_len} exceeds remaining input bytes ({remaining_bytes})"
        )));
    }
    Ok(declared_len)
}

/// Decode a CBOR single-precision float (`0xfa` + 4 bytes, IEEE-754 big-endian).
///
/// Deliberately STRICT — half (`0xf9`) and double (`0xfb`) are rejected rather
/// than widened. Haskell `EncCBOR Float` is `Codec.CBOR.Encoding.encodeFloat`,
/// a distinct primitive from `encodeFloat16` with no value-dependent branching
/// and no shortest-form selection, so a `LogWeight` is `0xfa` at every
/// magnitude. Accepting `0xfb` here would silently absorb a
/// `Double`-encoded field from some future format change and hand the ledger a
/// value it could never have produced itself.
pub fn decode_float32(data: &[u8]) -> Result<(f32, usize), SerializationError> {
    if data.is_empty() {
        return Err(eof());
    }
    if data[0] != 0xfa {
        return Err(SerializationError::CborDecode(format!(
            "expected CBOR float32 (0xfa), got {:#04x}",
            data[0]
        )));
    }
    if data.len() < 5 {
        return Err(eof());
    }
    let bits = u32::from_be_bytes([data[1], data[2], data[3], data[4]]);
    Ok((f32::from_bits(bits), 5))
}

/// Construct an "unexpected end of input" error.
fn eof() -> SerializationError {
    SerializationError::CborDecode("unexpected end of input".into())
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    #[test]
    fn bounded_alloc_happy() {
        assert_eq!(bounded_alloc_capacity(100, 1000, 200).unwrap(), 100);
    }

    #[test]
    fn bounded_alloc_rejects_over_max() {
        let err = bounded_alloc_capacity(1001, 1000, 10_000).unwrap_err();
        assert!(format!("{err:?}").contains("exceeds protocol-spec max"));
    }

    #[test]
    fn bounded_alloc_rejects_over_remaining() {
        let err = bounded_alloc_capacity(100, 1000, 50).unwrap_err();
        assert!(format!("{err:?}").contains("exceeds remaining input bytes"));
    }

    /// A count that the input could hold is not refused, but does not reserve memory for it.
    #[test]
    fn a_declared_count_reserves_little() {
        assert_eq!(list_capacity(100, 100).unwrap(), 100);
        assert_eq!(list_capacity(1 << 31, 1 << 31).unwrap(), 1024);
        assert!(list_capacity(101, 100).is_err());
        assert!(list_capacity(usize::MAX, 100).is_err());
    }

    #[test]
    fn bounded_alloc_u64_max_class_attack_rejected() {
        // The actual attack pattern: arr_len from CBOR is usize::MAX / 8
        // (typical 64-bit Vec capacity bombs).
        let err = bounded_alloc_capacity(usize::MAX, 1000, 10).unwrap_err();
        assert!(format!("{err:?}").contains("exceeds"));
    }

    #[test]
    fn map_size_hint_capped() {
        // MapReader::size_hint shouldn't be larger than MAP_SIZE_HINT_CAP.
        let reader = MapReader {
            remaining: Some(usize::MAX),
        };
        assert_eq!(reader.size_hint(), MAP_SIZE_HINT_CAP);
    }

    #[test]
    fn map_size_hint_indefinite_returns_zero() {
        let reader = MapReader { remaining: None };
        assert_eq!(reader.size_hint(), 0);
    }

    #[test]
    fn skip_cbor_value_uint_one_byte() {
        // info<=23 path
        assert_eq!(skip_cbor_value(&[0x05]).unwrap(), 1);
    }

    #[test]
    fn skip_cbor_value_uint_info_27() {
        // info=27 path = 8 follow-on bytes.
        let bytes = [0x1b, 0, 0, 0, 0, 0, 0, 0, 42];
        assert_eq!(skip_cbor_value(&bytes).unwrap(), 9);
    }

    #[test]
    fn skip_cbor_value_negative_int() {
        // major 1 path
        assert_eq!(skip_cbor_value(&[0x37]).unwrap(), 1);
    }

    #[test]
    fn skip_cbor_value_text_short() {
        // text("ab") = 0x62 0x61 0x62
        assert_eq!(skip_cbor_value(&[0x62, b'a', b'b']).unwrap(), 3);
    }

    #[test]
    fn skip_cbor_value_bytes_info_25() {
        // bstr(info=25, len=2, val=[0xff,0xfe])
        let bytes = [0x59, 0x00, 0x02, 0xff, 0xfe];
        assert_eq!(skip_cbor_value(&bytes).unwrap(), 5);
    }

    #[test]
    fn skip_cbor_value_indef_byte_string() {
        // 0x5f (bstr-indef) + bstr(1)=0x41 0x00 + break 0xff
        let bytes = [0x5f, 0x41, 0x00, 0xff];
        assert_eq!(skip_cbor_value(&bytes).unwrap(), 4);
    }

    #[test]
    fn skip_cbor_value_indef_array() {
        // array(indef): 0x9f + 0x01 + 0xff
        let bytes = [0x9f, 0x01, 0xff];
        assert_eq!(skip_cbor_value(&bytes).unwrap(), 3);
    }

    /// The flag is set exactly when the walk meets an empty INDEFINITE ARRAY at an item
    /// position, the one shape a `RecD` record in its `9f ff <fields>` form takes: not for a
    /// non-empty indefinite array, an empty definite one, an empty indefinite map or
    /// byte string, nor for the bytes `9f ff` inside a byte string.
    #[test]
    fn skip_cbor_value_flagged_reports_only_empty_indefinite_arrays() {
        let flagged = |b: &[u8]| {
            let (r, f) = skip_cbor_value_flagged(b);
            (r.unwrap(), f)
        };
        // the flag survives a walk that then fails
        assert!(skip_cbor_value_flagged(&[0x82, 0x9f, 0xff]).1);
        assert!(skip_cbor_value_flagged(&[0x82, 0x9f, 0xff]).0.is_err());
        assert_eq!(flagged(&[0x9f, 0xff]), (2, true));
        // nested, as a map value and as an array element
        assert_eq!(flagged(&[0x82, 0x01, 0x9f, 0xff]), (4, true));
        assert_eq!(flagged(&[0xa1, 0x00, 0x9f, 0xff]), (4, true));
        // `9f ff <map> <list>`: the walk takes the first two bytes for a complete value
        assert_eq!(flagged(&[0x9f, 0xff, 0xa0, 0x80]), (2, true));
        assert_eq!(flagged(&[0x9f, 0x01, 0xff]), (3, false));
        assert_eq!(flagged(&[0x80]), (1, false));
        assert_eq!(flagged(&[0xbf, 0xff]), (2, false));
        assert_eq!(flagged(&[0x5f, 0xff]), (2, false));
        assert_eq!(flagged(&[0x42, 0x9f, 0xff]), (3, false));
        // the plain walker is the same walk
        assert_eq!(skip_cbor_value(&[0x9f, 0xff, 0xa0, 0x80]).unwrap(), 2);
    }

    #[test]
    fn skip_cbor_value_indef_map() {
        // map(indef): 0xbf + key/value pair + break
        let bytes = [0xbf, 0x00, 0x01, 0xff];
        assert_eq!(skip_cbor_value(&bytes).unwrap(), 4);
    }

    #[test]
    fn skip_cbor_value_tag_wraps_inner() {
        // tag(30) wrapping array(2)[1,2]: 0xd8 0x1e 0x82 0x01 0x02
        let bytes = [0xd8, 0x1e, 0x82, 0x01, 0x02];
        assert_eq!(skip_cbor_value(&bytes).unwrap(), 5);
    }

    #[test]
    fn skip_cbor_value_simple_values() {
        // null = 0xf6, true = 0xf5, false = 0xf4 — all 1-byte
        assert_eq!(skip_cbor_value(&[0xf6]).unwrap(), 1);
        assert_eq!(skip_cbor_value(&[0xf5]).unwrap(), 1);
        assert_eq!(skip_cbor_value(&[0xf4]).unwrap(), 1);
    }

    #[test]
    fn skip_cbor_value_simple_value_24() {
        // simple value with info=24, 2 bytes
        assert_eq!(skip_cbor_value(&[0xf8, 0x80]).unwrap(), 2);
    }

    #[test]
    fn skip_cbor_value_float16_32_64() {
        // float16 = 0xf9 + 2 bytes; float32 = 0xfa + 4; float64 = 0xfb + 8
        assert_eq!(skip_cbor_value(&[0xf9, 0x00, 0x00]).unwrap(), 3);
        assert_eq!(skip_cbor_value(&[0xfa, 0, 0, 0, 0]).unwrap(), 5);
        assert_eq!(skip_cbor_value(&[0xfb, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap(), 9);
    }

    #[test]
    fn skip_cbor_value_break_at_top_level() {
        // 0xff (break) skipped at top-level — handled gracefully (1 byte).
        assert_eq!(skip_cbor_value(&[0xff]).unwrap(), 1);
    }

    #[test]
    fn skip_cbor_value_empty_errors() {
        assert!(skip_cbor_value(&[]).is_err());
    }

    #[test]
    fn skip_cbor_value_rejects_truncated_string_payload() {
        // Audit #544 follow-up (fuzz-discovered): `skip_cbor_value` must
        // reject inputs whose declared CBOR length exceeds the buffer.
        // Previously it returned the claimed size and left the caller to
        // handle the truncation — that pattern leaked positions past EOF
        // and caused later `slice_from` calls to panic with out-of-range
        // indices. The new contract is "consumed <= data.len() or Err".
        //
        // bstr(info=25, len=2) claims 3 + 2 = 5 bytes; only 4 are present.
        assert!(skip_cbor_value(&[0x59, 0x00, 0x02, 0xff]).is_err());
    }

    #[test]
    fn skip_cbor_value_rejects_truncated_float_payload() {
        // Same contract for major-type 7 floats: a single `0xf9` header
        // claims 3 bytes (one header + two-byte half-float); buffer is just
        // the header.
        assert!(skip_cbor_value(&[0xf9]).is_err());
        // float32: 5 bytes claimed, only 1 present.
        assert!(skip_cbor_value(&[0xfa]).is_err());
        // float64: 9 bytes claimed, only 1 present.
        assert!(skip_cbor_value(&[0xfb]).is_err());
    }

    #[test]
    fn skip_cbor_value_rejects_unterminated_indef_array() {
        // Indefinite-length array opened with 0x9f but no 0xff terminator
        // must error, not silently report consumed-past-EOF.
        assert!(skip_cbor_value(&[0x9f]).is_err());
        assert!(skip_cbor_value(&[0x9f, 0x01]).is_err());
    }

    #[test]
    fn skip_cbor_value_rejects_unterminated_indef_map() {
        // Same for indefinite-length maps.
        assert!(skip_cbor_value(&[0xbf]).is_err());
        assert!(skip_cbor_value(&[0xbf, 0x01, 0x02]).is_err());
    }

    #[test]
    fn skip_cbor_value_truncated_string_header_errors() {
        // info=25 needs 2 follow-on bytes for the length; only 1 present.
        assert!(skip_cbor_value(&[0x59, 0x00]).is_err());
    }

    /// Audit #544 regression, kept: the input that used to overflow the stack must
    /// still not overflow it. It is no longer rejected, because Haskell accepts any
    /// depth (a valid preview transaction nests about 16,000 levels); the walk keeps
    /// its own heap stack. Runs on a 2 MiB stack, the size of a test or tokio worker.
    #[test]
    fn skip_cbor_value_deeply_nested_is_stack_safe_and_accepted() {
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                for depth in [1024usize + 16, 16_057, 100_000, 1_000_000] {
                    let mut data = vec![0x81u8; depth];
                    data.push(0x00);
                    assert_eq!(skip_cbor_value(&data).unwrap(), depth + 1, "depth {depth}");
                    // Indefinite arrays: the original fuzz shape (runs of 0x9f).
                    let mut indef = vec![0x9fu8; depth];
                    indef.extend(std::iter::repeat_n(0xffu8, depth));
                    assert_eq!(skip_cbor_value(&indef).unwrap(), 2 * depth, "depth {depth}");
                    // Truncated: an error, never a panic.
                    assert!(skip_cbor_value(&data[..data.len() - 1]).is_err());
                    assert!(skip_cbor_value(&indef[..indef.len() - 1]).is_err());
                }
            })
            .unwrap();
        handle.join().unwrap();
    }

    /// Regression for #673: a PlutusData nesting depth of 80 (real preview
    /// Babbage blocks) must be ACCEPTED, not rejected. Pre-fix limit of 64
    /// erroneously rejected legitimate on-chain data.
    #[test]
    fn skip_cbor_value_accepts_80_levels_of_nesting() {
        let depth = 80usize;
        let mut data = vec![0x81u8; depth];
        data.push(0x00);
        let consumed = skip_cbor_value(&data).expect("80 levels must be accepted post-#673");
        assert_eq!(consumed, depth + 1);
    }

    // ── decode_uint / decode_int / decode_bigint_or_uint ────────────────────

    #[test]
    fn decode_uint_truncated_info_24_errors() {
        assert!(decode_uint(&[0x18]).is_err()); // info=24 needs 1 follow-on byte
    }

    #[test]
    fn decode_uint_truncated_info_25_errors() {
        assert!(decode_uint(&[0x19, 0x00]).is_err()); // info=25 needs 2
    }

    #[test]
    fn decode_uint_truncated_info_27_errors() {
        assert!(decode_uint(&[0x1b, 0, 0, 0, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn decode_int_wrong_major_errors() {
        // bytestring (major 2)
        assert!(decode_int(&[0x40]).is_err());
    }

    #[test]
    fn decode_bigint_accepts_tag2_bignum() {
        // tag 2 + bstr(2)[0xff, 0xfe] = 0xfffe
        let (v, n) = decode_bigint_or_uint(&[0xc2, 0x42, 0xff, 0xfe]).unwrap();
        assert_eq!(v, 0xfffe);
        assert_eq!(n, 4);
    }

    #[test]
    fn decode_bigint_rejects_too_large() {
        // tag 2 + bstr(9) = 9 byte bignum > u64
        let mut cbor = vec![0xc2, 0x49];
        cbor.extend_from_slice(&[0xff; 9]);
        assert!(decode_bigint_or_uint(&cbor).is_err());
    }

    #[test]
    fn decode_bigint_rejects_other_major() {
        // text string is neither uint nor tag 2
        assert!(decode_bigint_or_uint(&[0x60]).is_err());
    }

    #[test]
    fn decode_bigint_empty_errors() {
        assert!(decode_bigint_or_uint(&[]).is_err());
    }

    // ── decode_array_len / decode_map_len / decode_bytes / decode_text ──────

    #[test]
    fn decode_array_len_rejects_indefinite() {
        assert!(decode_array_len(&[0x9f]).is_err());
    }

    #[test]
    fn decode_array_len_rejects_non_array() {
        assert!(decode_array_len(&[0x00]).is_err());
        assert!(decode_array_len(&[]).is_err());
    }

    #[test]
    fn decode_map_len_indefinite_returns_none() {
        let (len, n) = decode_map_len(&[0xbf]).unwrap();
        assert!(len.is_none());
        assert_eq!(n, 1);
    }

    #[test]
    fn decode_map_len_rejects_non_map() {
        assert!(decode_map_len(&[0x00]).is_err());
        assert!(decode_map_len(&[]).is_err());
    }

    #[test]
    fn decode_bytes_truncated_errors() {
        // bstr(3) followed by only 2 bytes
        assert!(decode_bytes(&[0x43, 0x00, 0x01]).is_err());
    }

    #[test]
    fn decode_bytes_rejects_non_bstr() {
        assert!(decode_bytes(&[0x00]).is_err());
        assert!(decode_bytes(&[]).is_err());
    }

    #[test]
    fn decode_text_invalid_utf8_errors() {
        // 0x62 = text(2), then [0xff, 0xff] — not valid utf-8.
        assert!(decode_text(&[0x62, 0xff, 0xff]).is_err());
    }

    #[test]
    fn decode_text_truncated_errors() {
        assert!(decode_text(&[0x62, b'a']).is_err());
    }

    #[test]
    fn decode_text_rejects_non_text() {
        assert!(decode_text(&[0x00]).is_err());
        assert!(decode_text(&[]).is_err());
    }

    // ── decode_hash28 / decode_hash32 ─────────────────────────────────────────

    #[test]
    fn decode_hash28_wrong_length_errors() {
        // bstr(20)
        let mut data = vec![0x54];
        data.extend_from_slice(&[0u8; 20]);
        let err = decode_hash28(&data).unwrap_err();
        assert!(matches!(
            err,
            SerializationError::InvalidLength {
                expected: 28,
                got: 20
            }
        ));
    }

    #[test]
    fn decode_hash32_wrong_length_errors() {
        let mut data = vec![0x58, 28];
        data.extend_from_slice(&[0u8; 28]);
        let err = decode_hash32(&data).unwrap_err();
        assert!(matches!(
            err,
            SerializationError::InvalidLength {
                expected: 32,
                got: 28
            }
        ));
    }

    // ── decode_nonce ─────────────────────────────────────────────────────────

    #[test]
    fn decode_nonce_neutral_is_zero_hash() {
        // array(1) [0]
        let (h, n) = decode_nonce(&[0x81, 0x00]).unwrap();
        assert_eq!(h, Hash32::ZERO);
        assert_eq!(n, 2);
    }

    #[test]
    fn decode_nonce_with_hash() {
        // array(2) [1, bstr(32)]
        let mut data = vec![0x82, 0x01, 0x58, 0x20];
        data.extend_from_slice(&[0xAB; 32]);
        let (h, _) = decode_nonce(&data).unwrap();
        assert_eq!(h.as_bytes(), &[0xAB; 32]);
    }

    #[test]
    fn decode_nonce_invalid_shape_errors() {
        // array(3) → error
        assert!(decode_nonce(&[0x83, 0x00, 0x00, 0x00]).is_err());
        // array(2) with tag 5 → error
        assert!(decode_nonce(&[0x82, 0x05, 0x00]).is_err());
    }

    // ── decode_credential ────────────────────────────────────────────────────

    #[test]
    fn decode_credential_rejects_wrong_array_arity() {
        // array(3) → InvalidLength
        let err = decode_credential(&[0x83, 0x00, 0x00, 0x00]).unwrap_err();
        assert!(matches!(
            err,
            SerializationError::InvalidLength { expected: 2, .. }
        ));
    }

    #[test]
    fn decode_credential_happy_path() {
        let mut data = vec![0x82, 0x01, 0x58, 0x1c];
        data.extend_from_slice(&[0xCD; 28]);
        let ((tag, h), _) = decode_credential(&data).unwrap();
        assert_eq!(tag, 1);
        assert_eq!(h.as_bytes(), &[0xCD; 28]);
    }

    fn refuses_the_credential_tags(tags: &[u64]) {
        for tag in tags {
            let mut data = vec![0x82, 0x1b];
            data.extend(tag.to_be_bytes());
            data.extend([0x58, 0x1c]);
            data.extend([0xCD; 28]);
            let e = decode_credential(&data).unwrap_err().to_string();
            assert!(e.contains(&format!("unknown tag {tag}")), "{tag}: {e}");
        }
    }

    #[test]
    fn a_credential_of_an_unknown_tag_is_refused() {
        refuses_the_credential_tags(&[2, 3, 23, 255, u64::MAX]);
    }

    /// These are 0 and 1 in their lowest 8 bits.
    #[test]
    fn a_credential_tag_is_not_cut_to_a_known_one() {
        refuses_the_credential_tags(&[256, 257, 1 << 32, (1 << 32) + 1]);
    }

    // ── decode_with_origin_len ───────────────────────────────────────────────

    #[test]
    fn decode_with_origin_len_origin() {
        let (len, n) = decode_with_origin_len(&[0x80]).unwrap();
        assert_eq!(len, None);
        assert_eq!(n, 1);
    }

    #[test]
    fn decode_with_origin_len_some() {
        let (len, n) = decode_with_origin_len(&[0x81, 0x00]).unwrap();
        assert_eq!(len, Some(1));
        assert_eq!(n, 1); // only the header byte
    }

    #[test]
    fn decode_with_origin_len_rejects_other() {
        assert!(decode_with_origin_len(&[0x82, 0x00, 0x00]).is_err());
    }

    // ── decode_rational ──────────────────────────────────────────────────────

    #[test]
    fn decode_rational_with_tag30() {
        // tag(30) + array(2)[1, 2]
        let bytes = [0xd8, 0x1e, 0x82, 0x01, 0x02];
        let ((num, den), n) = decode_rational(&bytes).unwrap();
        assert_eq!(num, 1);
        assert_eq!(den, 2);
        assert_eq!(n, 5);
    }

    #[test]
    fn decode_rational_without_tag() {
        let ((num, den), _) = decode_rational(&[0x82, 0x03, 0x04]).unwrap();
        assert_eq!((num, den), (3, 4));
    }

    #[test]
    fn decode_rational_wrong_arity_errors() {
        assert!(decode_rational(&[0x81, 0x00]).is_err());
    }

    // ── decode_null ──────────────────────────────────────────────────────────

    #[test]
    fn decode_null_recognizes_f6() {
        let (is_null, n) = decode_null(&[0xf6]).unwrap();
        assert!(is_null);
        assert_eq!(n, 1);
    }

    #[test]
    fn decode_null_non_null_does_not_consume() {
        let (is_null, n) = decode_null(&[0x00]).unwrap();
        assert!(!is_null);
        assert_eq!(n, 0);
    }

    #[test]
    fn decode_null_empty_errors() {
        assert!(decode_null(&[]).is_err());
    }

    // ── decode_array_len_or_indef ────────────────────────────────────────────

    #[test]
    fn decode_array_len_or_indef_definite() {
        let (len, n) = decode_array_len_or_indef(&[0x83]).unwrap();
        assert_eq!(len, Some(3));
        assert_eq!(n, 1);
    }

    #[test]
    fn decode_array_len_or_indef_indefinite() {
        let (len, n) = decode_array_len_or_indef(&[0x9f]).unwrap();
        assert!(len.is_none());
        assert_eq!(n, 1);
    }

    #[test]
    fn decode_array_len_or_indef_rejects_non_array() {
        assert!(decode_array_len_or_indef(&[0x00]).is_err());
        assert!(decode_array_len_or_indef(&[]).is_err());
    }

    // ── MapReader: indefinite vs definite ───────────────────────────────────

    #[test]
    fn map_reader_indefinite_finish_requires_break() {
        let (reader, _) = MapReader::new(&[0xbf]).unwrap();
        // No break byte present.
        assert!(reader.finish(&[0x00]).is_err());
    }

    #[test]
    fn map_reader_indefinite_has_next_empty_errors() {
        let (mut reader, _) = MapReader::new(&[0xbf]).unwrap();
        assert!(reader.has_next(&[]).is_err());
    }

    #[test]
    fn map_reader_indefinite_break_terminates() {
        let (mut reader, _) = MapReader::new(&[0xbf]).unwrap();
        assert!(!reader.has_next(&[0xff]).unwrap());
        assert_eq!(reader.finish(&[0xff]).unwrap(), 1);
    }

    #[test]
    fn map_reader_definite_counts_down() {
        let (mut reader, _) = MapReader::new(&[0xa2]).unwrap();
        assert!(reader.has_next(&[0x00]).unwrap());
        assert!(reader.has_next(&[0x00]).unwrap());
        assert!(!reader.has_next(&[0x00]).unwrap());
        assert_eq!(reader.finish(&[]).unwrap(), 0);
    }

    #[test]
    fn map_size_hint_small_passthrough() {
        let reader = MapReader {
            remaining: Some(42),
        };
        assert_eq!(reader.size_hint(), 42);
    }
}
