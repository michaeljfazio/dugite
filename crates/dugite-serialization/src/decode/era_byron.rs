//! In-house decoder for Byron era blocks (era tags 0 and 1).
//!
//! # Byron block wire format
//!
//! The outer envelope (already consumed by `decode_block_envelope`) wraps the
//! inner block as a 2-element array `[era_tag, inner]`. After stripping the
//! envelope the inner CBOR is:
//!
//! ## Main block (era tag 0)
//!
//! ```text
//! block = [header, body, extra]
//! header = [protocol_magic, prev_hash, body_proof, consensus_data, extra_data]
//! consensus_data = [slot_id, issuer_pubkey, difficulty, block_sig]
//! slot_id = [epoch, rel_slot]
//! difficulty = [uint]  ; always a 1-element array
//! ```
//!
//! ## Epoch Boundary Block (era tag 1)
//!
//! ```text
//! ebb = [header, body, extra]
//! header = [protocol_magic, prev_hash, body_proof, consensus_data, extra_data]
//! consensus_data = [[epoch_id], difficulty]
//! difficulty = [uint]  ; always a 1-element array
//! ```
//!
//! # Header hash computation
//!
//! The header hash is **not** a simple hash over the header bytes. Pallas (and
//! Haskell cardano-node) prefix the header bytes with a type tag:
//!
//! - EBB header: `blake2b_256(cbor_encode([0u16, raw_header_cbor]))`
//! - Main header: `blake2b_256(cbor_encode([1u16, raw_header_cbor]))`
//!
//! This matches `OriginalHash for KeepRaw<'_, byron::BlockHead>` in the in-house decoder which
//! uses `Hasher::<256>::hash_cbor(&(1, self))`.
//!
//! # Slot computation
//!
//! When `byron_epoch_length == 0` (mainnet / default), the slot is computed with
//! the mainnet GenesisValues formula:
//!   `absolute_slot = epoch * 21600 + rel_slot`
//!   (derived from `(epoch * 432000) / 20 + rel_slot` where 432000 = epoch length
//!    and 20 = slot length in seconds).
//!
//! When `byron_epoch_length > 0` (preview, preprod, custom), the caller provides
//! the epoch-slot multiplier directly:
//!   `absolute_slot = epoch * byron_epoch_length + rel_slot`
//!
//! This matches the behaviour in `crate::multi_era::decode_block_header`.
//!
//! # Byron transactions
//!
//! Byron transactions have a completely different format from Shelley+. Each tx
//! in the block body is a `TxPayload = [tx, witness]` pair. The tx body itself
//! is `[inputs, outputs, attributes]`.
//!
//! The tx hash is `blake2b_256(raw_tx_cbor)` — i.e. the raw CBOR bytes of the
//! `Tx` struct (NOT the `TxPayload` that includes witnesses).

use crate::decode::helpers::{read_hash32, read_word32};
use crate::decode::reader::Reader;
use crate::error::SerializationError;
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::block::{
    Block, BlockHeader, ByronBlockAux, ByronBodyProof, ByronDlgCert, ByronParamsUpdate,
    ByronUpdProposal, ByronUpdVote, OperationalCert, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionBody, TransactionInput, TransactionOutput,
    TransactionWitnessSet,
};
use dugite_primitives::value::{Lovelace, Value};
use num_traits::ToPrimitive;
use std::collections::BTreeMap;

// ============================================================================
// Mainnet Byron genesis constants (from the in-house decoder GenesisValues::mainnet())
// ============================================================================

/// Mainnet Byron epoch length in slots.
const MAINNET_BYRON_EPOCH_LENGTH: u64 = 432_000;

/// Mainnet Byron slot length in seconds.
const MAINNET_BYRON_SLOT_LENGTH: u64 = 20;

/// Compute absolute slot from (epoch, rel_slot) using the mainnet formula.
///
/// Matches `compute_absolute_slot_within_era(epoch, slot, 432000, 20)`:
/// `(epoch * 432000) / 20 + slot = epoch * 21600 + slot`.
///
/// Returns `u64::MAX` on overflow rather than panicking under debug overflow
/// checks — an adversarial Byron block can encode `epoch = u64::MAX` and
/// would otherwise abort the process. Real-world Byron epoch numbers are
/// bounded by a few hundred so saturation cannot affect production decoding.
#[inline]
fn mainnet_absolute_slot(epoch: u64, rel_slot: u64) -> u64 {
    epoch
        .saturating_mul(MAINNET_BYRON_EPOCH_LENGTH / MAINNET_BYRON_SLOT_LENGTH)
        .saturating_add(rel_slot)
}

// ============================================================================
// Header hash helpers
// ============================================================================

/// Compute the Byron main-block header hash from the raw header CBOR bytes.
///
/// The hash is `blake2b_256(cbor([1u16, raw_header_bytes]))`.
///
/// CBOR encoding:
/// - `0x82` — array(2)
/// - `0x19 0x00 0x01` — uint 1 (legacy decoder uses u16 encoding: major 1, 2-byte extra)
///
/// Wait: minicbor encodes where `(1u16, data)` encodes `1` as
/// u16 → CBOR major type 0 (unsigned int) with value 1. The minimal CBOR for
/// uint 1 is just `0x01`. Let's use that.
///
/// Actually `hash_cbor(&(1, self))` where `1` is a Rust integer
/// literal — minicbor will encode it as the smallest uint, which is `0x01`.
/// So the encoding is `[0x82, 0x01, <raw_header_bytes>]`.
fn byron_main_header_hash(raw_header_cbor: &[u8]) -> Hash32 {
    // Build: array(2) [uint(1), bstr(raw_header_cbor)]
    // But wait — the in-house KeepRaw<BlockHead> encodes itself as its raw bytes
    // WITHOUT a bstr wrapper. When you encode (1, keep_raw_value), you get:
    //   array(2)[uint(1), <keep_raw_cbor_as_is>]
    // So the input to blake2b is:
    //   [0x82, 0x01, ...raw_header_bytes...]
    let mut buf = Vec::with_capacity(2 + raw_header_cbor.len());
    buf.push(0x82); // array(2)
    buf.push(0x01); // uint(1)
    buf.extend_from_slice(raw_header_cbor);
    blake2b_256(&buf)
}

/// Compute the Byron EBB header hash from the raw header CBOR bytes.
///
/// The hash is `blake2b_256(cbor([0u16, raw_header_bytes]))`.
fn byron_ebb_header_hash(raw_header_cbor: &[u8]) -> Hash32 {
    let mut buf = Vec::with_capacity(2 + raw_header_cbor.len());
    buf.push(0x82); // array(2)
    buf.push(0x00); // uint(0)
    buf.extend_from_slice(raw_header_cbor);
    blake2b_256(&buf)
}

// ============================================================================
// Byron Tx decode
// ============================================================================

/// Read a single Byron TxInput.
///
/// Byron TxIn = `[0, #6.24(bytes .cbor ([txhash, txix]))]`
/// The outer tag is the input type discriminator (0 = PubKey input).
fn read_byron_tx_input(r: &mut Reader<'_>) -> Result<TransactionInput, SerializationError> {
    // Byron inputs are tagged with a discriminator at position 0.
    // CDDL: tx_in = [0, #6.24(bytes .cbor ([txhash, txix]))]
    let arr_len = r.read_array_header()?;
    match arr_len {
        Some(2) => {}
        _ => {
            return Err(SerializationError::CborDecode(
                "byron tx_in: expected array(2)".into(),
            ));
        }
    }
    // Discriminator (must be 0 for PubKey inputs)
    let disc = r.read_uint()?;
    if disc != 0 {
        return Err(SerializationError::CborDecode(format!(
            "byron tx_in: unknown discriminator {disc}"
        )));
    }
    // tag(24) wrapped CBOR containing [txhash, txix].
    // Collect to owned Vec to avoid lifetime entanglement with the outer reader.
    let inner_bytes: Vec<u8> = r.read_embedded_cbor_bytes()?.to_vec();
    // Decode the inner [txhash, txix]
    let mut inner_r = Reader::new(&inner_bytes);
    let inner_len = inner_r.read_array_header()?;
    match inner_len {
        Some(2) => {}
        _ => {
            return Err(SerializationError::CborDecode(
                "byron tx_in inner: expected array(2)".into(),
            ));
        }
    }
    let tx_hash = read_hash32(&mut inner_r)?;
    // `TxInUtxo TxId Word16` (cardano-ledger-byron `Chain/UTxO/Tx.hs:143`): a `Word16`, read
    // with the range-checked `decodeWord16`, never narrowed from a wider integer.
    let index = crate::decode::helpers::read_word16(&mut inner_r)? as u32;
    Ok(TransactionInput {
        transaction_id: tx_hash,
        index,
    })
}

/// Read a single Byron TxOutput.
///
/// Byron outputs use the format:
/// `tx_out = [address, amount]`
/// where `address = [addr_payload, crc32]` (a 2-element array).
#[cfg(test)]
fn read_byron_tx_output(r: &mut Reader<'_>) -> Result<TransactionOutput, SerializationError> {
    read_byron_tx_output_spanned(r)
}

/// One Byron `TxOut`.
///
/// The address is decoded the way the Byron era decodes it (any outer array
/// head, see [`dugite_primitives::address::ByronAddress::from_byron_era_wire_bytes`]),
/// NOT with the Shelley-onwards `Address::from_bytes` that requires header
/// `0x82`. The output carries the canonical bytes Byron's UTxO stores.
fn read_byron_tx_output_spanned(
    r: &mut Reader<'_>,
) -> Result<TransactionOutput, SerializationError> {
    // [address, coin]
    let arr_len = r.read_array_header()?;
    match arr_len {
        Some(2) => {}
        _ => {
            return Err(SerializationError::CborDecode(
                "byron tx_out: expected array(2)".into(),
            ));
        }
    }
    // Capture the raw bytes of the address CBOR (a CRC-protected array(2)).
    let addr_start = r.position();
    r.skip()?;
    let addr_raw = r.slice_from(addr_start).to_vec();

    let amount = r.read_uint()?;

    let byron = ByronAddress::from_byron_era_wire_bytes(&addr_raw)
        .map_err(|e| SerializationError::InvalidData(format!("byron output address: {e}")))?;
    Ok(TransactionOutput {
        address: Address::Byron(byron),
        value: Value::lovelace(amount),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: true,
        raw_cbor: None,
    })
}

/// `decodeListWith` (cardano-ledger-binary rev 95b369053fd3,
/// `Decoding/Decoder.hs` L553-557): `decodeListLenIndef`, then items to the
/// break. At Byron's decoder version (< 2) `decodeList` is this
/// (L537-543), so a transaction's inputs and outputs (`NonEmpty`,
/// `decodeNonEmptyList` L545-551 also refuses an empty list) and the block's
/// tx payload (`DecCBOR [a]`) are INDEFINITE-length lists; a definite one
/// (`8N ..`) is a decode failure. (The witness vector is the opposite:
/// `decodeVector` is `decodeListLen`, definite only; see `byron_witness`.)
fn read_byron_list<T>(
    r: &mut Reader<'_>,
    what: &str,
    mut item: impl FnMut(&mut Reader<'_>) -> Result<T, SerializationError>,
) -> Result<Vec<T>, SerializationError> {
    if let Some(n) = r.read_array_header()? {
        return Err(SerializationError::CborDecode(format!(
            "byron {what}: decodeListWith requires an indefinite-length list, got a definite list of {n}"
        )));
    }
    let mut out = Vec::new();
    while r.peek_byte() != Some(0xff) {
        out.push(item(r)?);
    }
    r.expect_break()?;
    Ok(out)
}

/// A Byron `VerificationKey`: cardano-crypto-wrapper rev 95b369053fd3,
/// `Cardano/Crypto/Signing/VerificationKey.hs` L88-97, `decCBOR = fmap VerificationKey
/// decCBORXPub`, `decCBORXPub = toCborError . CC.xpub =<< decodeBytesCanonical`.
/// cborg's `decodeBytesCanonical` (`Codec/CBOR/Read.hs`, `ConsumeBytesCanonical`) takes only
/// the DEFINITE byte-string heads `0x40..=0x5b` (an indefinite `0x5f` is a failure, as it is for
/// `decodeBytes`) and ALSO requires the length to be written in its shortest form
/// (`isIntCanonical`, L1648-1661: a `0x58` head needs a length above 0x17, `0x59` above 0xff,
/// `0x5a` above 0xffff, `0x5b` above 0xffffffff).
fn read_byron_vk(r: &mut Reader<'_>) -> Result<Vec<u8>, SerializationError> {
    let head = r.peek_byte();
    let bytes = r.read_bytes()?;
    let n = bytes.len() as u64;
    let canonical = match head {
        Some(0x58) => n > 0x17,
        Some(0x59) => n > 0xff,
        Some(0x5a) => n > 0xffff,
        Some(0x5b) => n > 0xffff_ffff,
        _ => true,
    };
    if !canonical {
        return Err(SerializationError::CborDecode(format!(
            "byron verification key: non-canonical length prefix for {n} bytes (decodeBytesCanonical)"
        )));
    }
    Ok(bytes.to_vec())
}

/// A Byron `Signature a`: `Cardano/Crypto/Signing/Signature.hs` L129-143,
/// `decCBORXSignature = toCborError . CC.xsignature =<< decCBOR` at `ByteString`, i.e.
/// `decodeBytes` (cardano-ledger-binary `Decoding/Decoder.hs` L353-363,
/// `ifDecoderVersionAtLeast 12 decodeBytesDefOrIndef decodeBytesDefinite`). Byron decodes at
/// version 1 (`fromByronCBOR`, `Decoding/DecCBOR.hs` L134-135, `byronProtVer`), so a chunked
/// (indefinite) string is refused; a non-shortest length is not.
fn read_byron_signature(r: &mut Reader<'_>) -> Result<Vec<u8>, SerializationError> {
    Ok(r.read_bytes()?.to_vec())
}

/// A CBOR head of `major` for `n`, in the shortest form (what `cborg` writes).
fn cbor_head(major: u8, n: u64) -> Vec<u8> {
    let m = major << 5;
    match n {
        0..=23 => vec![m | n as u8],
        24..=0xff => vec![m | 24, n as u8],
        0x100..=0xffff => {
            let mut v = vec![m | 25];
            v.extend((n as u16).to_be_bytes());
            v
        }
        0x1_0000..=0xffff_ffff => {
            let mut v = vec![m | 26];
            v.extend((n as u32).to_be_bytes());
            v
        }
        _ => {
            let mut v = vec![m | 27];
            v.extend(n.to_be_bytes());
            v
        }
    }
}

/// The Byron transaction id, `serializeCborHash` of the DECODED `Tx`.
///
/// cardano-ledger rev 95b369053fd3 `Cardano/Chain/UTxO/UTxO.hs` L176-188:
/// `txOutputUTxO` keys a transaction's outputs by `txId = serializeCborHash`,
/// `Crypto/Hashing.hs` L212-213 / L264-265: the hash of `serialize
/// byronProtVer` of the value, i.e. of the CANONICAL re-encoding of the `Tx`,
/// not of the bytes in the block. (The block's `TxProof`, the witness signing
/// data and the fee size use the original bytes: `recoverTxProof`,
/// `recoverSigData`, the `ATxAux` annotation.) Byron's encoders (`UTxO/Tx.hs`
/// L102-108, L164-169, L204-206):
///
/// * `Tx`: `array(3)` of inputs, outputs, attributes;
/// * `NonEmpty a`: `encCBOR . toList`, a list, which below encoder version 2
///   is INDEFINITE (`Encoding/Encoder.hs` L499-508);
/// * `TxIn`: `[0, #6.24(bytes(cbor [txid, ix]))]` with `ix :: Word16`;
/// * `TxOut`: `[address, lovelace]`, the address as `serialize'` writes it
///   (`ByronAddressPayload::canonical_wire_bytes`, already what the decoded
///   output holds) and the lovelace a minimal `Word64`;
/// * attributes: a definite `Map Word8 ByteString` in ascending key order
///   (`Encoder.hs` L397-408), every head minimal.
///
/// The decoder accepts wider heads wherever Haskell's `decodeListLen`,
/// `decodeWord*` and `decodeBytes` do (a `98 03` Tx head, `1b 00..` lovelace, a
/// wide `TxIn` array head, a wide `ix`), so a block can carry a transaction whose
/// id is NOT the hash of its bytes. For every canonically encoded transaction
/// (all of mainnet's) the two coincide.
fn byron_tx_id(
    inputs: &[TransactionInput],
    outputs: &[TransactionOutput],
    attributes: &[(u8, Vec<u8>)],
) -> Hash32 {
    let mut enc = vec![0x83, 0x9f];
    for input in inputs {
        let mut inner = vec![0x82, 0x58, 0x20];
        inner.extend_from_slice(input.transaction_id.as_bytes());
        inner.extend(cbor_head(0, u64::from(input.index)));
        enc.extend([0x82, 0x00, 0xd8, 0x18]);
        enc.extend(cbor_head(2, inner.len() as u64));
        enc.extend(inner);
    }
    enc.extend([0xff, 0x9f]);
    for output in outputs {
        enc.push(0x82);
        match &output.address {
            Address::Byron(b) => enc.extend_from_slice(&b.payload),
            // `read_byron_tx_output_spanned` only builds Byron addresses.
            other => enc.extend(other.to_bytes()),
        }
        enc.extend(cbor_head(0, output.value.coin.0));
    }
    enc.push(0xff);
    enc.extend(cbor_head(5, attributes.len() as u64));
    for (key, value) in attributes {
        enc.extend(cbor_head(0, u64::from(*key)));
        enc.extend(cbor_head(2, value.len() as u64));
        enc.extend_from_slice(value);
    }
    blake2b_256(&enc)
}

/// A Byron `TxAttributes` (`Attributes ()`, `Common/Attributes.hs` L129-130 +
/// L213-221): `decCBOR @(Map Word8 ByteString)` at Byron's decoder version
/// (< 2) is `decodeMapSkel`: a DEFINITE map whose keys are `Word8`, STRICTLY
/// increasing (`Decoder.hs` L726-760, L805-813), the values definite byte
/// strings.
fn read_byron_tx_attributes(r: &mut Reader<'_>) -> Result<Vec<(u8, Vec<u8>)>, SerializationError> {
    let n = r.read_map_header()?.ok_or_else(|| {
        SerializationError::CborDecode("byron tx attributes: indefinite-length map".into())
    })?;
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    for _ in 0..n {
        let key = r.read_uint()?;
        let key = u8::try_from(key).map_err(|_| {
            SerializationError::CborDecode(format!("byron tx attributes: key {key} is not a Word8"))
        })?;
        if out.last().is_some_and(|(prev, _)| *prev >= key) {
            return Err(SerializationError::CborDecode(
                "byron tx attributes: keys are not strictly increasing".into(),
            ));
        }
        // `DecCBOR BSL.ByteString = fromStrict <$> decodeBytes` (`DecCBOR.hs`
        // L424-426), and `decodeBytes` below decoder version 12 is
        // `decodeBytesDefinite` = cborg's `decodeBytes` (`Decoder.hs` L353-363):
        // an indefinite (chunked) byte string is refused at Byron's version 1.
        out.push((key, r.read_bytes()?.to_vec()));
    }
    Ok(out)
}

/// Decode a single Byron transaction from its raw CBOR bytes.
///
/// The raw bytes are from the `KeepRaw<Tx>` captured via `TxPayload.transaction`.
/// The tx hash is `blake2b_256(raw_tx_cbor)`.
///
/// Byron Tx format: `[inputs, outputs, attributes]`
/// `raw_witness_cbor` (the tx's witness vector, original bytes) is kept on the
/// transaction: the Byron ledger verifies the witnesses from it.
///
/// `raw_tx_aux_cbor` is the original bytes of the whole `TxAux`
/// (`[tx, witnesses]`, array head included). It becomes `Transaction::raw_cbor`:
/// cardano-ledger rev 95b369053fd3 `Cardano/Chain/UTxO/TxAux.hs` L108-115
/// annotates the `ATxAux` with exactly that span, and
/// `UTxO/Validation.hs` L189/L224-225 sizes the transaction (`TxTooLarge`, the
/// minimum fee) as `BS.length` of it. `raw_body_cbor` stays the `Tx` alone,
/// which is what the transaction id and the witness signatures cover.
fn decode_byron_tx(
    raw_tx_cbor: &[u8],
    raw_witness_cbor: &[u8],
    raw_tx_aux_cbor: &[u8],
) -> Result<Transaction, SerializationError> {
    let mut r = Reader::new(raw_tx_cbor);

    // [inputs, outputs, attributes]
    let arr_len = r.read_array_header()?;
    match arr_len {
        Some(3) => {}
        Some(n) => {
            return Err(SerializationError::CborDecode(format!(
                "byron tx: expected array(3), got array({n})"
            )));
        }
        None => {
            return Err(SerializationError::CborDecode(
                "byron tx: expected definite-length array(3)".into(),
            ));
        }
    }

    // Inputs: definite or indefinite array of tx_in
    let inputs = read_byron_list(&mut r, "tx inputs", read_byron_tx_input)?;
    if inputs.is_empty() {
        return Err(SerializationError::CborDecode(
            "byron tx inputs: decodeNonEmptyList: empty list found, expected non-empty".into(),
        ));
    }

    // Outputs: definite or indefinite array of tx_out
    let outputs: Vec<TransactionOutput> =
        read_byron_list(&mut r, "tx outputs", read_byron_tx_output_spanned)?;
    if outputs.is_empty() {
        return Err(SerializationError::CborDecode(
            "byron tx outputs: decodeNonEmptyList: empty list found, expected non-empty".into(),
        ));
    }

    // Attributes: a map (usually empty)
    let attributes = read_byron_tx_attributes(&mut r)?;
    let tx_hash = byron_tx_id(&inputs, &outputs, &attributes);

    let body = TransactionBody {
        inputs,
        outputs,
        fee: Lovelace(0), // Byron has no explicit fee field in the tx body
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
        guards: Vec::new(), // Dijkstra+
    };

    Ok(Transaction {
        hash: tx_hash,
        era: Era::Byron,
        body,
        witness_set: TransactionWitnessSet {
            vkey_witnesses: Vec::new(),
            native_scripts: Vec::new(),
            bootstrap_witnesses: Vec::new(),
            plutus_v1_scripts: Vec::new(),
            plutus_v2_scripts: Vec::new(),
            plutus_v3_scripts: Vec::new(),
            plutus_v4_scripts: Vec::new(),
            plutus_data: Vec::new(),
            redeemers: Vec::new(),
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: Some(raw_tx_aux_cbor.to_vec()),
        raw_body_cbor: Some(raw_tx_cbor.to_vec()),
        raw_witness_cbor: Some(raw_witness_cbor.to_vec()),
    })
}

// ============================================================================
// Byron delegation + update payload decode (#1084)
// ============================================================================
//
// Grounded in `cddl-spec/byron.cddl` (`cardano-ledger-byron` 1.2.0.0) — see
// `docs/superpowers/specs/2026-08-20-byron-delegation-update-state-design.md`
// §2.6 for the exact wire shapes reproduced below.

/// Read a Byron `[? x]` — a 0- or 1-element array encoding `Maybe x`.
///
/// Haskell's `Bi` instances for `Maybe` use `encodeListLen`, which is always
/// DEFINITE-length; this reader is therefore definite-only, matching every
/// other Byron structural reader in this file (`array(N)`, never
/// `array(indef)`, for a fixed-arity record).
fn read_byron_maybe<T>(
    r: &mut Reader<'_>,
    f: impl FnOnce(&mut Reader<'_>) -> Result<T, SerializationError>,
) -> Result<Option<T>, SerializationError> {
    match r.read_array_header()? {
        Some(0) => Ok(None),
        Some(1) => Ok(Some(f(r)?)),
        other => Err(SerializationError::CborDecode(format!(
            "byron maybe: expected array(0) or array(1), got {other:?}"
        ))),
    }
}

/// Read a `bigint` CDDL field (plain uint or CBOR bignum tag) as a `u64`,
/// hard-erroring above `u64::MAX` rather than truncating — a silent
/// truncation on a consensus-adjacent size limit is #952's shape.
fn read_bigint_u64(r: &mut Reader<'_>) -> Result<u64, SerializationError> {
    r.read_bigint()?.to_u64().ok_or_else(|| {
        SerializationError::CborDecode("byron bvermod: value exceeds u64::MAX".into())
    })
}

/// Read `bver = [u16, u16, u8]` (major, minor, alt protocol version).
fn read_bver(r: &mut Reader<'_>) -> Result<(u16, u16, u8), SerializationError> {
    let n = r.read_array_header()?;
    if !matches!(n, Some(3)) {
        return Err(SerializationError::CborDecode(format!(
            "byron bver: expected array(3), got {n:?}"
        )));
    }
    let major = r.read_uint()?;
    let minor = r.read_uint()?;
    let alt = r.read_uint()?;
    let major = u16::try_from(major)
        .map_err(|_| SerializationError::CborDecode("byron bver: major exceeds u16".into()))?;
    let minor = u16::try_from(minor)
        .map_err(|_| SerializationError::CborDecode("byron bver: minor exceeds u16".into()))?;
    let alt = u8::try_from(alt)
        .map_err(|_| SerializationError::CborDecode("byron bver: alt exceeds u8".into()))?;
    Ok((major, minor, alt))
}

/// Read one `dlg` element:
/// `[epoch: u64, issuer: pubkey, delegate: pubkey, certificate: signature]`.
///
/// `epoch_raw` (issue #1092, design doc §3.2) captures the epoch element's
/// raw wire bytes — `Certificate.hs::isValid` signs the epoch's own
/// `serialize'`d annotation, not a fresh re-encode of the decoded `u64`.
fn read_byron_dlg_cert(r: &mut Reader<'_>) -> Result<ByronDlgCert, SerializationError> {
    let n = r.read_array_header()?;
    if !matches!(n, Some(4)) {
        return Err(SerializationError::CborDecode(format!(
            "byron dlg cert: expected array(4), got {n:?}"
        )));
    }
    let epoch_start = r.position();
    let epoch = r.read_uint()?;
    let epoch_raw = r.slice_from(epoch_start).to_vec();
    let issuer_vk = read_byron_vk(r)?;
    let delegate_vk = read_byron_vk(r)?;
    let signature = read_byron_signature(r)?;
    Ok(ByronDlgCert {
        epoch,
        issuer_vk,
        delegate_vk,
        signature,
        epoch_raw,
    })
}

/// Read `dlgPayload = [* dlg]`.
///
/// `Delegation.Payload` is `[Certificate]` read with `decCBOR` (`Delegation/Payload.hs`
/// L77-80, `annotatedDecoder decCBOR`), i.e. `DecCBOR [a]` = `decodeList` (cardano-ledger-binary
/// `DecCBOR.hs` L446-448), which at Byron's decoder version 1 is `decodeListWith`: an
/// INDEFINITE list only (`Decoder.hs` L537-543, L553-557). A definite list is refused.
fn read_byron_dlg_payload(r: &mut Reader<'_>) -> Result<Vec<ByronDlgCert>, SerializationError> {
    read_byron_list(r, "delegation payload", read_byron_dlg_cert)
}

/// Read `blockSig = [2, [dlg, signature]]` (`Header.hs:648-701`,
/// `ABlockSignature`/`DecCBOR (ABlockSignature ByteSpan)`).
///
/// Tag 2 (heavyweight-delegation-backed signature) is the ONLY variant the
/// pinned decoder accepts: `EncCBOR BlockSignature` unconditionally emits
/// `[2, ...]` ("Tag 0 was previously used for BlockSignature (no
/// delegation)... Tag 1 was previously used for BlockPSignatureLight" — both
/// dead), and `DecCBOR` hard-rejects any other tag with
/// `DecoderErrorUnknownTag`. No conforming implementation can have ever
/// produced anything else, so this decoder does the same: an unknown tag is
/// a decode error, not a lenient skip.
///
/// Returns the embedded certificate's DELEGATE key
/// (`Delegation.delegateVK cert`) — this is upstream's
/// `headerIssuer`/`blockIssuer` (`Header.hs:274-276`), NOT the raw
/// `issuer_pubkey` read from consensus-data field 1 — see
/// [`dugite_primitives::block::ByronBlockAux::delegate_pubkey`]'s doc for why
/// the two are different fields — and the block's own signature bytes
/// (issue #1092, design doc §2.5; previously discarded here).
fn read_byron_block_sig(r: &mut Reader<'_>) -> Result<(Vec<u8>, Vec<u8>), SerializationError> {
    let outer = r.read_array_header()?;
    if !matches!(outer, Some(2)) {
        return Err(SerializationError::CborDecode(format!(
            "byron block_sig: expected array(2), got {outer:?}"
        )));
    }
    let tag = r.read_uint()?;
    if tag != 2 {
        return Err(SerializationError::CborDecode(format!(
            "byron block_sig: unknown tag {tag} (only the heavyweight-delegation \
             tag 2 has ever been emitted by a conforming encoder)"
        )));
    }
    let inner = r.read_array_header()?;
    if !matches!(inner, Some(2)) {
        return Err(SerializationError::CborDecode(format!(
            "byron block_sig: expected inner array(2), got {inner:?}"
        )));
    }
    let cert = read_byron_dlg_cert(r)?;
    // signature :: Signature ToSign — the block's own signature, raw bytes.
    let signature = read_byron_signature(r)?;
    Ok((cert.delegate_vk, signature))
}

/// Read `bvermod` — the 14-field sparse protocol-parameter update record.
/// Every field is `[? x]`. See [`ByronParamsUpdate`]'s doc for why
/// `txFeePolicy` is captured raw rather than parsed.
fn read_byron_bvermod(r: &mut Reader<'_>) -> Result<ByronParamsUpdate, SerializationError> {
    let n = r.read_array_header()?;
    if !matches!(n, Some(14)) {
        return Err(SerializationError::CborDecode(format!(
            "byron bvermod: expected array(14), got {n:?}"
        )));
    }
    let script_version = read_byron_maybe(r, |r| {
        let v = r.read_uint()?;
        u16::try_from(v)
            .map_err(|_| SerializationError::CborDecode("byron scriptVersion exceeds u16".into()))
    })?;
    let slot_duration = read_byron_maybe(r, read_bigint_u64)?;
    let max_block_size = read_byron_maybe(r, read_bigint_u64)?;
    let max_header_size = read_byron_maybe(r, read_bigint_u64)?;
    let max_tx_size = read_byron_maybe(r, read_bigint_u64)?;
    let max_proposal_size = read_byron_maybe(r, read_bigint_u64)?;
    let mpc_thd = read_byron_maybe(r, |r| r.read_uint())?;
    let heavy_del_thd = read_byron_maybe(r, |r| r.read_uint())?;
    let update_vote_thd = read_byron_maybe(r, |r| r.read_uint())?;
    let update_proposal_thd = read_byron_maybe(r, |r| r.read_uint())?;
    let update_implicit = read_byron_maybe(r, |r| r.read_uint())?;
    let soft_fork_rule = read_byron_maybe(r, |r| {
        let n = r.read_array_header()?;
        if !matches!(n, Some(3)) {
            return Err(SerializationError::CborDecode(format!(
                "byron softForkRule: expected array(3), got {n:?}"
            )));
        }
        Ok((r.read_uint()?, r.read_uint()?, r.read_uint()?))
    })?;
    let tx_fee_policy = read_byron_maybe(r, |r| {
        let start = r.position();
        r.skip()?;
        Ok(r.slice_from(start).to_vec())
    })?;
    let unlock_stake_epoch = read_byron_maybe(r, |r| r.read_uint())?;
    Ok(ByronParamsUpdate {
        script_version,
        slot_duration,
        max_block_size,
        max_header_size,
        max_tx_size,
        max_proposal_size,
        mpc_thd,
        heavy_del_thd,
        update_vote_thd,
        update_proposal_thd,
        update_implicit,
        soft_fork_rule,
        tx_fee_policy,
        unlock_stake_epoch,
    })
}

/// Read `upprop = [bver, bvermod, softwareVersion, data, attributes, from, signature]`.
///
/// `up_id` is `blake2b_256` over this proposal's OWN raw CBOR span, captured
/// via the same start/end-position discipline `KeepRaw` uses elsewhere in
/// this decoder (`recoverUpId = hashDecoded`).
///
/// **Deviation from the design doc's `ByronUpdProposal` field list**: the
/// doc's §3.1 sketch omits the proposer key (`from`), but §2.4's own
/// registration rule requires it — `registerProposal` rejects a proposal
/// whose `from` key does not resolve (via `Delegation.memberR`) to a genesis
/// key. That check is unimplementable without capturing the field, so it is
/// captured here as `proposer_vk` even though the doc's struct sketch did
/// not list it.
fn read_byron_upprop(r: &mut Reader<'_>) -> Result<ByronUpdProposal, SerializationError> {
    let start = r.position();
    let n = r.read_array_header()?;
    if !matches!(n, Some(7)) {
        return Err(SerializationError::CborDecode(format!(
            "byron upprop: expected array(7), got {n:?}"
        )));
    }
    // `body_span` (issue #1092, design doc §4.1) starts HERE — right after
    // the real array(7) header — and ends after `attributes` below, i.e.
    // elements 0-4 only, matching `recoverProposalSignedBytes`'s body
    // annotation (a DIFFERENT span from `up_id`'s, which starts at `start`
    // above and covers all 7 elements plus the real header).
    let body_start = r.position();
    let protocol_version = read_bver(r)?;
    let params_update = read_byron_bvermod(r)?;
    // softwareVersion = [text, u32]
    let sv_arr = r.read_array_header()?;
    if !matches!(sv_arr, Some(2)) {
        return Err(SerializationError::CborDecode(format!(
            "byron upprop softwareVersion: expected array(2), got {sv_arr:?}"
        )));
    }
    let sv_name = r.read_str_owned()?;
    let sv_number = r.read_uint()?;
    let sv_number = u32::try_from(sv_number).map_err(|_| {
        SerializationError::CborDecode("byron softwareVersion number exceeds u32".into())
    })?;
    // data: { * text => [hash,hash,hash,hash] } — the values feed only the raw
    // span the up_id hash is computed over; the KEYS are the system tags
    // `registerSoftwareUpdate` checks.
    // `Map SystemTag Metadata` at Byron's decoder version (< 2) is
    // `decodeMapSkel` (cardano-ledger-binary rev 95b369053fd3 `Decoder.hs`
    // L805-813, L726-760): a DEFINITE map whose keys are STRICTLY increasing
    // (`Text`'s `Ord`: UTF-8 bytes, i.e. code points). An indefinite map, a
    // repeated key or an out-of-order key is a decode failure.
    let mut software_metadata_tags: Vec<String> = Vec::new();
    let n = r.read_map_header()?.ok_or_else(|| {
        SerializationError::CborDecode("byron upprop data: indefinite-length map".into())
    })?;
    for _ in 0..n {
        let tag = r.read_str_owned()?;
        if software_metadata_tags
            .last()
            .is_some_and(|prev| prev.as_bytes() >= tag.as_bytes())
        {
            return Err(SerializationError::CborDecode(
                "byron upprop data: keys are not strictly increasing".into(),
            ));
        }
        software_metadata_tags.push(tag);
        r.skip()?;
    }
    // attributes — opaque, same reason.
    r.skip()?;
    let body_span = r.slice_from(body_start).to_vec();
    // from: pubkey — the proposer's key (see doc comment above).
    let proposer_vk = read_byron_vk(r)?;
    // signature — captured (issue #1092, design doc §4.1; previously discarded).
    let signature = read_byron_signature(r)?;

    let raw = r.slice_from(start);
    let up_id = blake2b_256(raw);
    let encoded_len = raw.len() as u64;

    Ok(ByronUpdProposal {
        up_id,
        encoded_len,
        protocol_version,
        params_update,
        software_version: (sv_name, sv_number),
        software_metadata_tags,
        proposer_vk,
        body_span,
        signature,
    })
}

/// Read one `upvote = [voter: pubkey, proposalId: updid, vote: bool, signature]`.
///
/// The `vote: bool` element is decoded and discarded — matching upstream,
/// whose pinned decoder does `void $ decCBOR @Bool` (negative voting does
/// not exist in Byron; see the design doc §2.6).
fn read_byron_upvote(r: &mut Reader<'_>) -> Result<ByronUpdVote, SerializationError> {
    let n = r.read_array_header()?;
    if !matches!(n, Some(4)) {
        return Err(SerializationError::CborDecode(format!(
            "byron upvote: expected array(4), got {n:?}"
        )));
    }
    let voter_vk = read_byron_vk(r)?;
    // proposalId — span captured (issue #1092, design doc §4.2): the vote
    // signs the element's own raw wire bytes, header included, not a
    // re-encode of the decoded `Hash32`.
    let proposal_id_start = r.position();
    let proposal_id = read_hash32(r)?;
    let proposal_id_raw = r.slice_from(proposal_id_start).to_vec();
    let _vote = r.read_bool()?;
    let signature = read_byron_signature(r)?;
    Ok(ByronUpdVote {
        voter_vk,
        proposal_id,
        signature,
        proposal_id_raw,
    })
}

/// Read `updPayload = [proposal: [? upprop], votes: [* upvote]]` — arity 2,
/// proposal FIRST (the wire order the design doc's §2.6 CDDL pins; a
/// synthetic test fixture in this file's own test module had this backwards
/// before #1084).
fn read_byron_upd_payload(
    r: &mut Reader<'_>,
) -> Result<(Option<ByronUpdProposal>, Vec<ByronUpdVote>), SerializationError> {
    let n = r.read_array_header()?;
    if !matches!(n, Some(2)) {
        return Err(SerializationError::CborDecode(format!(
            "byron updPayload: expected array(2), got {n:?}"
        )));
    }
    let proposal = read_byron_maybe(r, read_byron_upprop)?;
    // `payloadVotes :: [AVote a]` is `decCBOR` (`Update/Payload.hs` L93-97): `decodeList` at
    // version 1, an INDEFINITE list only, like the delegation payload.
    let votes = read_byron_list(r, "update votes", read_byron_upvote)?;
    Ok((proposal, votes))
}

// ============================================================================
// Byron body proof (header <-> body binding)
// ============================================================================

/// Largest power of two strictly smaller than `n` (`Merkle.hs::powerOfTwo`):
/// an exact power of two is halved, anything else is rounded down to its
/// highest set bit. `n >= 2` here (a single leaf never splits).
fn merkle_power_of_two(n: usize) -> usize {
    if n & (n - 1) == 0 {
        n >> 1
    } else {
        1usize << (usize::BITS - 1 - n.leading_zeros())
    }
}

/// `Cardano.Chain.Common.Merkle::mkMerkleTreeDecoded` + `mtRoot` over
/// already-hashed leaves. `leaves[i] = blake2b_256(0x00 || raw_tx_i)`
/// (`mkLeafDecoded`); a branch is `blake2b_256(0x01 || left || right)`
/// (`mkRoot`); an empty tree's root is `blake2b_256("")` (`emptyHash`).
fn byron_merkle_root(leaves: &[Hash32]) -> Hash32 {
    fn go(leaves: &[Hash32]) -> Hash32 {
        if leaves.len() == 1 {
            return leaves[0];
        }
        let i = merkle_power_of_two(leaves.len());
        let (l, r) = leaves.split_at(i);
        let (l, r) = (go(l), go(r));
        let mut buf = [0u8; 65];
        buf[0] = 0x01;
        buf[1..33].copy_from_slice(l.as_bytes());
        buf[33..].copy_from_slice(r.as_bytes());
        blake2b_256(&buf)
    }
    if leaves.is_empty() {
        blake2b_256(&[])
    } else {
        go(leaves)
    }
}

/// `blake2b_256(0x00 || raw_tx)` -- `mkLeafDecoded` over the transaction's own
/// annotated span.
fn byron_merkle_leaf(raw_tx: &[u8]) -> Hash32 {
    let mut buf = Vec::with_capacity(1 + raw_tx.len());
    buf.push(0x00);
    buf.extend_from_slice(raw_tx);
    blake2b_256(&buf)
}

/// Decode the header's claimed body proof (`Proof`, `Proof.hs` `DecCBOR`):
/// `array(4) [array(3) [uint count, bytes32 root, bytes32 witnessesHash],
/// ssc, bytes32 delegation, bytes32 update]`. `ssc` is skipped -- the
/// comparison never reads it (`proofSsc = SscProof` is a constant).
///
/// Returns `None` for anything else; the caller treats `None` as a mismatch
/// in validating mode only.
fn read_claimed_body_proof(raw: &[u8]) -> Option<ByronBodyProof> {
    let mut r = Reader::new(raw);
    if !matches!(r.read_array_header().ok()?, Some(4)) {
        return None;
    }
    if !matches!(r.read_array_header().ok()?, Some(3)) {
        return None;
    }
    let tx_count = r.read_uint().ok()?;
    let tx_root = read_hash32(&mut r).ok()?;
    let witnesses_hash = read_hash32(&mut r).ok()?;
    r.skip().ok()?; // ssc
    let dlg_hash = read_hash32(&mut r).ok()?;
    let upd_hash = read_hash32(&mut r).ok()?;
    if r.position() != raw.len() {
        return None;
    }
    Some(ByronBodyProof {
        tx_count,
        tx_root,
        witnesses_hash,
        dlg_hash,
        upd_hash,
    })
}

// ============================================================================
// Byron main block decoder
// ============================================================================

/// Decode a Byron main-chain block from the inner CBOR (after envelope stripping).
///
/// `inner_cbor` is the raw bytes of the inner value returned by
/// `decode_block_envelope`, i.e. the CBOR starting at the `block` structure:
///   `block = [header, body, extra]`
///
/// `byron_epoch_length` controls slot computation — see module doc.
pub fn decode_byron_main_block(
    inner_cbor: &[u8],
    byron_epoch_length: u64,
) -> Result<Block, SerializationError> {
    let mut r = Reader::new(inner_cbor);

    // block = [header, body, extra]
    let block_arr = r.read_array_header()?;
    if !matches!(block_arr, Some(3)) {
        return Err(SerializationError::CborDecode(format!(
            "byron main block: expected array(3), got {block_arr:?}"
        )));
    }

    // -------------------------------------------------------------------------
    // 1. Header (KeepRaw — we need its raw bytes for the hash)
    // -------------------------------------------------------------------------
    let header_start = r.position();
    // header = [protocol_magic, prev_hash, body_proof, consensus_data, extra_data]
    let hdr_arr = r.read_array_header()?;
    if !matches!(hdr_arr, Some(5)) {
        return Err(SerializationError::CborDecode(format!(
            "byron main block header: expected array(5), got {hdr_arr:?}"
        )));
    }

    // field 0: protocol_magic (uint)
    let _protocol_magic = r.read_uint()?;

    // field 1: prev_hash (32 bytes) — span captured for the block-signature
    // message (issue #1092, design doc §2.2).
    let prev_hash_start = r.position();
    let prev_hash = read_hash32(&mut r)?;
    let prev_hash_raw = r.slice_from(prev_hash_start).to_vec();

    // field 2: body_proof -- span captured; decoded below into
    // `claimed_body_proof` for the header-body binding check
    // (`validateHeaderMatchesBody`).
    let body_proof_start = r.position();
    r.skip()?;
    let body_proof_raw = r.slice_from(body_proof_start).to_vec();

    // field 3: consensus_data = [slot_id, issuer_pubkey, difficulty, block_sig]
    //   slot_id = [epoch, rel_slot]
    //   difficulty = [uint]
    let cons_arr = r.read_array_header()?;
    if !matches!(cons_arr, Some(4)) {
        return Err(SerializationError::CborDecode(format!(
            "byron main block consensus_data: expected array(4), got {cons_arr:?}"
        )));
    }
    // slot_id = [epoch, rel_slot] — span captured (consensus-data element 0,
    // part of the block-signature message; element 1, issuer_pubkey below,
    // and element 3, block_sig, are EXCLUDED from that message).
    let slot_id_start = r.position();
    let slot_id_arr = r.read_array_header()?;
    if !matches!(slot_id_arr, Some(2)) {
        return Err(SerializationError::CborDecode(format!(
            "byron main block slot_id: expected array(2), got {slot_id_arr:?}"
        )));
    }
    let epoch = r.read_uint()?;
    let rel_slot = r.read_uint()?;
    let slot_id_raw = r.slice_from(slot_id_start).to_vec();

    // issuer_pubkey — the block issuer's 64-byte extended verification key.
    // Captured for `ByronBlockAux` (#1084), which keys the per-block update
    // endorsement by it, and (#1092) is the GENESIS key the block-signature
    // sign-tag is built from — see the design doc §3.1's hazard note: this
    // is NOT wired into `BlockHeader.issuer_vkey`, which feeds the Shelley
    // `bprev` overlay-schedule read at the era seam and must stay empty for
    // Byron.
    let issuer_pubkey = read_byron_vk(&mut r)?;

    // difficulty = [uint] — span captured (consensus-data element 2, part of
    // the block-signature message).
    let difficulty_start = r.position();
    let diff_arr = r.read_array_header()?;
    if !matches!(diff_arr, Some(1)) {
        return Err(SerializationError::CborDecode(format!(
            "byron main block difficulty: expected array(1), got {diff_arr:?}"
        )));
    }
    let block_number = r.read_uint()?;
    let difficulty_raw = r.slice_from(difficulty_start).to_vec();

    // block_sig = [2, [dlg_cert, signature]] — decoded (not skipped) as of
    // #1084. The embedded certificate's DELEGATE key is `headerIssuer`
    // (`Header.hs:274-276`), which `apply_update_payload` must hash for this
    // block's per-block update endorsement — NOT `issuer_pubkey` above. The
    // block's own signature bytes are now also captured (issue #1092,
    // design doc §2.5) rather than discarded.
    let (delegate_pubkey, block_signature) = read_byron_block_sig(&mut r)?;

    // field 4: extra_data = [blockVersion: bver, softwareVersion, attributes, extraProof]
    // — span captured as a WHOLE (header included), matching the design
    // doc §2.2's "the whole extra-data array(4)".
    let extra_data_start = r.position();
    let ed_arr = r.read_array_header()?;
    if !matches!(ed_arr, Some(4)) {
        return Err(SerializationError::CborDecode(format!(
            "byron main block extra_data: expected array(4), got {ed_arr:?}"
        )));
    }
    // blockVersion — the protocol version this block's issuer ENDORSES.
    let block_version = read_bver(&mut r)?;
    r.skip()?; // softwareVersion
    r.skip()?; // attributes
    r.skip()?; // extraProof
    let extra_data_raw = r.slice_from(extra_data_start).to_vec();

    let header_raw = r.slice_from(header_start);
    let header_hash = byron_main_header_hash(header_raw);

    // `Header.hs::recoverSignedBytes`'s payload, MINUS the leading
    // `SignBlock` tag: the tag needs the network magic, which this decoder
    // does not carry — the ledger-layer verifier prepends it (issue #1092,
    // design doc §2.2).
    let mut block_signed_bytes = Vec::with_capacity(
        1 + prev_hash_raw.len()
            + body_proof_raw.len()
            + slot_id_raw.len()
            + difficulty_raw.len()
            + extra_data_raw.len(),
    );
    block_signed_bytes.push(0x85); // synthetic array(5) header, per upstream's own comment
    block_signed_bytes.extend_from_slice(&prev_hash_raw);
    block_signed_bytes.extend_from_slice(&body_proof_raw);
    block_signed_bytes.extend_from_slice(&slot_id_raw);
    block_signed_bytes.extend_from_slice(&difficulty_raw);
    block_signed_bytes.extend_from_slice(&extra_data_raw);

    // -------------------------------------------------------------------------
    // 2. Body — decode transactions
    // -------------------------------------------------------------------------
    // body = [tx_payload, ssc, dlg_payload, upd_payload]
    let body_arr = r.read_array_header()?;
    if !matches!(body_arr, Some(4)) {
        return Err(SerializationError::CborDecode(format!(
            "byron main block body: expected array(4), got {body_arr:?}"
        )));
    }

    // tx_payload: array of TxPayload
    // TxPayload = [tx_KeepRaw, witness_KeepRaw]
    //
    // Body-proof inputs (`recoverTxProof`): one Merkle leaf per tx's raw span,
    // and the witnesses' raw spans for the `0x9f .. 0xff` hash.
    let mut merkle_leaves: Vec<Hash32> = Vec::new();
    let mut witnesses_buf: Vec<u8> = vec![0x9f];
    let transactions = read_byron_list(&mut r, "tx payload", |r| {
        // TxPayload = [tx, witness]
        let tx_aux_start = r.position();
        let tp_arr = r.read_array_header()?;
        if !matches!(tp_arr, Some(2)) {
            return Err(SerializationError::CborDecode(format!(
                "byron tx_payload: expected array(2), got {tp_arr:?}"
            )));
        }
        // tx: KeepRaw<Tx> — raw CBOR bytes of the Tx struct
        let tx_start = r.position();
        r.skip()?;
        let raw_tx = r.slice_from(tx_start);
        // witness: KeepRaw<Witnesses> — skip for now
        let witness_start = r.position();
        r.skip()?;
        let raw_witness = r.slice_from(witness_start);
        let raw_tx_aux = r.slice_from(tx_aux_start);
        merkle_leaves.push(byron_merkle_leaf(raw_tx));
        witnesses_buf.extend_from_slice(raw_witness);
        decode_byron_tx(raw_tx, raw_witness, raw_tx_aux)
    })?;
    witnesses_buf.push(0xff);
    let tx_count = transactions.len() as u64;

    // ssc — dead subsystem, no oracle output; stays skipped (design doc §3.6).
    r.skip()?;
    // dlgPayload / updPayload (#1084) — decoded into `ByronBlockAux`.
    let dlg_start = r.position();
    let dlg_certs = read_byron_dlg_payload(&mut r)?;
    let dlg_raw = r.slice_from(dlg_start);
    let upd_start = r.position();
    let (upd_proposal, upd_votes) = read_byron_upd_payload(&mut r)?;
    let upd_raw = r.slice_from(upd_start);

    // `recoverProof` (`Block/Proof.hs`): every element hashes its own wire
    // span -- `hashDecoded`, not a re-encode.
    let recovered_body_proof = ByronBodyProof {
        tx_count,
        tx_root: byron_merkle_root(&merkle_leaves),
        witnesses_hash: blake2b_256(&witnesses_buf),
        dlg_hash: blake2b_256(dlg_raw),
        upd_hash: blake2b_256(upd_raw),
    };
    let claimed_body_proof = read_claimed_body_proof(&body_proof_raw);

    // -------------------------------------------------------------------------
    // 3. Extra (skip)
    // -------------------------------------------------------------------------
    r.skip()?;

    // -------------------------------------------------------------------------
    // Compute slot
    // -------------------------------------------------------------------------
    let slot = if byron_epoch_length > 0 {
        // Saturating arithmetic: an adversarial Byron block can encode
        // arbitrary u64 values for `epoch`/`rel_slot`, and the fuzz target
        // is built with debug overflow checks; plain `*` / `+` would abort
        // the process. Production Byron epoch numbers are bounded by a few
        // hundred so saturation never affects valid blocks.
        SlotNo(
            epoch
                .saturating_mul(byron_epoch_length)
                .saturating_add(rel_slot),
        )
    } else {
        SlotNo(mainnet_absolute_slot(epoch, rel_slot))
    };

    let header = BlockHeader {
        header_hash,
        prev_hash,
        issuer_vkey: Vec::new(),
        vrf_vkey: Vec::new(),
        vrf_result: VrfOutput {
            output: Vec::new(),
            proof: Vec::new(),
        },
        block_number: BlockNo(block_number),
        slot,
        epoch_nonce: Hash32::ZERO,
        body_size: 0,
        body_hash: Hash32::ZERO,
        operational_cert: OperationalCert {
            hot_vkey: Vec::new(),
            sequence_number: 0,
            kes_period: 0,
            sigma: Vec::new(),
        },
        protocol_version: ProtocolVersion { major: 1, minor: 0 },
        kes_signature: Vec::new(),
        nonce_vrf_output: Vec::new(),
        nonce_vrf_proof: Vec::new(),
        header_protocol: dugite_primitives::block::HeaderProtocol::Byron,
        leios: None,
    };

    let byron_aux = ByronBlockAux {
        protocol_version: block_version,
        issuer_pubkey,
        delegate_pubkey,
        block_signature,
        block_signed_bytes,
        dlg_certs,
        upd_proposal,
        upd_votes,
        claimed_body_proof,
        recovered_body_proof,
    };

    Ok(Block {
        header,
        transactions,
        era: Era::Byron,
        raw_cbor: None, // set by caller from full block CBOR
        byron: Some(Box::new(byron_aux)),
        dijkstra: None,
    })
}

// ============================================================================
// Byron EBB decoder
// ============================================================================

/// Decode a Byron epoch boundary block from the inner CBOR (after envelope stripping).
///
/// EBBs have no transactions and no Praos fields. They carry only a boundary
/// header with the epoch/difficulty and the previous hash.
///
/// `inner_cbor` is the CBOR of the `ebb = [header, body, extra]` structure.
pub fn decode_byron_ebb_block(
    inner_cbor: &[u8],
    byron_epoch_length: u64,
) -> Result<Block, SerializationError> {
    let mut r = Reader::new(inner_cbor);

    // ebb = [header, body, extra]
    let block_arr = r.read_array_header()?;
    if !matches!(block_arr, Some(3)) {
        return Err(SerializationError::CborDecode(format!(
            "byron ebb: expected array(3), got {block_arr:?}"
        )));
    }

    // -------------------------------------------------------------------------
    // 1. Header
    // -------------------------------------------------------------------------
    let header_start = r.position();
    // header = [protocol_magic, prev_hash, body_proof, consensus_data, extra_data]
    let hdr_arr = r.read_array_header()?;
    if !matches!(hdr_arr, Some(5)) {
        return Err(SerializationError::CborDecode(format!(
            "byron ebb header: expected array(5), got {hdr_arr:?}"
        )));
    }

    // field 0: protocol_magic
    let _protocol_magic = r.read_uint()?;

    // field 1: prev_hash (32 bytes)
    let prev_hash = read_hash32(&mut r)?;

    // field 2: body_proof (32-byte hash — skip)
    r.skip()?;

    // field 3: consensus_data = [epoch :: uint, difficulty :: [uint]]
    //
    // Matches Haskell `ABoundaryConsensusData` in
    // `cardano-ledger-byron/Cardano.Chain.Block.Boundary`:
    //   ABoundaryConsensusData { boundaryEpoch :: EpochNumber,
    //                            boundaryDifficulty :: ChainDifficulty }
    // `ChainDifficulty` is itself encoded as `array(1) [uint]`, so the on-wire
    // shape is `array(2) [uint(epoch), array(1)[uint(difficulty)]]`.
    //
    // Issue #613: this was previously decoded as `[array(1)[epoch], array(1)[difficulty]]`
    // which doesn't match the real wire and broke every preprod EBB.
    let cons_arr = r.read_array_header()?;
    if !matches!(cons_arr, Some(2)) {
        return Err(SerializationError::CborDecode(format!(
            "byron ebb consensus_data: expected array(2), got {cons_arr:?}"
        )));
    }
    let epoch = r.read_uint()?;

    // difficulty = [uint]
    let diff_arr = r.read_array_header()?;
    if !matches!(diff_arr, Some(1)) {
        return Err(SerializationError::CborDecode(format!(
            "byron ebb difficulty: expected array(1), got {diff_arr:?}"
        )));
    }
    let block_number = r.read_uint()?;

    // field 4: extra_data (skip)
    r.skip()?;

    let header_raw = r.slice_from(header_start);
    let header_hash = byron_ebb_header_hash(header_raw);

    // -------------------------------------------------------------------------
    // 2. Body — EBBs have stakeholder IDs only, no transactions
    // -------------------------------------------------------------------------
    r.skip()?;

    // -------------------------------------------------------------------------
    // 3. Extra (skip)
    // -------------------------------------------------------------------------
    r.skip()?;

    // EBBs use slot 0 of their epoch.
    let slot = if byron_epoch_length > 0 {
        // Saturating: see the matching note in `decode_byron_main_block` —
        // adversarial inputs may encode huge `epoch` values that overflow
        // `u64::MAX` under debug arithmetic.
        SlotNo(epoch.saturating_mul(byron_epoch_length))
    } else {
        SlotNo(mainnet_absolute_slot(epoch, 0))
    };

    let header = BlockHeader {
        header_hash,
        prev_hash,
        issuer_vkey: Vec::new(),
        vrf_vkey: Vec::new(),
        vrf_result: VrfOutput {
            output: Vec::new(),
            proof: Vec::new(),
        },
        block_number: BlockNo(block_number),
        slot,
        epoch_nonce: Hash32::ZERO,
        body_size: 0,
        body_hash: Hash32::ZERO,
        operational_cert: OperationalCert {
            hot_vkey: Vec::new(),
            sequence_number: 0,
            kes_period: 0,
            sigma: Vec::new(),
        },
        protocol_version: ProtocolVersion { major: 1, minor: 0 },
        kes_signature: Vec::new(),
        nonce_vrf_output: Vec::new(),
        nonce_vrf_proof: Vec::new(),
        header_protocol: dugite_primitives::block::HeaderProtocol::Byron,
        leios: None,
    };

    Ok(Block {
        header,
        transactions: Vec::new(),
        era: Era::Byron,
        raw_cbor: None,
        // EBBs have no body — no `dlgPayload`/`updPayload` to carry.
        byron: None,
        dijkstra: None,
    })
}

// ============================================================================
// Header decoder
// ============================================================================

/// What chain sync reads of a Byron header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByronHeaderFields {
    pub prev_hash: Hash32,
    pub epoch: u64,
    /// 0 in a boundary block's.
    pub rel_slot: u64,
    pub difficulty: u64,
}

/// Decode a Byron header that stands alone, as the ChainSync envelope carries it: every
/// field is read and nothing may follow the last one.
///
/// It takes what cardano-node takes, no more and no less (cardano-ledger `8af7a3a915`,
/// `Cardano/Chain/Block/Header.hs`; Byron decodes at version 1, so every size is definite,
/// while a length or a number may be written wider than it needs):
///
/// ```haskell
/// decCBORAHeader epochSlots =                                             -- L351-377
///   enforceSize "Header" 5
///     decCBORAnnotated  decCBORAnnotated  decCBORAnnotated                -- magic, parent, proof
///     enforceSize "ConsensusData" 4 ..                                    -- slot, key, difficulty, signature
///     decCBORBlockVersions
/// decCBORBlockVersions = enforceSize "BlockVersions" 4                    -- L392-395
///   (,) <$> decCBOR <*> decCBOR <* dropEmptyAttributes <* dropBytes
///
/// decCBORABoundaryHeader =                                                -- L613-626
///   enforceSize "BoundaryHeader" 5
///   dropInt32
///   hh <- decCBOR
///   dropBytes
///   (epoch, difficulty) <- decCBORBoundaryConsensusData
///   isGen <- dropBoundaryExtraHeaderDataRetainGenesisTag
/// ```
pub fn decode_byron_header(
    header: &[u8],
    boundary: bool,
) -> Result<ByronHeaderFields, SerializationError> {
    let mut r = Reader::for_era(header, Era::Byron);
    let fields = if boundary {
        read_boundary_header(&mut r)
    } else {
        read_main_header(&mut r)
    }?;
    r.expect_full("Byron header")?;
    Ok(fields)
}

/// `enforceSize what n`.
fn enforce_size(r: &mut Reader<'_>, what: &str, n: u64) -> Result<(), SerializationError> {
    match r.read_array_header()? {
        Some(len) if len == n => Ok(()),
        other => Err(SerializationError::CborDecode(format!(
            "byron {what}: expected array({n}), got {other:?}"
        ))),
    }
}

fn read_main_header(r: &mut Reader<'_>) -> Result<ByronHeaderFields, SerializationError> {
    enforce_size(r, "header", 5)?;
    read_word32(r)?; // `ProtocolMagicId`
    let prev_hash = read_hash32(r)?;

    // `Block/Proof.hs` L82-85, `UTxO/TxProof.hs` L82-85.
    enforce_size(r, "body proof", 4)?;
    enforce_size(r, "tx proof", 3)?;
    read_word32(r)?;
    read_hash32(r)?;
    read_hash32(r)?;
    read_ssc_proof(r)?;
    read_hash32(r)?; // delegation
    read_hash32(r)?; // update

    enforce_size(r, "consensus data", 4)?;
    enforce_size(r, "slot", 2)?;
    let (epoch, rel_slot) = (r.read_uint()?, r.read_uint()?);
    expect_64_bytes("verification key", &read_byron_vk(r)?)?;
    let difficulty = read_difficulty(r)?;

    // `ABlockSignature`, L691-700; the certificate is `Delegation/Certificate.hs` L209-218.
    enforce_size(r, "block signature", 2)?;
    let tag = r.read_uint()?;
    if tag != 2 {
        return Err(SerializationError::CborDecode(format!(
            "byron block signature: unknown tag {tag}"
        )));
    }
    enforce_size(r, "block signature", 2)?;
    let cert = read_byron_dlg_cert(r)?;
    expect_64_bytes("verification key", &cert.issuer_vk)?;
    expect_64_bytes("verification key", &cert.delegate_vk)?;
    expect_64_bytes("signature", &cert.signature)?;
    expect_64_bytes("signature", &read_byron_signature(r)?)?;

    enforce_size(r, "block versions", 4)?;
    read_bver(r)?;
    // `Update/SoftwareVersion.hs` L73-76. The name's length is not checked on decoding.
    enforce_size(r, "software version", 2)?;
    r.read_str()?;
    read_word32(r)?;
    // `dropEmptyAttributes`, `Common/Attributes.hs` L241-244.
    let attributes = r.read_map_header()?;
    if attributes != Some(0) {
        return Err(SerializationError::CborDecode(format!(
            "byron header attributes: expected map(0), got {attributes:?}"
        )));
    }
    r.read_bytes()?; // the hash of the block's extra data, of any length

    Ok(ByronHeaderFields {
        prev_hash,
        epoch,
        rel_slot,
        difficulty,
    })
}

fn read_boundary_header(r: &mut Reader<'_>) -> Result<ByronHeaderFields, SerializationError> {
    enforce_size(r, "boundary header", 5)?;
    // `dropInt32`: signed here, where a main block's is a `Word32`.
    let magic = r.read_int()?;
    if i32::try_from(magic).is_err() {
        return Err(SerializationError::CborDecode(format!(
            "byron boundary header: {magic} does not fit an Int32"
        )));
    }
    let prev_hash = read_hash32(r)?;
    r.read_bytes()?; // the body's proof, of any length
                     // `Block/Boundary.hs` L33-38 and L61-67.
    enforce_size(r, "boundary consensus data", 2)?;
    let epoch = r.read_uint()?;
    let difficulty = read_difficulty(r)?;
    enforce_size(r, "boundary extra header data", 1)?;
    read_byron_tx_attributes(r)?;
    Ok(ByronHeaderFields {
        prev_hash,
        epoch,
        rel_slot: 0,
        difficulty,
    })
}

/// `ChainDifficulty`: `[Word64]`.
fn read_difficulty(r: &mut Reader<'_>) -> Result<u64, SerializationError> {
    enforce_size(r, "difficulty", 1)?;
    r.read_uint()
}

/// `dropSscProof`, `Ssc.hs` L168-187. The size is checked after the tag.
fn read_ssc_proof(r: &mut Reader<'_>) -> Result<(), SerializationError> {
    let size = r.read_array_header()?;
    let tag = r.read_uint()?;
    let hashes = match tag {
        0..=2 => 2,
        3 => 1,
        _ => {
            return Err(SerializationError::CborDecode(format!(
                "byron ssc proof: unknown tag {tag}"
            )))
        }
    };
    if size != Some(1 + hashes) {
        return Err(SerializationError::CborDecode(format!(
            "byron ssc proof {tag}: expected array({}), got {size:?}",
            1 + hashes
        )));
    }
    for _ in 0..hashes {
        r.read_bytes()?;
    }
    Ok(())
}

/// `CC.xpub` and `CC.xsignature` (cardano-crypto `Cardano/Crypto/Wallet.hs` L144-157) take
/// 64 bytes.
fn expect_64_bytes(what: &str, bytes: &[u8]) -> Result<(), SerializationError> {
    if bytes.len() == 64 {
        Ok(())
    } else {
        Err(SerializationError::CborDecode(format!(
            "byron {what}: expected 64 bytes, got {}",
            bytes.len()
        )))
    }
}

// ============================================================================
// Standalone tx decoder (Byron era)
// ============================================================================

/// Decode a standalone Byron transaction from raw CBOR bytes.
///
/// The standalone Byron tx format is `tag(30, bstr(cbor([tx, witnesses])))`.
/// The outer tag(30) is the CBSE (CBOR Simple Encoding) wrapper. The inner CBOR is a
/// 2-element array `[tx_body, witnesses]` where `tx_body = [inputs, outputs, attributes]`.
///
/// The transaction hash is `blake2b_256(raw_tx_cbor)` — over the Tx struct bytes only,
/// not the full TxPayload.
pub(crate) fn decode_byron_tx_standalone(cbor: &[u8]) -> Result<Transaction, SerializationError> {
    let mut r = Reader::new(cbor);

    // The Byron standalone format is tag(30, bstr(cbor([tx, witnesses]))).
    // Read the tag (expect 30).
    let tag = r
        .read_tag()
        .map_err(|e| SerializationError::CborDecode(format!("byron tx: {e}")))?;
    if tag != 30 {
        return Err(SerializationError::CborDecode(format!(
            "byron tx: expected tag(30), got tag({tag})"
        )));
    }

    // Read the embedded bytes.
    let inner_bytes: Vec<u8> = r
        .read_bytes()
        .map_err(|e| SerializationError::CborDecode(format!("byron tx bstr: {e}")))?
        .to_vec();
    // Nothing may follow the outer item (the whole payload is decoded with `decodeFull`).
    r.expect_full("byron transaction")?;

    // Decode the inner [tx, witnesses] 2-element array.
    let mut inner_r = Reader::new(&inner_bytes);
    let payload_arr = inner_r.read_array_header()?;
    match payload_arr {
        Some(2) => {}
        _ => {
            return Err(SerializationError::CborDecode(format!(
                "byron tx payload: expected array(2), got {payload_arr:?}"
            )));
        }
    }

    // tx: capture raw bytes (this is the KeepRaw<Tx> in the in-house decoder)
    let tx_start = inner_r.position();
    inner_r.skip()?;
    let raw_tx = inner_r.slice_from(tx_start).to_vec();

    // witnesses: skip (we don't use them for now)
    let witness_start = inner_r.position();
    inner_r.skip()?;
    let raw_witness = inner_r.slice_from(witness_start).to_vec();
    // The nested payload is decoded with `decodeFull`: nothing may follow the
    // `[tx, witnesses]` array inside the byte string.
    inner_r.expect_full("byron transaction payload")?;
    // The `ATxAux` annotation: from the array head to the end of the witnesses.
    let raw_tx_aux = inner_bytes[..inner_r.position()].to_vec();

    decode_byron_tx(&raw_tx, &raw_witness, &raw_tx_aux)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // Body-proof Merkle tree (`Cardano.Chain.Common.Merkle`)
    // -----------------------------------------------------------------------

    fn leaf(i: u8) -> Hash32 {
        byron_merkle_leaf(&[i])
    }

    fn branch(l: Hash32, r: Hash32) -> Hash32 {
        let mut b = vec![0x01];
        b.extend_from_slice(l.as_bytes());
        b.extend_from_slice(r.as_bytes());
        blake2b_256(&b)
    }

    /// Haskell's `powerOfTwo` doc: `powerOfTwo 64 == 32`, `powerOfTwo 65 == 64`.
    #[test]
    fn merkle_power_of_two_is_strictly_smaller() {
        assert_eq!(merkle_power_of_two(2), 1);
        assert_eq!(merkle_power_of_two(3), 2);
        assert_eq!(merkle_power_of_two(4), 2);
        assert_eq!(merkle_power_of_two(5), 4);
        assert_eq!(merkle_power_of_two(64), 32);
        assert_eq!(merkle_power_of_two(65), 64);
    }

    /// Hand-built trees: `mkMerkleTree'` splits at `powerOfTwo len`, so the
    /// LEFT subtree is the largest power of two strictly below the count.
    #[test]
    fn merkle_root_has_the_haskell_shape() {
        let l: Vec<Hash32> = (0..9u8).map(leaf).collect();
        // empty: `emptyHash = hashRaw mempty`
        assert_eq!(byron_merkle_root(&[]), blake2b_256(&[]));
        // one leaf is its own root (`go _ [x] = leafBuilder x`)
        assert_eq!(byron_merkle_root(&l[..1]), l[0]);
        assert_eq!(byron_merkle_root(&l[..2]), branch(l[0], l[1]));
        // 3 = 2 + 1
        assert_eq!(byron_merkle_root(&l[..3]), branch(branch(l[0], l[1]), l[2]));
        // 4 = 2 + 2
        let b01 = branch(l[0], l[1]);
        let b23 = branch(l[2], l[3]);
        assert_eq!(byron_merkle_root(&l[..4]), branch(b01, b23));
        // 5 = 4 + 1
        assert_eq!(byron_merkle_root(&l[..5]), branch(branch(b01, b23), l[4]));
        // 6 = 4 + 2
        assert_eq!(
            byron_merkle_root(&l[..6]),
            branch(branch(b01, b23), branch(l[4], l[5]))
        );
        // 7 = 4 + 3
        assert_eq!(
            byron_merkle_root(&l[..7]),
            branch(branch(b01, b23), branch(branch(l[4], l[5]), l[6]))
        );
        // 9 = 8 + 1
        let b45 = branch(l[4], l[5]);
        let b67 = branch(l[6], l[7]);
        assert_eq!(
            byron_merkle_root(&l[..9]),
            branch(branch(branch(b01, b23), branch(b45, b67)), l[8])
        );
    }

    /// A leaf is `blake2b_256(0x00 || raw)`, a branch `blake2b_256(0x01 || l || r)`.
    #[test]
    fn merkle_leaf_and_branch_carry_their_domain_tags() {
        assert_eq!(byron_merkle_leaf(b"abc"), blake2b_256(b"\x00abc"));
    }

    /// The claimed proof decodes only from the exact `Proof` shape.
    #[test]
    fn claimed_body_proof_decodes_exact_shape_only() {
        let h = |b: u8| cbor_bytes(&[b; 32]);
        let tx_proof = cbor_arr3(&cbor_uint(7), &h(1), &h(2));
        let ok = {
            let mut v = vec![0x84u8];
            v.extend(&tx_proof);
            v.extend(cbor_uint(0)); // ssc: skipped
            v.extend(h(3));
            v.extend(h(4));
            v
        };
        let p = read_claimed_body_proof(&ok).expect("decodes");
        assert_eq!(p.tx_count, 7);
        assert_eq!(p.tx_root.as_bytes(), &[1u8; 32]);
        assert_eq!(p.witnesses_hash.as_bytes(), &[2u8; 32]);
        assert_eq!(p.dlg_hash.as_bytes(), &[3u8; 32]);
        assert_eq!(p.upd_hash.as_bytes(), &[4u8; 32]);

        // trailing bytes, a short hash, the wrong arity: all `None`, never a panic
        let mut trailing = ok.clone();
        trailing.push(0);
        assert!(read_claimed_body_proof(&trailing).is_none());
        assert!(read_claimed_body_proof(&ok[..ok.len() - 1]).is_none());
        assert!(read_claimed_body_proof(&cbor_uint(0)).is_none());
        assert!(read_claimed_body_proof(&[]).is_none());
        assert!(read_claimed_body_proof(&cbor_arr2(&tx_proof, &h(3))).is_none());
    }

    // -----------------------------------------------------------------------
    // Helper: encode a 2-element CBOR array  [a, b]
    // -----------------------------------------------------------------------
    fn cbor_arr2(a: &[u8], b: &[u8]) -> Vec<u8> {
        let mut v = vec![0x82u8];
        v.extend_from_slice(a);
        v.extend_from_slice(b);
        v
    }

    fn cbor_arr3(a: &[u8], b: &[u8], c: &[u8]) -> Vec<u8> {
        let mut v = vec![0x83u8];
        v.extend_from_slice(a);
        v.extend_from_slice(b);
        v.extend_from_slice(c);
        v
    }

    fn cbor_arr4(a: &[u8], b: &[u8], c: &[u8], d: &[u8]) -> Vec<u8> {
        let mut v = vec![0x84u8];
        v.extend_from_slice(a);
        v.extend_from_slice(b);
        v.extend_from_slice(c);
        v.extend_from_slice(d);
        v
    }

    fn cbor_arr5(a: &[u8], b: &[u8], c: &[u8], d: &[u8], e: &[u8]) -> Vec<u8> {
        let mut v = vec![0x85u8];
        v.extend_from_slice(a);
        v.extend_from_slice(b);
        v.extend_from_slice(c);
        v.extend_from_slice(d);
        v.extend_from_slice(e);
        v
    }

    fn cbor_arr1(a: &[u8]) -> Vec<u8> {
        let mut v = vec![0x81u8];
        v.extend_from_slice(a);
        v
    }

    fn cbor_arr0() -> Vec<u8> {
        vec![0x80u8] // definite-length array(0)
    }

    fn cbor_uint(n: u64) -> Vec<u8> {
        if n == 0 {
            vec![0x00]
        } else if n <= 23 {
            vec![n as u8]
        } else if n <= 0xff {
            vec![0x18, n as u8]
        } else if n <= 0xffff {
            let b = (n as u16).to_be_bytes();
            vec![0x19, b[0], b[1]]
        } else {
            let b = n.to_be_bytes();
            vec![0x1b, b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]
        }
    }

    fn cbor_bytes(b: &[u8]) -> Vec<u8> {
        if b.len() <= 23 {
            let mut v = vec![0x40 | b.len() as u8];
            v.extend_from_slice(b);
            v
        } else if b.len() <= 0xff {
            let mut v = vec![0x58, b.len() as u8];
            v.extend_from_slice(b);
            v
        } else {
            let l = b.len() as u16;
            let lb = l.to_be_bytes();
            let mut v = vec![0x59, lb[0], lb[1]];
            v.extend_from_slice(b);
            v
        }
    }

    /// CBOR text string (major type 3), definite length.
    fn cbor_text(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        assert!(
            b.len() <= 23,
            "cbor_text helper only supports short strings"
        );
        let mut v = vec![0x60 | b.len() as u8];
        v.extend_from_slice(b);
        v
    }

    fn cbor_map0() -> Vec<u8> {
        vec![0xa0] // map(0) — empty map
    }

    fn cbor_indef_arr0() -> Vec<u8> {
        vec![0x9f, 0xff] // indefinite array []
    }

    /// Build a minimal Byron EBB block CBOR (inner, without the outer envelope).
    ///
    /// Structure (post-issue #613 fix — matches Haskell wire):
    /// ```text
    /// [header, body, extra]
    /// header = [protocol_magic, prev_hash, body_proof, consensus_data, extra_data]
    /// consensus_data = [epoch :: uint, difficulty=[block_no]]
    /// body = [] (empty stakeholder ids)
    /// extra = [] (empty attributes)
    /// ```
    fn make_ebb_inner(
        protocol_magic: u64,
        prev_hash: &[u8; 32],
        epoch: u64,
        block_no: u64,
    ) -> Vec<u8> {
        let pm = cbor_uint(protocol_magic);
        let prev = cbor_bytes(prev_hash);
        let body_proof = cbor_bytes(&[0u8; 32]);
        // consensus_data = [epoch, [block_no]]
        let epoch_arr = cbor_uint(epoch);
        let difficulty = cbor_arr1(&cbor_uint(block_no));
        let cons_data = cbor_arr2(&epoch_arr, &difficulty);
        // extra_data = ([],) — a 1-tuple of empty attributes
        // Simplify: use empty map as the attributes
        let extra_data = cbor_arr1(&cbor_map0());

        let header = cbor_arr5(&pm, &prev, &body_proof, &cons_data, &extra_data);

        // body = indef array of stakeholder IDs (empty)
        let body = cbor_indef_arr0();

        // extra = indef array of attributes (empty)
        let extra = cbor_indef_arr0();

        cbor_arr3(&header, &body, &extra)
    }

    /// Build a minimal Byron main block CBOR (inner, without the outer envelope).
    fn make_main_inner(
        protocol_magic: u64,
        prev_hash: &[u8; 32],
        epoch: u64,
        rel_slot: u64,
        block_no: u64,
    ) -> Vec<u8> {
        let pm = cbor_uint(protocol_magic);
        let prev = cbor_bytes(prev_hash);
        let body_proof = cbor_bytes(&[0u8; 32]); // just a placeholder 32-byte hash
                                                 // consensus_data = [slot_id, issuer_pubkey, difficulty, block_sig]
                                                 // slot_id = [epoch, rel_slot]
        let slot_id = cbor_arr2(&cbor_uint(epoch), &cbor_uint(rel_slot));
        let issuer = cbor_bytes(&[0u8; 32]);
        let difficulty = cbor_arr1(&cbor_uint(block_no));
        // block_sig = [2, [dlg_cert, signature]] (`ABlockSignature`,
        // Header.hs:648-701) — tag 2 is the only variant a conforming
        // encoder ever emits; see `read_byron_block_sig`'s doc.
        let block_sig_cert = cbor_dlg_cert(0, &[0u8; 64], &[0u8; 64], &[0u8; 64]);
        let block_sig = cbor_arr2(
            &cbor_uint(2),
            &cbor_arr2(&block_sig_cert, &cbor_bytes(&[0u8; 64])),
        );
        let cons_data = cbor_arr4(&slot_id, &issuer, &difficulty, &block_sig);

        // extra_data = [block_version, software_version, attributes, extra_proof]
        let extra_data = cbor_arr4(
            &cbor_arr3(&cbor_uint(1), &cbor_uint(0), &cbor_uint(0)), // BVer
            &cbor_arr2(&cbor_bytes(b"cardano"), &cbor_uint(1)),      // SoftVer
            &cbor_map0(),                                            // attributes
            &cbor_bytes(&[0u8; 32]),                                 // extra_proof
        );

        let header = cbor_arr5(&pm, &prev, &body_proof, &cons_data, &extra_data);

        // body = [tx_payload, ssc, dlg_payload, upd_payload]
        // all empty:
        let tx_payload = cbor_indef_arr0();
        let ssc = cbor_uint(0); // placeholder — simplify to a uint
        let dlg_payload = cbor_indef_arr0();
        // upd_payload = [proposal: [? upprop], votes: [* upvote]] — proposal
        // FIRST (design doc §2.6's CDDL). This fixture had the element order
        // reversed and the wrong shapes (`[votes, map0]`) before #1084; both
        // elements are now the CORRECT empty forms: `array(0)` for "no
        // proposal" (`[? upprop]` is definite-length, never indefinite — see
        // `read_byron_maybe`) and an empty array for "no votes".
        let upd_payload = cbor_arr2(&cbor_arr0(), &cbor_indef_arr0());
        let body = cbor_arr4(&tx_payload, &ssc, &dlg_payload, &upd_payload);

        // extra = []
        let extra = cbor_indef_arr0();

        cbor_arr3(&header, &body, &extra)
    }

    // -----------------------------------------------------------------------
    // EBB tests
    // -----------------------------------------------------------------------

    #[test]
    fn ebb_empty_block_decodes() {
        let prev = [0xab; 32];
        let inner = make_ebb_inner(764824073, &prev, 5, 12345);
        let block = decode_byron_ebb_block(&inner, 0).unwrap();
        assert_eq!(block.era, Era::Byron);
        assert_eq!(block.transactions.len(), 0);
        assert_eq!(block.header.block_number.0, 12345);
    }

    /// `Block::is_byron_ebb` is what the envelope block-number rule keys on
    /// (an EBB shares its predecessor's number): the REAL decoders must tell
    /// the two Byron block kinds apart.
    #[test]
    fn the_decoders_tell_an_ebb_from_a_main_block() {
        let prev = [0xab; 32];
        let ebb = decode_byron_ebb_block(&make_ebb_inner(764824073, &prev, 5, 7), 0).unwrap();
        let main =
            decode_byron_main_block(&make_main_inner(764824073, &prev, 5, 10, 7), 0).unwrap();
        assert!(ebb.is_byron_ebb(), "an EBB is recognised");
        assert!(!main.is_byron_ebb(), "a main block is not an EBB");
    }

    /// The KES skip in `verify_kes_signature` is keyed on the header family, so
    /// every Byron decode must record `HeaderProtocol::Byron` (and carry no KES
    /// signature), main blocks and EBBs alike.
    #[test]
    fn byron_headers_record_the_byron_family_the_kes_skip_keys_on() {
        use dugite_primitives::block::HeaderProtocol;
        let prev = [0xab; 32];
        let ebb = decode_byron_ebb_block(&make_ebb_inner(764824073, &prev, 5, 7), 0).unwrap();
        let main =
            decode_byron_main_block(&make_main_inner(764824073, &prev, 5, 10, 7), 0).unwrap();
        for block in [ebb, main] {
            assert_eq!(block.header.header_protocol, HeaderProtocol::Byron);
            assert!(block.header.kes_signature.is_empty());
        }
    }

    #[test]
    fn ebb_slot_mainnet_formula() {
        // epoch=5, rel_slot=0 → absolute_slot = 5 * 21600 + 0 = 108000
        let prev = [0x00; 32];
        let inner = make_ebb_inner(764824073, &prev, 5, 0);
        let block = decode_byron_ebb_block(&inner, 0).unwrap();
        assert_eq!(block.header.slot.0, 5 * 21600);
    }

    #[test]
    fn ebb_slot_custom_epoch_length() {
        // epoch=3, byron_epoch_length=86400 → slot = 3 * 86400 = 259200
        let prev = [0x00; 32];
        let inner = make_ebb_inner(2, &prev, 3, 0);
        let block = decode_byron_ebb_block(&inner, 86400).unwrap();
        assert_eq!(block.header.slot.0, 3 * 86400);
    }

    #[test]
    fn ebb_prev_hash_preserved() {
        let prev = [0xde; 32];
        let inner = make_ebb_inner(764824073, &prev, 0, 0);
        let block = decode_byron_ebb_block(&inner, 0).unwrap();
        assert_eq!(block.header.prev_hash.as_bytes(), &prev);
    }

    #[test]
    fn ebb_header_hash_is_deterministic() {
        let prev = [0x12; 32];
        let inner = make_ebb_inner(764824073, &prev, 7, 99);
        let block1 = decode_byron_ebb_block(&inner, 0).unwrap();
        let block2 = decode_byron_ebb_block(&inner, 0).unwrap();
        assert_eq!(block1.header.header_hash, block2.header.header_hash);
    }

    #[test]
    fn ebb_malformed_header_rejected() {
        // array(2) instead of array(5) for header
        let data: Vec<u8> = vec![
            0x83, // outer array(3)
            0x82, // header array(2) — wrong length
            0x00, 0x58, 0x20,
        ];
        let result = decode_byron_ebb_block(&data, 0);
        assert!(
            result.is_err(),
            "expected error for malformed header, got {:?}",
            result.ok()
        );
    }

    #[test]
    fn ebb_malformed_body_not_panic() {
        // Give an outer array(2) instead of array(3) — should fail
        let data = vec![0x82, 0x00, 0x00];
        let result = decode_byron_ebb_block(&data, 0);
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // Main block tests
    // -----------------------------------------------------------------------

    #[test]
    fn main_block_empty_txs_decodes() {
        let prev = [0xcd; 32];
        let inner = make_main_inner(764824073, &prev, 2, 150, 42000);
        let block = decode_byron_main_block(&inner, 0).unwrap();
        assert_eq!(block.era, Era::Byron);
        assert_eq!(block.transactions.len(), 0);
        assert_eq!(block.header.block_number.0, 42000);
    }

    #[test]
    fn main_block_slot_mainnet_formula() {
        // epoch=2, rel_slot=150 → 2*21600 + 150 = 43350
        let prev = [0x00; 32];
        let inner = make_main_inner(764824073, &prev, 2, 150, 0);
        let block = decode_byron_main_block(&inner, 0).unwrap();
        assert_eq!(block.header.slot.0, 2 * 21600 + 150);
    }

    #[test]
    fn main_block_slot_custom_epoch_length() {
        // epoch=1, rel_slot=100, byron_epoch_length=86400 → 86500
        let prev = [0x00; 32];
        let inner = make_main_inner(2, &prev, 1, 100, 0);
        let block = decode_byron_main_block(&inner, 86400).unwrap();
        assert_eq!(block.header.slot.0, 86400 + 100);
    }

    #[test]
    fn main_block_prev_hash() {
        let prev = [0xff; 32];
        let inner = make_main_inner(764824073, &prev, 0, 0, 0);
        let block = decode_byron_main_block(&inner, 0).unwrap();
        assert_eq!(block.header.prev_hash.as_bytes(), &prev);
    }

    #[test]
    fn main_block_header_hash_is_deterministic() {
        let prev = [0x55; 32];
        let inner = make_main_inner(764824073, &prev, 10, 50, 9999);
        let b1 = decode_byron_main_block(&inner, 0).unwrap();
        let b2 = decode_byron_main_block(&inner, 0).unwrap();
        assert_eq!(b1.header.header_hash, b2.header.header_hash);
    }

    #[test]
    fn main_block_malformed_outer_rejected() {
        // array(2) outer instead of array(3)
        let data = vec![0x82, 0x00, 0x00];
        let result = decode_byron_main_block(&data, 0);
        assert!(result.is_err());
    }

    #[test]
    fn main_block_vrf_fields_empty() {
        let prev = [0x00; 32];
        let inner = make_main_inner(764824073, &prev, 0, 0, 0);
        let block = decode_byron_main_block(&inner, 0).unwrap();
        assert!(block.header.vrf_result.output.is_empty());
        assert!(block.header.vrf_result.proof.is_empty());
        assert!(block.header.nonce_vrf_output.is_empty());
        assert!(block.header.kes_signature.is_empty());
    }

    #[test]
    fn main_block_protocol_version_is_byron() {
        let prev = [0x00; 32];
        let inner = make_main_inner(764824073, &prev, 0, 0, 0);
        let block = decode_byron_main_block(&inner, 0).unwrap();
        assert_eq!(block.header.protocol_version.major, 1);
        assert_eq!(block.header.protocol_version.minor, 0);
    }

    // -----------------------------------------------------------------------
    // Header hash prefix tests
    // -----------------------------------------------------------------------

    #[test]
    fn main_and_ebb_header_hashes_differ() {
        // Same raw header bytes → different hashes due to type prefix
        let raw = [0xaa; 32];
        let main_hash = byron_main_header_hash(&raw);
        let ebb_hash = byron_ebb_header_hash(&raw);
        assert_ne!(
            main_hash, ebb_hash,
            "main and EBB hash prefixes must differ"
        );
    }

    #[test]
    fn main_header_hash_prefix_is_1() {
        // The first two bytes of the hashed data must be [0x82, 0x01]
        let raw = b"test";
        // We know the prefix is [0x82, 0x01, ...raw...]
        let mut expected_input = vec![0x82u8, 0x01];
        expected_input.extend_from_slice(raw);
        let expected = blake2b_256(&expected_input);
        assert_eq!(byron_main_header_hash(raw), expected);
    }

    #[test]
    fn ebb_header_hash_prefix_is_0() {
        let raw = b"test";
        let mut expected_input = vec![0x82u8, 0x00];
        expected_input.extend_from_slice(raw);
        let expected = blake2b_256(&expected_input);
        assert_eq!(byron_ebb_header_hash(raw), expected);
    }

    // ── decode_byron_tx error paths ───────────────────────────────────────

    #[test]
    fn decode_byron_tx_rejects_wrong_arity() {
        // array(2) instead of array(3)
        let tx_cbor = cbor_arr2(&cbor_indef_arr0(), &cbor_indef_arr0());
        let err = decode_byron_tx(&tx_cbor, &[], &[]).unwrap_err();
        let SerializationError::CborDecode(msg) = err else {
            panic!("expected CborDecode");
        };
        assert!(msg.contains("array(2)"));
    }

    #[test]
    fn decode_byron_tx_rejects_indefinite_outer() {
        // array(indef) for the tx body — must be definite array(3).
        let tx_cbor = vec![0x9f, 0xff];
        assert!(decode_byron_tx(&tx_cbor, &[], &[]).is_err());
    }

    /// `decodeNonEmptyList`: `txInputs` and `txOutputs` are `NonEmpty`.
    #[test]
    fn decode_byron_tx_empty_inputs_or_outputs_is_refused() {
        // [[], [], {}] with indefinite empties
        let tx_cbor = cbor_arr3(&cbor_indef_arr0(), &cbor_indef_arr0(), &cbor_map0());
        let err = decode_byron_tx(&tx_cbor, &[], &[]).unwrap_err().to_string();
        assert!(err.contains("decodeNonEmptyList"), "{err}");
    }

    /// `decodeListWith`: a DEFINITE input or output list is a decode failure.
    #[test]
    fn decode_byron_tx_refuses_definite_input_and_output_lists() {
        let canon = byron_tx_paying(&hex::decode(REAL_ADDR_HEX).unwrap());
        decode_byron_tx(&canon, &[], &[]).expect("indefinite lists decode");
        // `83 9f <input> ff 9f <output> ff a0`  ->  definite `81` heads.
        let definite_inputs = {
            let mut t = canon.clone();
            let end = t.iter().position(|b| *b == 0xff).unwrap();
            t.remove(end);
            t[1] = 0x81;
            t
        };
        let err = decode_byron_tx(&definite_inputs, &[], &[])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("decodeListWith") && err.contains("tx inputs"),
            "{err}"
        );
        let definite_outputs = {
            let mut t = canon.clone();
            let end = t.iter().rposition(|b| *b == 0xff).unwrap();
            t.remove(end);
            let start = t.iter().position(|b| *b == 0x9f).unwrap();
            let outs = t[start + 1..].iter().position(|b| *b == 0x9f).unwrap() + start + 1;
            t[outs] = 0x81;
            t
        };
        let err = decode_byron_tx(&definite_outputs, &[], &[])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("decodeListWith") && err.contains("tx outputs"),
            "{err}"
        );
    }

    // ── read_byron_tx_input error paths ───────────────────────────────────

    #[test]
    fn read_byron_tx_input_rejects_unknown_disc() {
        // [5, ...] — disc must be 0
        let mut data = vec![0x82];
        data.extend(cbor_uint(5));
        data.extend(cbor_bytes(&[0; 4])); // some bytes
        let mut r = Reader::new(&data);
        let err = read_byron_tx_input(&mut r).unwrap_err();
        let SerializationError::CborDecode(msg) = err else {
            panic!("expected CborDecode");
        };
        assert!(msg.contains("unknown discriminator"));
    }

    #[test]
    fn read_byron_tx_input_rejects_wrong_outer_arity() {
        // array(3) instead of array(2)
        let mut data = vec![0x83];
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(0));
        let mut r = Reader::new(&data);
        assert!(read_byron_tx_input(&mut r).is_err());
    }

    #[test]
    fn read_byron_tx_input_decodes_pubkey_form() {
        // [0, tag(24) bstr( [txhash(32), txix] )]
        let mut inner = vec![0x82];
        inner.extend(cbor_bytes(&[0xAB; 32]));
        inner.extend(cbor_uint(7));
        let mut data = vec![0x82];
        data.extend(cbor_uint(0)); // PubKey disc
        data.push(0xd8);
        data.push(0x18); // tag(24)
        data.extend(cbor_bytes(&inner));
        let mut r = Reader::new(&data);
        let input = read_byron_tx_input(&mut r).unwrap();
        assert_eq!(input.transaction_id.as_bytes(), &[0xAB; 32]);
        assert_eq!(input.index, 7);
    }

    /// `TxInUtxo TxId Word16`: an index above 65535 is refused, not truncated to a `u32`.
    #[test]
    fn read_byron_tx_input_index_above_word16_is_refused() {
        let input_with = |ix: u64| {
            let mut inner = vec![0x82];
            inner.extend(cbor_bytes(&[0xAB; 32]));
            inner.extend(cbor_uint(ix));
            let mut data = vec![0x82];
            data.extend(cbor_uint(0));
            data.extend([0xd8, 0x18]);
            data.extend(cbor_bytes(&inner));
            data
        };
        let data = input_with(65535);
        assert_eq!(
            read_byron_tx_input(&mut Reader::new(&data)).unwrap().index,
            65535
        );
        for bad in [65536u64, 0x1_0000_0000] {
            let data = input_with(bad);
            assert!(
                read_byron_tx_input(&mut Reader::new(&data)).is_err(),
                "index {bad} must be refused"
            );
        }
    }

    #[test]
    fn read_byron_tx_input_inner_wrong_arity() {
        // [0, tag(24) bstr( array(3) [...] )] — inner must be array(2)
        let mut inner = vec![0x83];
        inner.extend(cbor_uint(0));
        inner.extend(cbor_uint(0));
        inner.extend(cbor_uint(0));
        let mut data = vec![0x82];
        data.extend(cbor_uint(0));
        data.push(0xd8);
        data.push(0x18);
        data.extend(cbor_bytes(&inner));
        let mut r = Reader::new(&data);
        assert!(read_byron_tx_input(&mut r).is_err());
    }

    // ── read_byron_tx_output error paths ──────────────────────────────────

    #[test]
    fn read_byron_tx_output_rejects_wrong_arity() {
        // array(3) instead of array(2)
        let mut data = vec![0x83];
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(0));
        let mut r = Reader::new(&data);
        assert!(read_byron_tx_output(&mut r).is_err());
    }

    /// `[address, coin]` with the address given as its raw CBOR.
    fn byron_tx_out_with_address(address_cbor: &[u8]) -> Vec<u8> {
        let mut data = vec![0x82];
        data.extend_from_slice(address_cbor);
        // 1_000_000 as a minimal `Word64` (`cbor_uint` writes the 8-byte form)
        data.extend([0x1a, 0x00, 0x0f, 0x42, 0x40]);
        data
    }

    /// Real mainnet address `Ae2tdPwUPEZFRbyhz3cpfC2CumGzNkFBN2L42rcUc2yjQpEkxDbkPodpMAi`.
    const REAL_ADDR_HEX: &str =
        "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";

    #[test]
    fn read_byron_tx_output_accepts_a_real_address() {
        let data = byron_tx_out_with_address(&hex::decode(REAL_ADDR_HEX).unwrap());
        let mut r = Reader::new(&data);
        let out = read_byron_tx_output(&mut r).expect("a real Byron output must decode");
        assert_eq!(out.value.coin.0, 1_000_000);
    }

    /// The Byron era's own output decoder refuses a bad CRC, a wrong envelope
    /// and an unstructured address, but accepts any width of the outer array
    /// head (see `byron_era_accepts_a_non_minimal_outer_array_head`).
    #[test]
    fn read_byron_tx_output_rejects_a_malformed_address() {
        let good = hex::decode(REAL_ADDR_HEX).unwrap();

        let mut flipped = good.clone();
        *flipped.last_mut().unwrap() ^= 0x01;
        let data = byron_tx_out_with_address(&flipped);
        let mut r = Reader::new(&data);
        assert!(read_byron_tx_output(&mut r).is_err(), "flipped CRC");

        // `[tag24(bytes), crc]` where the bytes are not a Byron address body.
        let envelope_only = [0x82, 0xd8, 0x18, 0x43, 0x82, 0x00, 0x01, 0x1a, 0, 0, 0, 0];
        let data = byron_tx_out_with_address(&envelope_only);
        let mut r = Reader::new(&data);
        assert!(read_byron_tx_output(&mut r).is_err(), "unstructured body");

        // A three-byte address `82 00 01` (the issue's reproduction).
        let data = byron_tx_out_with_address(&[0x82, 0x00, 0x01]);
        let mut r = Reader::new(&data);
        assert!(read_byron_tx_output(&mut r).is_err(), "82 00 01");
    }

    /// `REAL_ADDR_HEX` with its outer `82` written as `98 02`.
    fn wide_head_addr() -> Vec<u8> {
        let mut a = hex::decode(REAL_ADDR_HEX).unwrap();
        assert_eq!(a[0], 0x82);
        a.splice(0..1, [0x98, 0x02]);
        a
    }

    /// A Byron tx `[[input], [output], {}]` paying `address_cbor`.
    fn byron_tx_paying(address_cbor: &[u8]) -> Vec<u8> {
        let mut inner = vec![0x82];
        inner.extend(cbor_bytes(&[0x11; 32]));
        inner.push(0x00);
        let mut tx = vec![0x83, 0x9f, 0x82, 0x00, 0xd8, 0x18];
        tx.extend(cbor_bytes(&inner));
        tx.push(0xff);
        tx.push(0x9f);
        tx.extend(byron_tx_out_with_address(address_cbor));
        tx.push(0xff);
        tx.push(0xa0);
        tx
    }

    /// Haskell, Byron era: `decodeCrcProtected`'s `enforceSize` is a plain
    /// `decodeListLen`, so `98 02 ..` decodes. The output then carries the
    /// canonical `82 ..` bytes Byron's UTxO stores (`toCompactAddress`).
    #[test]
    fn byron_era_accepts_a_non_minimal_outer_array_head() {
        let wide = wide_head_addr();
        let data = byron_tx_out_with_address(&wide);
        let out = read_byron_tx_output(&mut Reader::new(&data)).expect("Byron era accepts 98 02");
        let Address::Byron(b) = &out.address else {
            panic!("expected Byron")
        };
        assert_eq!(b.payload, hex::decode(REAL_ADDR_HEX).unwrap());
        // Shelley onwards, the same bytes are not an address at all.
        assert!(Address::from_bytes(&wide).is_err());
    }

    /// The id of the transaction is the hash of its RE-ENCODING
    /// (`txOutputUTxO`, `txId = serializeCborHash`): a transaction carrying the
    /// wide address has the id of the same transaction carrying the canonical
    /// one, so a later spend that names that id finds the output.
    #[test]
    fn byron_tx_with_wide_address_has_the_canonical_transactions_id() {
        let wide_bytes = byron_tx_paying(&wide_head_addr());
        let wide = decode_byron_tx(&wide_bytes, &[], &[]).unwrap();
        let canon_bytes = byron_tx_paying(&hex::decode(REAL_ADDR_HEX).unwrap());
        let canon = decode_byron_tx(&canon_bytes, &[], &[]).unwrap();
        assert_eq!(wide.hash, canon.hash);
        assert_eq!(
            canon.hash,
            blake2b_256(&canon_bytes),
            "canonical: unchanged rule"
        );
        assert_ne!(wide.hash, blake2b_256(&wide_bytes));
        // The block's own bytes are what is sized and kept.
        assert_eq!(wide.raw_body_cbor.as_deref(), Some(&wide_bytes[..]));
    }

    // ── decode_byron_tx_standalone ────────────────────────────────────────

    #[test]
    fn decode_byron_tx_standalone_rejects_non_tag() {
        // Plain array, no tag
        let data = [0x82u8, 0xa0, 0xa0];
        assert!(decode_byron_tx_standalone(&data).is_err());
    }

    #[test]
    fn decode_byron_tx_standalone_rejects_wrong_tag() {
        // tag(99) bstr — must be tag(30)
        let mut data = vec![0xd8, 0x63]; // tag(99)
        data.extend(cbor_bytes(&[0; 4]));
        let err = decode_byron_tx_standalone(&data).unwrap_err();
        let SerializationError::CborDecode(msg) = err else {
            panic!("expected CborDecode");
        };
        assert!(msg.contains("tag(30)"));
    }

    #[test]
    fn decode_byron_tx_standalone_rejects_inner_wrong_arity() {
        // tag(30) bstr( array(3) [...] ) — must be array(2)
        let inner = cbor_arr3(&cbor_uint(0), &cbor_uint(0), &cbor_uint(0));
        let mut data = vec![0xd8, 0x1e]; // tag(30)
        data.extend(cbor_bytes(&inner));
        let err = decode_byron_tx_standalone(&data).unwrap_err();
        let SerializationError::CborDecode(msg) = err else {
            panic!("expected CborDecode");
        };
        assert!(msg.contains("array(2)"));
    }

    #[test]
    fn decode_byron_tx_standalone_minimal_tx_decodes() {
        // tag(30) bstr( [ tx, witnesses=[] ] ); the witness vector is a DEFINITE list
        let tx_body = byron_tx_paying(&hex::decode(REAL_ADDR_HEX).unwrap());
        let inner = cbor_arr2(&tx_body, &cbor_arr0());
        let mut data = vec![0xd8, 0x1e];
        data.extend(cbor_bytes(&inner));
        let tx = decode_byron_tx_standalone(&data).unwrap();
        assert_eq!(tx.era, Era::Byron);
    }

    // -----------------------------------------------------------------------
    // dlgPayload / updPayload decode (#1084)
    // -----------------------------------------------------------------------

    /// `dlg = [epoch, issuer, delegate, certificate]`.
    fn cbor_dlg_cert(epoch: u64, issuer: &[u8], delegate: &[u8], sig: &[u8]) -> Vec<u8> {
        let mut v = vec![0x84u8];
        v.extend(cbor_uint(epoch));
        v.extend(cbor_bytes(issuer));
        v.extend(cbor_bytes(delegate));
        v.extend(cbor_bytes(sig));
        v
    }

    /// `bvermod` — all 14 fields `[]` (Nothing).
    fn cbor_empty_bvermod() -> Vec<u8> {
        let mut v = vec![0x8eu8]; // array(14)
        for _ in 0..14 {
            v.extend(cbor_arr0());
        }
        v
    }

    /// `bvermod` with ONLY `maxTxSize` set — the exact shape of the real
    /// mainnet epoch-16 proposal this design validated against.
    fn cbor_bvermod_max_tx_size(value: u64) -> Vec<u8> {
        let mut v = vec![0x8eu8]; // array(14)
        v.extend(cbor_arr0()); // scriptVersion
        v.extend(cbor_arr0()); // slotDuration
        v.extend(cbor_arr0()); // maxBlockSize
        v.extend(cbor_arr0()); // maxHeaderSize
        v.extend(cbor_arr1(&cbor_uint(value))); // maxTxSize = Just value
        for _ in 0..9 {
            v.extend(cbor_arr0());
        }
        v
    }

    /// `upprop = [bver, bvermod, softwareVersion, data, attributes, from, signature]`.
    fn cbor_upprop(bver: (u16, u16, u8), bvermod: &[u8], from: &[u8]) -> Vec<u8> {
        let mut v = vec![0x87u8]; // array(7)
        v.extend(cbor_arr3(
            &cbor_uint(bver.0 as u64),
            &cbor_uint(bver.1 as u64),
            &cbor_uint(bver.2 as u64),
        ));
        v.extend(bvermod);
        v.extend(cbor_arr2(&cbor_text("cardano-sl"), &cbor_uint(1))); // softwareVersion
        v.extend(cbor_map0()); // data
        v.extend(cbor_map0()); // attributes
        v.extend(cbor_bytes(from)); // proposer pubkey
        v.extend(cbor_bytes(&[0u8; 64])); // signature (unverified)
        v
    }

    /// `upvote = [voter, proposalId, vote, signature]`.
    fn cbor_upvote(voter: &[u8], proposal_id: &[u8; 32]) -> Vec<u8> {
        let mut v = vec![0x84u8];
        v.extend(cbor_bytes(voter));
        v.extend(cbor_bytes(proposal_id));
        v.push(0xf5); // true
        v.extend(cbor_bytes(&[0u8; 64])); // signature
        v
    }

    /// A main block whose `dlgPayload` carries one certificate and whose
    /// `updPayload` carries one proposal (`maxTxSize -> 65536`, matching the
    /// real mainnet epoch-16 event's shape) plus two votes.
    fn make_main_inner_with_byron_aux(prev_hash: &[u8; 32]) -> Vec<u8> {
        let pm = cbor_uint(764824073);
        let prev = cbor_bytes(prev_hash);
        let body_proof = cbor_bytes(&[0u8; 32]);
        let slot_id = cbor_arr2(&cbor_uint(20), &cbor_uint(0));
        let issuer_pubkey = [0x11u8; 64];
        let issuer = cbor_bytes(&issuer_pubkey);
        let difficulty = cbor_arr1(&cbor_uint(50_000));
        // block_sig's embedded certificate's delegate key is DELIBERATELY
        // distinct from both `issuer_pubkey` above and `dlg_certs[0]`'s
        // delegate below, so a test reading `aux.delegate_pubkey` can only
        // pass if the decoder actually threads this specific field through
        // rather than any other key already in scope.
        let sig_delegate = [0x77u8; 64];
        let block_sig_cert = cbor_dlg_cert(0, &issuer_pubkey, &sig_delegate, &[0u8; 64]);
        let block_sig = cbor_arr2(
            &cbor_uint(2),
            &cbor_arr2(&block_sig_cert, &cbor_bytes(&[0u8; 64])),
        );
        let cons_data = cbor_arr4(&slot_id, &issuer, &difficulty, &block_sig);

        let extra_data = cbor_arr4(
            &cbor_arr3(&cbor_uint(0), &cbor_uint(1), &cbor_uint(0)), // blockVersion = 0.1.0
            &cbor_arr2(&cbor_text("cardano-sl"), &cbor_uint(1)),
            &cbor_map0(),
            &cbor_bytes(&[0u8; 32]),
        );
        let header = cbor_arr5(&pm, &prev, &body_proof, &cons_data, &extra_data);

        let tx_payload = cbor_indef_arr0();
        let ssc = cbor_uint(0);

        let dlg_issuer = [0x22u8; 64];
        let dlg_delegate = [0x33u8; 64];
        // `[Certificate]` is an INDEFINITE list at Byron's decoder version (`decodeListWith`).
        let dlg_payload = {
            let mut v = vec![0x9fu8];
            v.extend(cbor_dlg_cert(0, &dlg_issuer, &dlg_delegate, &[0u8; 64]));
            v.push(0xff);
            v
        };

        let proposer = [0x44u8; 64];
        let bvermod = cbor_bvermod_max_tx_size(65_536);
        let upprop = cbor_upprop((0, 1, 0), &bvermod, &proposer);
        let voter_a = [0x55u8; 64];
        let voter_b = [0x66u8; 64];
        let fake_proposal_id = [0xEEu8; 32];
        // `[AVote]` is an INDEFINITE list at Byron's decoder version (`decodeListWith`).
        let votes = {
            let mut v = vec![0x9fu8];
            v.extend(cbor_upvote(&voter_a, &fake_proposal_id));
            v.extend(cbor_upvote(&voter_b, &fake_proposal_id));
            v.push(0xff);
            v
        };
        let upd_payload = cbor_arr2(&cbor_arr1(&upprop), &votes);

        let body = cbor_arr4(&tx_payload, &ssc, &dlg_payload, &upd_payload);
        let extra = cbor_indef_arr0();
        cbor_arr3(&header, &body, &extra)
    }

    #[test]
    fn main_block_decodes_dlg_and_upd_payload() {
        let prev = [0x77; 32];
        let inner = make_main_inner_with_byron_aux(&prev);
        let block = decode_byron_main_block(&inner, 0).unwrap();
        let aux = block.byron.expect("main block must carry ByronBlockAux");

        assert_eq!(aux.protocol_version, (0, 1, 0));
        assert_eq!(aux.issuer_pubkey, vec![0x11u8; 64]);
        // `delegate_pubkey` comes from `block_sig`'s embedded certificate,
        // NOT from `issuer_pubkey` (0x11) and NOT from `dlgPayload`'s
        // certificate (0x33) — three different keys in this fixture, so
        // this can only pass if the decoder reads the right one.
        assert_eq!(aux.delegate_pubkey, vec![0x77u8; 64]);

        assert_eq!(aux.dlg_certs.len(), 1);
        assert_eq!(aux.dlg_certs[0].epoch, 0);
        assert_eq!(aux.dlg_certs[0].issuer_vk, vec![0x22u8; 64]);
        assert_eq!(aux.dlg_certs[0].delegate_vk, vec![0x33u8; 64]);

        let proposal = aux.upd_proposal.expect("proposal must decode");
        assert_eq!(proposal.protocol_version, (0, 1, 0));
        assert_eq!(proposal.params_update.max_tx_size, Some(65_536));
        assert_eq!(proposal.params_update.max_block_size, None);
        assert_eq!(proposal.proposer_vk, vec![0x44u8; 64]);
        assert_eq!(proposal.software_version, ("cardano-sl".to_string(), 1));

        assert_eq!(aux.upd_votes.len(), 2);
        assert_eq!(aux.upd_votes[0].voter_vk, vec![0x55u8; 64]);
        assert_eq!(aux.upd_votes[1].voter_vk, vec![0x66u8; 64]);
        assert_eq!(aux.upd_votes[0].proposal_id.as_bytes(), &[0xEEu8; 32]);
    }

    #[test]
    fn up_id_is_blake2b256_of_the_proposals_own_raw_cbor_span() {
        let prev = [0x88; 32];
        let inner = make_main_inner_with_byron_aux(&prev);
        let block = decode_byron_main_block(&inner, 0).unwrap();
        let aux = block.byron.unwrap();
        let proposal = aux.upd_proposal.unwrap();

        // Recompute the raw upprop span independently and hash it — must
        // match `up_id` exactly (`recoverUpId = hashDecoded`).
        let bvermod = cbor_bvermod_max_tx_size(65_536);
        let upprop_raw = cbor_upprop((0, 1, 0), &bvermod, &[0x44u8; 64]);
        let expected = blake2b_256(&upprop_raw);
        assert_eq!(proposal.up_id, expected);
        assert_eq!(proposal.encoded_len, upprop_raw.len() as u64);
    }

    #[test]
    fn ebb_never_carries_byron_aux() {
        let prev = [0x99; 32];
        let inner = make_ebb_inner(764824073, &prev, 5, 12345);
        let block = decode_byron_ebb_block(&inner, 0).unwrap();
        assert!(block.byron.is_none());
    }

    #[test]
    fn main_block_with_empty_payloads_has_some_aux_but_no_proposal() {
        // `make_main_inner` (used by the other main-block tests) has empty
        // dlg/upd payloads; #1084 must still populate `Some(ByronBlockAux)`
        // for every main block (only EBBs are `None`), just with empty
        // vecs/None fields.
        let prev = [0x00; 32];
        let inner = make_main_inner(764824073, &prev, 2, 150, 42000);
        let block = decode_byron_main_block(&inner, 0).unwrap();
        let aux = block.byron.expect("main block always carries Some(aux)");
        assert!(aux.dlg_certs.is_empty());
        assert!(aux.upd_proposal.is_none());
        assert!(aux.upd_votes.is_empty());
    }

    #[test]
    fn bvermod_wrong_arity_rejected() {
        // array(13) instead of array(14).
        let mut bad = vec![0x8du8];
        for _ in 0..13 {
            bad.extend(cbor_arr0());
        }
        let mut r = Reader::new(&bad);
        assert!(read_byron_bvermod(&mut r).is_err());
    }

    #[test]
    fn upprop_with_all_empty_bvermod_decodes_to_default_params_update() {
        let bvermod = cbor_empty_bvermod();
        let upprop = cbor_upprop((1, 0, 0), &bvermod, &[0x00u8; 64]);
        let mut r = Reader::new(&upprop);
        let proposal = read_byron_upprop(&mut r).expect("must decode");
        assert!(proposal.params_update.is_empty());
    }

    /// `data` is a `Map SystemTag Metadata`: at Byron's decoder version a definite
    /// map with strictly increasing keys. The keys are kept for the software
    /// update's `checkSystemTag`; an indefinite, repeated or descending one is a
    /// decode failure.
    #[test]
    fn upprop_data_is_a_definite_strictly_increasing_map() {
        let bvermod = cbor_empty_bvermod();
        let base = cbor_upprop((1, 0, 0), &bvermod, &[0x00u8; 64]);
        let sv = cbor_arr2(&cbor_text("cardano-sl"), &cbor_uint(1));
        let at = base.windows(sv.len()).position(|w| w == sv).unwrap() + sv.len();
        assert_eq!(base[at], 0xa0, "the empty data map");
        let entry = |tag: &str| {
            let mut e = cbor_text(tag);
            e.extend(cbor_arr0()); // the metadata value (opaque here)
            e
        };
        let with_data = |head: &[u8], entries: &[&str], tail: &[u8]| {
            let mut v = base[..at].to_vec();
            v.extend_from_slice(head);
            for e in entries {
                v.extend(entry(e));
            }
            v.extend_from_slice(tail);
            v.extend_from_slice(&base[at + 1..]);
            v
        };
        let decode = |bytes: Vec<u8>| read_byron_upprop(&mut Reader::new(&bytes));
        let ok = decode(with_data(&[0xa2], &["linux", "win64"], &[])).unwrap();
        assert_eq!(ok.software_metadata_tags, ["linux", "win64"]);
        for (what, bytes) in [
            ("repeated", with_data(&[0xa2], &["linux", "linux"], &[])),
            ("descending", with_data(&[0xa2], &["win64", "linux"], &[])),
            ("indefinite", with_data(&[0xbf], &["linux"], &[0xff])),
        ] {
            assert!(decode(bytes).is_err(), "{what}");
        }
    }

    #[test]
    fn byron_maybe_rejects_multi_element_array() {
        // array(2) is neither "Nothing" (0) nor "Just x" (1).
        let bad = cbor_arr2(&cbor_uint(1), &cbor_uint(2));
        let mut r = Reader::new(&bad);
        let result = read_byron_maybe(&mut r, |r| r.read_uint());
        assert!(result.is_err());
    }
}
