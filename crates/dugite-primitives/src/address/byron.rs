//! Byron-era address construction and parsing.
//!
//! Byron addresses are encoded on-chain as:
//!
//! ```text
//! ByronAddress = CBOR array(2)[
//!     tag(24, bstr(inner_cbor)),   // payload, tag-24-wrapped
//!     crc32_u32(inner_cbor),        // CRC-32/ISO-HDLC checksum of inner_cbor
//! ]
//!
//! inner_cbor = CBOR array(3)[
//!     bstr(28)(addr_root),          // Blake2b-224(SHA3-256(addr_spec_cbor))
//!     map(attributes),              // {} mainnet, {2: bytes(magic)} testnet
//!     u8(addr_type),                // 0=PubKey 2=Redeem (1 is rejected)
//! ]
//!
//! addr_spec_cbor = CBOR array(3)[
//!     u8(addr_type),
//!     spending_data,                // Redeem: array(2)[i64(2), bstr(32)(ed25519_pk)]
//!     map(attributes),
//! ]
//! ```
//!
//! Key invariant: the root hash is Blake2b-224 ∘ SHA3-256, NOT Blake2b-224 alone.

use blake2b_simd::Params as Blake2bParams;
use sha3::{Digest, Sha3_256};
use thiserror::Error;

/// Address type discriminant (matches cardano-ledger's `AddrType`).
///
/// cardano-ledger rev 95b369053fd3, `Cardano/Chain/Common/AddrSpendingData.hs`
/// L108-113: only `ATVerKey` (0) and `ATRedeem` (2) decode; every other tag,
/// including the old cardano-sl script type 1, is `DecoderErrorUnknownTag`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByronAddrType {
    PubKey = 0,
    Redeem = 2,
}

impl ByronAddrType {
    fn from_u8(v: u8) -> Result<Self, ByronAddressError> {
        match v {
            0 => Ok(Self::PubKey),
            2 => Ok(Self::Redeem),
            other => Err(ByronAddressError::InvalidAddrType(other)),
        }
    }

    fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Parsed payload of a Byron address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByronAddressPayload {
    pub addr_type: ByronAddrType,
    /// Blake2b-224(SHA3-256(addr_spec_cbor)) — 28 bytes.
    pub root: [u8; 28],
    /// Raw CBOR bytes of the attributes map.
    /// Empty map (`0xa0`) for mainnet; `{2: bytes(magic)}` for testnets.
    pub attributes: Vec<u8>,
}

/// Error type for Byron address parsing.
#[derive(Debug, Error)]
pub enum ByronAddressError {
    #[error("invalid CBOR: {0}")]
    Cbor(String),
    #[error("CRC32 mismatch: expected {expected:#010x}, got {actual:#010x}")]
    CrcMismatch { expected: u32, actual: u32 },
    #[error("invalid address type byte: {0}")]
    InvalidAddrType(u8),
    #[error("invalid root hash length: expected 28, got {0}")]
    InvalidRootLen(usize),
    #[error("{0} trailing byte(s) after the address")]
    TrailingBytes(usize),
}

impl ByronAddressPayload {
    /// Build a Byron Redeem address payload from a 32-byte Ed25519 verification key.
    ///
    /// `network_tag` is `None` for mainnet (protocol magic 764824073) and
    /// `Some(cbor_encoded_magic)` for testnets.  The caller must CBOR-encode
    /// the magic value before passing it in (e.g. `minicbor::to_vec(magic as u32)`).
    pub fn new_redeem(pubkey: &[u8; 32], network_tag: Option<Vec<u8>>) -> Self {
        let attributes = attributes_cbor(network_tag.as_deref());
        let spending = redeem_spending_data_cbor(pubkey);
        let root = addr_root_hash(ByronAddrType::Redeem, &spending, &attributes);
        Self {
            addr_type: ByronAddrType::Redeem,
            root,
            attributes,
        }
    }

    /// Serialize to wire-format CBOR bytes: `array(2)[tag(24, bstr(inner)), crc32]`.
    pub fn to_wire_bytes(&self) -> Vec<u8> {
        let inner = encode_inner(self);
        let crc = crc32_ieee(&inner);

        let mut out = Vec::new();
        let mut e = minicbor::Encoder::new(&mut out);
        e.array(2).unwrap();
        e.tag(minicbor::data::Tag::new(24)).unwrap();
        e.bytes(&inner).unwrap();
        e.u32(crc).unwrap();
        out
    }

    /// `bootstrapAddressAttrsSize`, the quantity `OutputBootAddrAttrsTooBig`
    /// caps at 64.
    ///
    /// cardano-ledger rev 95b369053fd3, `libs/cardano-ledger-core/src/Cardano/
    /// Ledger/Address.hs` L332-339:
    ///
    /// ```text
    /// bootstrapAddressAttrsSize (BootstrapAddress addr) =
    ///   maybe 0 payloadLen derivationPath + Byron.unknownAttributesLength attrs
    ///   where payloadLen = BS.length . Byron.getHDAddressPayload
    /// ```
    ///
    /// That is: the length of the HD payload's CONTENT (attribute key 1, the
    /// byte string inside the attribute's own byte string, no CBOR framing),
    /// plus the summed lengths of the byte strings held by every key the
    /// ledger does not interpret (`Attributes.hs` L140-142,
    /// `unknownAttributesLength`). Key 2 (the network magic) and all CBOR
    /// framing (map head, key bytes, byte-string heads) count for nothing.
    ///
    /// `None` if the stored attribute map is not the well-formed shape
    /// `decode_inner` admits (callers treat that as a refusal, never as small).
    pub fn bootstrap_attrs_size(&self) -> Option<usize> {
        let mut d = minicbor::Decoder::new(&self.attributes);
        let n = d.map().ok()??;
        let mut size = 0usize;
        for _ in 0..n {
            let key = d.u8().ok()?;
            let value = d.bytes().ok()?;
            size += match key {
                1 => canonical_bytes_item_payload_len(value)?,
                2 => 0,
                _ => value.len(),
            };
        }
        (d.position() == self.attributes.len()).then_some(size)
    }

    /// `unknownAttributesLength (addrAttributes addr)`, the quantity Byron's
    /// `validateTxOutNM` caps below 128.
    ///
    /// cardano-ledger rev 95b369053fd3, `Cardano/Chain/Common/Attributes.hs`
    /// L140-142 sums the lengths of `attrRemain`, the entries that
    /// `decCBORAttributes` did not hand to an interpreter. For an address
    /// (`AddrAttributes.hs` L121-143) keys 1 (the HD payload) and 2 (the
    /// network magic) are interpreted and removed from `attrRemain`; every
    /// other key stays, and its value counts by its byte-string CONTENT length.
    /// Unlike [`Self::bootstrap_attrs_size`] the HD payload does not count.
    ///
    /// `None` if the stored attribute map is not the well-formed shape
    /// `decode_inner` admits.
    pub fn unknown_attributes_length(&self) -> Option<usize> {
        let mut d = minicbor::Decoder::new(&self.attributes);
        let n = d.map().ok()??;
        let mut size = 0usize;
        for _ in 0..n {
            let key = d.u8().ok()?;
            let value = d.bytes().ok()?;
            if !matches!(key, 1 | 2) {
                size += value.len();
            }
        }
        (d.position() == self.attributes.len()).then_some(size)
    }

    /// `addrNetworkMagic` (`Cardano/Chain/Common/Address.hs` L331-333): the
    /// `aaNetworkMagic` of the address attributes. `Some(None)` is
    /// `NetworkMainOrStage` (no key 2), `Some(Some(m))` is `NetworkTestnet m`
    /// (`AddrAttributes.hs` L139-142: key 2 holds a canonical `Word32`).
    /// The outer `None` means the attribute map is not well formed.
    pub fn network_magic(&self) -> Option<Option<u32>> {
        let mut d = minicbor::Decoder::new(&self.attributes);
        let n = d.map().ok()??;
        let mut magic = None;
        for _ in 0..n {
            let key = d.u8().ok()?;
            let value = d.bytes().ok()?;
            if key == 2 {
                // `decodeFullDecoder .. decodeWord32Canonical` (`AddrAttributes.hs`
                // L141-142): one canonical `Word32`, nothing after it.
                if !is_canonical_u32_item(value) {
                    return None;
                }
                magic = Some(minicbor::Decoder::new(value).u32().ok()?);
            }
        }
        (d.position() == self.attributes.len()).then_some(magic)
    }

    /// The bytes Haskell's `serialize' byronProtVer addr` produces for this
    /// address: every container head and byte-string head minimal, attributes
    /// as a definite map in ascending key order, the CRC recomputed over the
    /// re-encoded body.
    ///
    /// cardano-ledger rev 95b369053fd3: the Byron `Address` keeps no raw bytes;
    /// `toCompactAddress addr = CompactAddress (BSS.toShort (serialize'
    /// byronProtVer addr))` (`Cardano/Chain/Common/Compact.hs` L56-58) is what
    /// Byron's UTxO stores (`UTxO/Compact.hs` `toCompactTxOut`), and
    /// `ToCBOR Address` is `encodeCrcProtected (root, attributes, type)`
    /// (`Address.hs` L157-159). An address whose wire form is not already
    /// minimal (for example an outer head `98 02`) therefore enters Byron's
    /// UTxO, and so Shelley's, in this form. For an address that is already
    /// minimal the result equals the input.
    ///
    /// `None` if the stored attribute map is not well formed.
    pub fn canonical_wire_bytes(&self) -> Option<Vec<u8>> {
        let mut d = minicbor::Decoder::new(&self.attributes);
        let n = d.map().ok()??;
        let mut attributes = Vec::new();
        let mut e = minicbor::Encoder::new(&mut attributes);
        e.map(n).ok()?;
        for _ in 0..n {
            let key = d.u8().ok()?;
            let value = d.bytes().ok()?;
            e.u8(key).ok()?;
            e.bytes(value).ok()?;
        }
        if d.position() != self.attributes.len() {
            return None;
        }
        Some(
            Self {
                addr_type: self.addr_type,
                root: self.root,
                attributes,
            }
            .to_wire_bytes(),
        )
    }

    /// Parse from wire-format CBOR bytes, exactly as cardano-ledger decodes a
    /// Byron `Address` (rev 95b369053fd3):
    ///
    /// * `Address.hs` `decodeBootstrapAddress` runs `decodeFull'` over the WHOLE
    ///   buffer, so any trailing byte fails the decode.
    /// * `Cardano/Chain/Common/CBOR.hs` `decodeCrcProtected`: `enforceSize 2`,
    ///   then the tag-24 nested bytes, then a `Word32` CRC that must equal
    ///   `crc32 body`, then `decodeFull'` of the body (again no trailing bytes).
    /// * `Address.hs` `DecCBOR Address`: the body is a definite `array(3)` of
    ///   `[root(28 bytes), attributes, addrType]`; the head need not be minimal.
    /// * `Attributes.hs` `decCBORAttributes` at `byronProtVer` (version 1):
    ///   `decodeMapSkel`, i.e. a DEFINITE-length map with strictly increasing
    ///   `Word8` keys and byte-string values. Key 1 must hold a canonical byte
    ///   string (`HDAddressPayload`), key 2 a canonical `Word32`
    ///   (`AddrAttributes.hs`); other keys are kept opaque.
    /// * `AddrSpendingData.hs` `DecCBOR AddrType`: canonical `Word8`, 0 or 2.
    pub fn from_wire_bytes(bytes: &[u8]) -> Result<Self, ByronAddressError> {
        let cbor = |e: minicbor::decode::Error| ByronAddressError::Cbor(e.to_string());
        let mut d = minicbor::Decoder::new(bytes);

        // `enforceSize "decodeCrcProtected" 2`: a definite array of exactly 2.
        match d.array().map_err(cbor)? {
            Some(2) => {}
            other => {
                return Err(ByronAddressError::Cbor(format!(
                    "expected array(2), got {other:?}"
                )))
            }
        }

        // `decodeNestedCborBytes`: tag 24 over a definite byte string.
        let tag = d.tag().map_err(cbor)?;
        if tag.as_u64() != 24 {
            return Err(ByronAddressError::Cbor(format!(
                "expected tag 24, got {}",
                tag.as_u64()
            )));
        }
        let inner = d.bytes().map_err(cbor)?;

        let expected_crc = d.u32().map_err(cbor)?;

        // `decodeFull'`: the whole buffer must be consumed.
        if d.position() != bytes.len() {
            return Err(ByronAddressError::TrailingBytes(bytes.len() - d.position()));
        }

        let actual_crc = crc32_ieee(inner);
        if actual_crc != expected_crc {
            return Err(ByronAddressError::CrcMismatch {
                expected: expected_crc,
                actual: actual_crc,
            });
        }

        decode_inner(inner)
    }
}

// ---------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------

/// Compute the address root: Blake2b-224(SHA3-256(addr_spec_cbor)).
///
/// `addr_spec_cbor` = `array(3)[u8(addr_type), spending_data_cbor, attributes_cbor]`.
///
/// Arguments are already CBOR-encoded slices:
/// - `spending_cbor`: the encoded spending data (e.g. the redeem bytes array)
/// - `attributes_cbor`: the encoded attributes map bytes
fn addr_root_hash(
    addr_type: ByronAddrType,
    spending_cbor: &[u8],
    attributes_cbor_bytes: &[u8],
) -> [u8; 28] {
    // Encode addr_spec as array(3)[u8(addr_type), *spending_cbor, *attrs_cbor].
    // minicbor does not support splicing raw bytes, so we build it manually.
    let mut spec = Vec::new();
    // array(3) header
    spec.push(0x83u8);
    // addr_type as a small uint
    encode_uint_into(&mut spec, addr_type.as_u8() as u64);
    // spending data (already CBOR)
    spec.extend_from_slice(spending_cbor);
    // attributes (already CBOR)
    spec.extend_from_slice(attributes_cbor_bytes);

    // SHA3-256 first; convert to a plain byte array to avoid deprecated as_slice on
    // the older GenericArray API used by sha3 0.10.
    let sha3_digest: [u8; 32] = Sha3_256::digest(&spec).into();

    // Blake2b-224 of the SHA3 output
    let blake2b_output = Blake2bParams::new().hash_length(28).hash(&sha3_digest);

    let mut root = [0u8; 28];
    root.copy_from_slice(blake2b_output.as_bytes());
    root
}

/// Encode redeem spending data: `array(2)[i64(2), bstr(32)(pubkey)]`.
///
/// Mirrors cardano-ledger `SpendingData::Redeem(ByteVec)` with `#[cbor(flat)]` encoding.
/// The `#[n(0)]` field index causes `max_index = 0`, so array length = 0 + 2 = 2.
fn redeem_spending_data_cbor(pubkey: &[u8; 32]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut e = minicbor::Encoder::new(&mut buf);
    e.array(2).unwrap();
    // Variant index 2 (Redeem), encoded as i64 by minicbor derive
    e.i64(2).unwrap();
    e.bytes(pubkey).unwrap();
    buf
}

/// Encode the attributes map.
///
/// Mainnet (no network_tag): `map(0)` = `0xa0`.
/// Testnet: `map(1){u8(2): bytes(network_tag)}`.
///
/// Attribute key 2 is `NetworkTag` in the in-house decoder (`AddrAttrProperty::NetworkTag`).
fn attributes_cbor(network_tag: Option<&[u8]>) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut e = minicbor::Encoder::new(&mut buf);
    match network_tag {
        None => {
            e.map(0).unwrap();
        }
        Some(tag_bytes) => {
            e.map(1).unwrap();
            e.u8(2).unwrap(); // NetworkTag attribute key
            e.bytes(tag_bytes).unwrap();
        }
    }
    buf
}

/// Encode the inner payload: `array(3)[bstr(28)(root), attributes_map, u8(addr_type)]`.
fn encode_inner(p: &ByronAddressPayload) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut e = minicbor::Encoder::new(&mut buf);
    e.array(3).unwrap();
    e.bytes(&p.root).unwrap();
    // Attributes are stored as raw CBOR bytes; splice them in directly.
    buf.extend_from_slice(&p.attributes);
    let mut e2 = minicbor::Encoder::new(&mut buf);
    e2.u8(p.addr_type.as_u8()).unwrap();
    buf
}

/// Decode an inner payload CBOR blob into `ByronAddressPayload`.
fn decode_inner(inner: &[u8]) -> Result<ByronAddressPayload, ByronAddressError> {
    let cbor = |e: minicbor::decode::Error| ByronAddressError::Cbor(e.to_string());

    // The body is the tuple `(root, attributes, addrType)` that
    // `decodeCrcProtected` decodes: a DEFINITE array of exactly 3. Its head may
    // use a wider-than-minimal length (the NDC corpus's VALID
    // `byron-payload-array-with-a-wide-head` is `98 03 ..`): only the hashed
    // `Address'` preimage insists on `decodeListLenCanonical`, and that is not
    // on the decode path. An indefinite array is refused.
    let mut d = minicbor::Decoder::new(inner);
    match d.array().map_err(cbor)? {
        Some(3) => {}
        other => {
            return Err(ByronAddressError::Cbor(format!(
                "inner payload is not a definite array(3), got {other:?}"
            )))
        }
    }

    let root_bytes = d.bytes().map_err(cbor)?;
    if root_bytes.len() != 28 {
        return Err(ByronAddressError::InvalidRootLen(root_bytes.len()));
    }
    let mut root = [0u8; 28];
    root.copy_from_slice(root_bytes);

    // Attributes: definite map, strictly increasing Word8 keys, bytes values.
    let attrs_start = d.position();
    let n = d
        .map()
        .map_err(cbor)?
        .ok_or_else(|| ByronAddressError::Cbor("indefinite-length attributes map".into()))?;
    let mut previous_key: Option<u8> = None;
    for _ in 0..n {
        let key = d.u8().map_err(cbor)?;
        if previous_key.is_some_and(|p| key <= p) {
            return Err(ByronAddressError::Cbor(
                "attribute keys are not strictly increasing".into(),
            ));
        }
        previous_key = Some(key);
        let value = d.bytes().map_err(cbor)?;
        match key {
            1 if canonical_bytes_item_payload_len(value).is_none() => {
                return Err(ByronAddressError::Cbor(
                    "HD address payload is not a canonical byte string".into(),
                ))
            }
            2 if !is_canonical_u32_item(value) => {
                return Err(ByronAddressError::Cbor(
                    "network magic is not a canonical Word32".into(),
                ))
            }
            _ => {}
        }
    }
    let attrs_end = d.position();
    let attributes = inner[attrs_start..attrs_end].to_vec();

    // `decodeWord8Canonical`: a one-byte unsigned integer, 0 or 2.
    let addr_type_byte = *inner
        .get(attrs_end)
        .ok_or_else(|| ByronAddressError::Cbor("missing address type".into()))?;
    if addr_type_byte >= 0x18 {
        return Err(ByronAddressError::Cbor(
            "address type is not a canonical small unsigned integer".into(),
        ));
    }
    let addr_type = ByronAddrType::from_u8(addr_type_byte)?;

    // `decodeFull'` of the body: nothing may follow the address type.
    let consumed = attrs_end + 1;
    if consumed != inner.len() {
        return Err(ByronAddressError::TrailingBytes(inner.len() - consumed));
    }

    Ok(ByronAddressPayload {
        addr_type,
        root,
        attributes,
    })
}

/// `decodeFull byronProtVer` of `decodeBytesCanonical`: `v` is exactly one
/// definite byte string whose length header is minimal. Returns the length of
/// the byte string's CONTENT (what `BS.length . getHDAddressPayload` counts),
/// or `None` if `v` is not such an item.
fn canonical_bytes_item_payload_len(v: &[u8]) -> Option<usize> {
    let first = *v.first()?;
    if first >> 5 != 2 {
        return None;
    }
    let (header, len): (usize, u64) = match first & 0x1f {
        n @ 0..=23 => (1, u64::from(n)),
        24 => match v.get(1) {
            Some(&l) if l >= 24 => (2, u64::from(l)),
            _ => return None,
        },
        25 => match v.get(1..3) {
            Some(b) if u16::from_be_bytes([b[0], b[1]]) >= 256 => {
                (3, u64::from(u16::from_be_bytes([b[0], b[1]])))
            }
            _ => return None,
        },
        26 => match v.get(1..5) {
            Some(b) if u32::from_be_bytes([b[0], b[1], b[2], b[3]]) >= 65_536 => {
                (5, u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
            }
            _ => return None,
        },
        // 8-byte lengths cannot fit a buffer we hold; indefinite (31) and the
        // reserved values are not canonical bytes.
        _ => return None,
    };
    ((v.len() as u64) == header as u64 + len).then_some(len as usize)
}

/// `decodeFullDecoder ... decodeWord32Canonical`: `v` is exactly one unsigned
/// integer that fits in 32 bits, in its shortest encoding.
fn is_canonical_u32_item(v: &[u8]) -> bool {
    let Some(&first) = v.first() else {
        return false;
    };
    if first >> 5 != 0 {
        return false;
    }
    match first & 0x1f {
        0..=23 => v.len() == 1,
        24 => v.len() == 2 && v[1] >= 24,
        25 => v.len() == 3 && u16::from_be_bytes([v[1], v[2]]) >= 256,
        26 => v.len() == 5 && u32::from_be_bytes([v[1], v[2], v[3], v[4]]) >= 65_536,
        _ => false,
    }
}

/// CRC-32/ISO-HDLC checksum (same as `crc::CRC_32_ISO_HDLC` used by the in-house decoder).
fn crc32_ieee(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

/// Encode a small unsigned integer into a `Vec<u8>` using CBOR minimal encoding.
fn encode_uint_into(buf: &mut Vec<u8>, v: u64) {
    // We only need small values (0-2) for addr_type — use a scratch encoder.
    let mut scratch = Vec::new();
    let mut e = minicbor::Encoder::new(&mut scratch);
    e.u64(v).unwrap();
    buf.extend_from_slice(&scratch);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    fn with_attrs(attributes: &[u8]) -> ByronAddressPayload {
        ByronAddressPayload {
            addr_type: ByronAddrType::PubKey,
            root: [0x44; 28],
            attributes: attributes.to_vec(),
        }
    }

    /// `unknownAttributesLength` skips keys 1 and 2, and counts the content of
    /// every other value; `addrNetworkMagic` reads key 2.
    #[test]
    fn unknown_attribute_length_and_network_magic() {
        // {}
        assert_eq!(with_attrs(&[0xa0]).unknown_attributes_length(), Some(0));
        assert_eq!(with_attrs(&[0xa0]).network_magic(), Some(None));
        // {1: h'41aa', 2: h'01', 3: h'aabb'}
        let a = [
            0xa3, 1, 0x42, 0x41, 0xaa, 2, 0x41, 0x01, 3, 0x42, 0xaa, 0xbb,
        ];
        assert_eq!(with_attrs(&a).unknown_attributes_length(), Some(2));
        assert_eq!(with_attrs(&a).network_magic(), Some(Some(1)));
        // {2: h'1a2d964a09'}: the mainnet magic as a Word32 under key 2
        let m = [0xa1, 2, 0x45, 0x1a, 0x2d, 0x96, 0x4a, 0x09];
        assert_eq!(with_attrs(&m).network_magic(), Some(Some(764_824_073)));
        // a wide or trailing-byte Word32 is not `decodeWord32Canonical`
        assert_eq!(
            with_attrs(&[0xa1, 2, 0x42, 0x18, 0x01]).network_magic(),
            None
        );
        assert_eq!(
            with_attrs(&[0xa1, 2, 0x42, 0x01, 0x01]).network_magic(),
            None
        );
        // not a map of byte strings
        assert_eq!(with_attrs(&[0x80]).unknown_attributes_length(), None);
        assert_eq!(with_attrs(&[0x80]).network_magic(), None);
    }

    use super::*;
    use proptest::prelude::*;

    // -----------------------------------------------------------------------
    // Golden CBOR vectors (mainnet, no network tag)
    //
    // Verified independently via Python SHA3-256 + Blake2b-224 + CRC-32/zlib,
    // and cross-validated against the cardano-ledger AVVM bootstrap path via the
    // dugite-node `test_avvm_genesis_initial_utxos` integration test.
    //
    // Wire format: array(2)[tag(24, bstr(inner)), u32(crc)]
    // Inner:       array(3)[bstr(28)(root), map(0), u8(2)]
    //
    // Key 1: "-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=" (first genesis entry)
    //   pubkey = fb40490e2fa06aeca59382e9b504e08cc7a8ee463d95309b66fd76bf03924d99
    //   root   = ccdf735b7d5cafe44e65e75a82fd4305fe7712924a8e1196fefdbddf
    //   crc    = 0x9cbc2ffe
    //
    // Key 2: "-0Np4pyTOWF26iXWVIvu6fhz9QupwWRS2hcCaOEYlw0=" (second genesis entry)
    // -----------------------------------------------------------------------

    const GOLDEN_KEY1_HEX: &str =
        "82d818582183581cccdf735b7d5cafe44e65e75a82fd4305fe7712924a8e1196fefdbddfa0021a9cbc2ffe";
    const GOLDEN_KEY2_HEX: &str =
        "82d818582183581cb8c55416d1426377481c149101a55e8540d0a0130e8ea4b344c11254a0021a892590f1";

    /// Base64url-decode the AVVM key and return its raw 32 bytes.
    fn decode_avvm_key(b64: &str) -> [u8; 32] {
        // Normalise URL-safe base64 chars before decoding.
        let normalized = b64.replace('-', "+").replace('_', "/");
        let bytes = base64_decode(&normalized);
        assert_eq!(bytes.len(), 32, "AVVM key must be 32 bytes");
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        arr
    }

    fn base64_decode(s: &str) -> Vec<u8> {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut table = [0u8; 256];
        for (i, &c) in ALPHABET.iter().enumerate() {
            table[c as usize] = i as u8;
        }
        let s = s.trim_end_matches('=');
        let mut out = Vec::with_capacity(s.len() * 3 / 4 + 1);
        let bytes = s.as_bytes();
        let mut i = 0;
        while i + 3 < bytes.len() {
            let b0 = table[bytes[i] as usize] as u32;
            let b1 = table[bytes[i + 1] as usize] as u32;
            let b2 = table[bytes[i + 2] as usize] as u32;
            let b3 = table[bytes[i + 3] as usize] as u32;
            let v = (b0 << 18) | (b1 << 12) | (b2 << 6) | b3;
            out.push((v >> 16) as u8);
            out.push((v >> 8) as u8);
            out.push(v as u8);
            i += 4;
        }
        let rem = bytes.len() - i;
        if rem == 2 {
            let b0 = table[bytes[i] as usize] as u32;
            let b1 = table[bytes[i + 1] as usize] as u32;
            let v = (b0 << 18) | (b1 << 12);
            out.push((v >> 16) as u8);
        } else if rem == 3 {
            let b0 = table[bytes[i] as usize] as u32;
            let b1 = table[bytes[i + 1] as usize] as u32;
            let b2 = table[bytes[i + 2] as usize] as u32;
            let v = (b0 << 18) | (b1 << 12) | (b2 << 6);
            out.push((v >> 16) as u8);
            out.push((v >> 8) as u8);
        }
        out
    }

    /// Build wire-format redeem address bytes from a base64url AVVM key + magic.
    fn avvm_to_address(pubkey_b64: &str, protocol_magic: u32) -> Vec<u8> {
        let pubkey = decode_avvm_key(pubkey_b64);
        let network_tag = if protocol_magic == 764824073 {
            None
        } else {
            let mut buf = Vec::new();
            minicbor::encode(protocol_magic, &mut buf).unwrap();
            Some(buf)
        };
        ByronAddressPayload::new_redeem(&pubkey, network_tag).to_wire_bytes()
    }

    // -----------------------------------------------------------------------
    // Byte-exact golden tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_golden_mainnet_key1_byte_exact() {
        let addr_bytes = avvm_to_address("-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=", 764824073);
        assert_eq!(hex::encode(&addr_bytes), GOLDEN_KEY1_HEX);
    }

    #[test]
    fn test_golden_mainnet_key2_byte_exact() {
        let addr_bytes = avvm_to_address("-0Np4pyTOWF26iXWVIvu6fhz9QupwWRS2hcCaOEYlw0=", 764824073);
        assert_eq!(hex::encode(&addr_bytes), GOLDEN_KEY2_HEX);
    }

    #[test]
    fn test_golden_mainnet_redeem_structure() {
        // Verify structural fields parsed from the key-1 golden vector.
        let addr_bytes = hex::decode(GOLDEN_KEY1_HEX).unwrap();
        let payload =
            ByronAddressPayload::from_wire_bytes(&addr_bytes).expect("golden must round-trip");

        assert_eq!(payload.addr_type, ByronAddrType::Redeem);
        assert_eq!(
            hex::encode(payload.root),
            "ccdf735b7d5cafe44e65e75a82fd4305fe7712924a8e1196fefdbddf"
        );
        // Mainnet: empty attributes map = 0xa0
        assert_eq!(payload.attributes, vec![0xa0u8]);
    }

    // -----------------------------------------------------------------------
    // CRC32 negative test
    // -----------------------------------------------------------------------

    #[test]
    fn test_crc32_mismatch_rejected() {
        // Flip a bit inside the inner CBOR blob (byte 5 of the wire encoding).
        let mut addr_bytes = hex::decode(GOLDEN_KEY1_HEX).unwrap();
        addr_bytes[5] ^= 0x01;

        let result = ByronAddressPayload::from_wire_bytes(&addr_bytes);
        assert!(
            matches!(result, Err(ByronAddressError::CrcMismatch { .. })),
            "bit-flip must produce CrcMismatch, got: {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Network-tag attribute tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_mainnet_attributes_empty_map() {
        let payload = ByronAddressPayload::new_redeem(&[0u8; 32], None);
        // Empty CBOR map = 0xa0 (1 byte)
        assert_eq!(payload.attributes, vec![0xa0u8]);
    }

    #[test]
    fn test_testnet_preview_attributes() {
        // Preview magic = 2 → CBOR u32(2) = 0x02 (1 byte).
        // NetworkTag attribute (key 2): map(1){u8(2): bytes([0x02])} = a1 02 41 02
        let mut network_tag = Vec::new();
        minicbor::encode(2u32, &mut network_tag).unwrap();
        let payload = ByronAddressPayload::new_redeem(&[0u8; 32], Some(network_tag));
        assert_eq!(payload.attributes, vec![0xa1u8, 0x02, 0x41, 0x02]);
    }

    #[test]
    fn test_testnet_network_tag_included() {
        let addr_bytes = avvm_to_address("-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=", 2);
        let payload = ByronAddressPayload::from_wire_bytes(&addr_bytes).unwrap();
        // Testnet: attrs must be non-empty and start with map(1) = 0xa1
        assert!(payload.attributes.len() > 1);
        assert_eq!(payload.attributes[0], 0xa1u8);
    }

    // -----------------------------------------------------------------------
    // Roundtrip: from_wire_bytes(to_wire_bytes()) == original
    // -----------------------------------------------------------------------

    proptest! {
        #[test]
        fn prop_roundtrip_mainnet(pubkey in proptest::array::uniform32(0u8..)) {
            let payload = ByronAddressPayload::new_redeem(&pubkey, None);
            let wire = payload.to_wire_bytes();
            let recovered = ByronAddressPayload::from_wire_bytes(&wire)
                .expect("round-trip must succeed");
            prop_assert_eq!(payload, recovered);
        }

        #[test]
        fn prop_roundtrip_testnet(
            pubkey in proptest::array::uniform32(0u8..),
            magic in 1u32..u32::MAX,
        ) {
            prop_assume!(magic != 764824073);
            let mut network_tag = Vec::new();
            minicbor::encode(magic, &mut network_tag).unwrap();
            let payload = ByronAddressPayload::new_redeem(&pubkey, Some(network_tag));
            let wire = payload.to_wire_bytes();
            let recovered = ByronAddressPayload::from_wire_bytes(&wire)
                .expect("round-trip must succeed");
            prop_assert_eq!(payload, recovered);
        }
    }
}
