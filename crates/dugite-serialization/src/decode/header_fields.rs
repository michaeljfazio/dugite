//! Field readers for the Shelley-family block header body: the TPraos `BHBody` (Shelley to
//! Alonzo) and the Praos `HeaderBody` (Babbage onward).
//!
//! The KES signature covers `serialize' (pvMajor ..) body`, a re-encoding of the DECODED body
//! (`TPraos/BlockHeader.hs:170-171`, `Praos/BlockHeader.hs:117`), not its wire bytes. Every
//! wire form these readers accept therefore verifies exactly when Haskell's decoder accepts
//! it too, so each reader accepts what the Haskell field decoder accepts and nothing more.
//! Haskell sources: cardano-ledger `f649f975` (`cardano-ledger-binary` 1.9.0.0), cborg 0.2.10.0.
//!
//! - Integers: `decodeWord64` (block number, slot, operational-certificate counter),
//!   `decodeWord` (KES period) and `decodeWord32` (body size, protocol version) are cborg's
//!   NON-canonical decoders (`Codec/CBOR/Read.hs:271-274`, `292-300`: no `isWordCanonical`
//!   check), so a non-minimal integer head is accepted. `decodeWord32` rejects a value above
//!   `0xffffffff`, and the protocol major goes through `mkVersion32` (`Version.hs:111-123`).
//! - Byte strings: `decodeBytes` (`Decoding/Decoder.hs:355-372`) accepts any definite length
//!   head (`readBytes8..64` record but never check `lengthCanonical`), and the indefinite
//!   chunked form only from decoder version 12.
//! - Arrays: record heads go through `decodeListLenOrIndef` and the VRF certificate through
//!   `enforceSize` (`decodeListLen`, definite only), both without a canonical check.

use crate::decode::reader::Reader;
use crate::error::SerializationError;
use dugite_primitives::hash::Hash32;
use minicbor::data::Type;

/// The decoder version from which `decodeBytes` also accepts an indefinite byte string
/// (`ifDecoderVersionAtLeast (natVersion @12) decodeBytesDefOrIndef decodeBytesDefinite`).
pub(crate) const INDEFINITE_BYTES_VERSION: u8 = 12;

/// `MaxVersion` (`Version.hs:63`): `mkVersion32` fails above it.
pub(crate) const MAX_PROTOCOL_MAJOR: u64 = 13;

/// `decodeBytes`: a definite byte string at any length-head width; the indefinite chunked
/// form only from [`INDEFINITE_BYTES_VERSION`].
pub(crate) fn read_header_bytes(r: &mut Reader<'_>) -> Result<Vec<u8>, SerializationError> {
    if r.peek_major()? == Type::BytesIndef && r.decoder_version() < INDEFINITE_BYTES_VERSION {
        return Err(SerializationError::CborDecode(format!(
            "header: an indefinite byte string decodes only from decoder version \
             {INDEFINITE_BYTES_VERSION} (decodeBytes), this header decodes at version {}",
            r.decoder_version()
        )));
    }
    r.read_bytes_owned()
}

/// A 32-byte hash (`Hash` via `PackedBytes`, `decodeBytes`).
pub(crate) fn read_header_hash32(r: &mut Reader<'_>) -> Result<Hash32, SerializationError> {
    let bytes = read_header_bytes(r)?;
    let arr: [u8; 32] =
        bytes
            .as_slice()
            .try_into()
            .map_err(|_| SerializationError::InvalidLength {
                expected: 32,
                got: bytes.len(),
            })?;
    Ok(Hash32::from_bytes(arr))
}

/// `PrevHash` (`TPraos/BlockHeader.hs:132-138`): `null` is the genesis hash (dugite's
/// `Hash32::ZERO` sentinel), anything else a block hash.
///
/// A block hash of 32 zero bytes is refused. It would decode to the same sentinel as `null`
/// and re-encode as `null`, so the KES message would no longer be the one Haskell checks
/// (`BlockHash 0x00..00` re-encodes as bytes). Haskell decodes it, but such a header links to
/// no block (no header hashes to zero, and the genesis predecessor is `GenesisHash`), so it is
/// rejected there as well.
pub(crate) fn read_prev_hash(r: &mut Reader<'_>) -> Result<Hash32, SerializationError> {
    if r.peek_major()? == Type::Null {
        r.read_null()?;
        Ok(Hash32::ZERO)
    } else {
        let h = read_header_hash32(r)?;
        if h == Hash32::ZERO {
            return Err(SerializationError::CborDecode(
                "header prev_hash: an all-zero block hash is indistinguishable from the \
                 genesis (null) predecessor"
                    .into(),
            ));
        }
        Ok(h)
    }
}

/// A fixed-size crypto field, read as Haskell's `decodeFixedSized`
/// (`decodeFixedSized = FSC.rawDecodeFixedSized =<< decodeBytes`, `Decoder.hs:375-376`):
/// `decodeBytes` (any definite length head; indefinite from version 12), then a length that
/// must equal the type's fixed size, or decoding fails.
///
/// Every header field below uses it, at `StandardCrypto` sizes:
///
/// | Field | Haskell type | Decoder | Size |
/// |---|---|---|---|
/// | issuer vkey | `VKey BlockIssuer` = `VerKeyDSIGN Ed25519DSIGN` (`Keys/Internal.hs:107-108`) | `decodeFixedSized` (`DecCBOR.hs:472-473`) | 32 |
/// | VRF vkey | `VerKeyVRF PraosVRF` (`TPraos/BlockHeader.hs:149,199`, `Praos/BlockHeader.hs:94,210`) | `decodeFixedSized` | 32 |
/// | VRF proof | `CertVRF PraosVRF` inside `CertifiedVRF` (`DecCBOR.hs:568-573`) | `decodeFixedSized` (`DecCBOR.hs:560-561`) | 80 |
/// | KES hot vkey | `VerKeyKES (Sum6KES ..)` (`OCert.hs:85,125`) | `decodeFixedSized` (`DecCBOR.hs:504-505`) | 32 |
/// | opcert sigma | `SignedDSIGN Ed25519DSIGN (OCertSignable c)` (`OCert.hs:91,128`) | `decodeFixedSized` (`DecCBOR.hs:484-485`) | 64 |
/// | KES signature | `SignedKES (Sum6KES ..)` (`TPraos/BlockHeader.hs:225,241`, `Praos/BlockHeader.hs:125,229`) | `decodeFixedSized` | 448 |
///
/// The VRF OUTPUT is not one of them: `OutputVRF <$> decCBOR` (`DecCBOR.hs:564-565`) reads a
/// plain `ByteString` of any length, so dugite does not check it at decode either.
pub(crate) fn read_fixed_bytes(
    r: &mut Reader<'_>,
    size: usize,
    what: &str,
) -> Result<Vec<u8>, SerializationError> {
    let bytes = read_header_bytes(r)?;
    if bytes.len() != size {
        return Err(SerializationError::CborDecode(format!(
            "header {what}: {} bytes, decodeFixedSized needs exactly {size}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Ed25519 verification key (issuer vkey).
pub(crate) const ISSUER_VKEY_SIZE: usize = 32;
/// `PraosVRF` verification key.
pub(crate) const VRF_VKEY_SIZE: usize = 32;
/// `PraosVRF` proof (`CertVRF`).
pub(crate) const VRF_PROOF_SIZE: usize = 80;
/// `Sum6KES` verification key (a Blake2b-256 hash).
pub(crate) const KES_VKEY_SIZE: usize = 32;
/// Ed25519 signature (operational-certificate sigma).
pub(crate) const OCERT_SIGMA_SIZE: usize = 64;
/// `Sum6KES` signature.
pub(crate) const KES_SIGNATURE_SIZE: usize = 448;

/// `CertifiedVRF` (`DecCBOR.hs:640-653` @95b369053fd3): below decoder version 12 `enforceSize
/// "CertifiedVRF" 2`, a DEFINITE array of exactly two elements; from 12 a field-reading
/// `decodeRecordNamed "CertifiedVRF" (const 2)`, which also takes `9f <2 fields> ff`
/// ([`Reader::read_v12_record_header`]). Then the output (`decCBOR`, any length) and the proof
/// (`decodeFixedSized`, exactly [`VRF_PROOF_SIZE`] bytes).
pub(crate) fn read_vrf_cert(r: &mut Reader<'_>) -> Result<(Vec<u8>, Vec<u8>), SerializationError> {
    let indef = r.read_v12_record_header("vrf_cert", 2)?;
    let output = read_header_bytes(r)?;
    let proof = read_fixed_bytes(r, VRF_PROOF_SIZE, "vrf proof")?;
    r.close_record(indef)?;
    Ok((output, proof))
}

/// `decodeWord32`: any integer head, value at most `0xffffffff`.
pub(crate) fn read_word32(r: &mut Reader<'_>, what: &str) -> Result<u64, SerializationError> {
    let v = r.read_uint()?;
    if v > u64::from(u32::MAX) {
        return Err(SerializationError::CborDecode(format!(
            "header {what}: {v} does not fit a Word32 (decodeWord32)"
        )));
    }
    Ok(v)
}

/// The protocol major, `decodeVersion = decodeWord32 >>= mkVersion32` (`Decoder.hs:462-463`).
pub(crate) fn read_protocol_major(r: &mut Reader<'_>) -> Result<u64, SerializationError> {
    let v = read_word32(r, "protocol major")?;
    if v > MAX_PROTOCOL_MAJOR {
        return Err(SerializationError::CborDecode(format!(
            "header protocol major {v} is above MaxVersion {MAX_PROTOCOL_MAJOR} (mkVersion32)"
        )));
    }
    Ok(v)
}
