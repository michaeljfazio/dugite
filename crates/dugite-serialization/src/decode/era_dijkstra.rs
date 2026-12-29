//! The header and the block of the Dijkstra era (storage tag 8, HFC index 7), as
//! cardano-node 12.0.1 reads them.
//!
//! ```text
//! block        = [header, block_body]
//! header       = [header_body, kes_signature]
//! header_body  = [ block_number, slot, prev_hash / nil, issuer_vkey, vrf_vkey,
//!                  [vrf_output, vrf_proof], body_size, body_hash,
//!                  [hot_vkey, counter, kes_period, sigma], [major, software_tag],
//!                  contains_leios_cert, [eb_references_hash, eb_references_size] / nil ]
//! block_body   = [ [* transaction], leios_certificate / nil, peras_certificate / nil ]
//! transaction  = [ transaction_body, witness_set, auxiliary_data / nil, is_valid ]
//! ```
//!
//! Sources, all of cardano-node 12.0.1: `libs/cardano-protocol/src/Cardano/Protocol/Leios/
//! BlockHeader.hs` (header), `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Block.hs` and
//! `BlockBody/Internal.hs` (block), `Dijkstra/Tx.hs:123-146` (transaction).
//!
//! Three things are unlike every era before:
//!
//! * The header hash is taken over the header body and the raw signature, without the CBOR
//!   around them ([`dijkstra_header_hash`]).
//! * The body hash is the plain hash of the original bytes of the block body
//!   (`hashBlockBody`, `BlockBody/Internal.hs`), not a hash of the hashes of its segments.
//! * The era decodes at version 12, where every record is read field by field, so a
//!   structural walk measures each item exactly. [`split_block`] relies on it.
//!
//! What is inside a transaction is read by `super::dijkstra_tx`.

use crate::decode::dijkstra_tx::decode_dijkstra_tx_body;
use crate::decode::era_alonzo::skip_witness_set_with;
use crate::decode::era_conway::{
    decode_auxiliary_data, decode_conway_witness_set, empty_witness_set, read_operational_cert,
    read_redeemers,
};
use crate::decode::era_shelley::DecodeMode;
use crate::decode::header_fields::{
    read_fixed_bytes, read_header_bytes, read_header_hash32, read_prev_hash, read_vrf_cert,
    read_word32, ISSUER_VKEY_SIZE, KES_SIGNATURE_SIZE, VRF_VKEY_SIZE,
};
use crate::decode::reader::Reader;
use crate::error::SerializationError;
use dugite_primitives::block::{
    Block, BlockHeader, DijkstraBlockCerts, EbReferencesAnnouncement, HeaderProtocol, LeiosCert,
    LeiosHeaderFields, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::Transaction;
use minicbor::data::Type;
use std::ops::Range;

/// `sizeOutputVRF` of `PraosVRF`. From decoder version 12 the length of a VRF output is
/// checked (`DecCBOR (OutputVRF v)`, ledger-binary `Decoding/DecCBOR.hs:627-639`).
const VRF_OUTPUT_SIZE: usize = 64;

/// `maxTxsPerBlock = fromEnum (maxBound @TxIx)` (`BlockBody/Internal.hs`).
const MAX_TXS_PER_BLOCK: usize = 65_535;

/// `maxLeiosCertSignersBytes = (maxLeiosCommitteeSize + 7) / 8` with a committee of at most
/// 65,536 (`Decoding/DecCBOR.hs:687-688`, `Cardano/Crypto/Leios.hs:202-203`).
const MAX_LEIOS_CERT_SIGNERS_BYTES: usize = 8_192;

fn error(message: String) -> SerializationError {
    SerializationError::CborDecode(message)
}

/// The hash of a Dijkstra header, which is the hash of its block: over the original bytes of
/// the header body followed by the 448 raw bytes of the signature.
///
/// `instance SafeToHash (Header crypto)` has `originalBytes = headerBody <> signature`
/// (`Protocol/Leios/BlockHeader.hs`), so neither the array nor the byte string head that
/// surround them on the wire are covered.
pub fn dijkstra_header_hash(body_cbor: &[u8], kes_signature: &[u8]) -> Hash32 {
    let mut bytes = Vec::with_capacity(body_cbor.len() + kes_signature.len());
    bytes.extend_from_slice(body_cbor);
    bytes.extend_from_slice(kes_signature);
    blake2b_256(&bytes)
}

/// The hash of a Shelley-based header given as its CBOR, `[header_body, signature]`, for code
/// that has no use for the decoded header. `None`: it does not have the form of a header.
pub fn header_hash(era: Era, header_cbor: &[u8]) -> Option<Hash32> {
    if era != Era::Dijkstra {
        return Some(blake2b_256(header_cbor));
    }
    let (body, signature) = split_header(&mut Reader::for_era(header_cbor, era)).ok()?;
    Some(dijkstra_header_hash(body, &signature))
}

/// The size of a header as the envelope check compares it with `maxBlockHeaderSize`, given
/// the length of its CBOR: `originalBytesSize` (`pHeaderSize`, ouroboros-consensus
/// `Shelley/Protocol/Praos.hs`). For Dijkstra that is the body and the raw signature, without
/// the CBOR around them.
pub fn header_size(era: Era, header_cbor: &[u8]) -> Option<u64> {
    if era != Era::Dijkstra {
        return Some(header_cbor.len() as u64);
    }
    let (body, signature) = split_header(&mut Reader::for_era(header_cbor, era)).ok()?;
    Some((body.len() + signature.len()) as u64)
}

/// `decodeRecordNamed "Header" (const 2)`: the original bytes of the body, and the signature.
fn split_header<'b>(r: &mut Reader<'b>) -> Result<(&'b [u8], Vec<u8>), SerializationError> {
    let indef = r.read_record_header("dijkstra header", 2)?;
    let start = r.position();
    r.skip()?;
    let body = r.slice_from(start);
    let signature = read_fixed_bytes(r, KES_SIGNATURE_SIZE, "kes signature")?;
    r.close_record(indef)?;
    Ok((body, signature))
}

/// Decode a header as ChainSync carries it inside its tag 24.
pub(crate) fn decode_dijkstra_block_header(cbor: &[u8]) -> Result<BlockHeader, SerializationError> {
    let mut r = Reader::for_era(cbor, Era::Dijkstra);
    let header = read_header(&mut r)?;
    r.expect_full("block header")?;
    Ok(header)
}

fn read_header(r: &mut Reader<'_>) -> Result<BlockHeader, SerializationError> {
    let (body_cbor, kes_signature) = split_header(r)?;
    let mut r = Reader::for_era(body_cbor, Era::Dijkstra);
    let r = &mut r;

    // `decodeRecordNamed "HeaderBody" (const 12)`
    let indef = r.read_record_header("dijkstra header body", 12)?;
    let block_number = BlockNo(r.read_uint()?);
    let slot = SlotNo(r.read_uint()?);
    let prev_hash = read_prev_hash(r)?;
    let issuer_vkey = read_fixed_bytes(r, ISSUER_VKEY_SIZE, "issuer vkey")?;
    let vrf_vkey = read_fixed_bytes(r, VRF_VKEY_SIZE, "vrf vkey")?;
    let (output, proof) = read_vrf_cert(r)?;
    if output.len() != VRF_OUTPUT_SIZE {
        return Err(error(format!(
            "header vrf output: {} bytes, expected {VRF_OUTPUT_SIZE}",
            output.len()
        )));
    }
    let body_size = read_word32(r, "body size")?;
    let body_hash = read_header_hash32(r)?;
    let operational_cert = read_operational_cert(r)?;
    // `BlockHeaderVersionInfo`: two `Word32`, "neither field is validated upon decoding"
    // (cardano-ledger-core `Block.hs:165-192`). A major above `MaxVersion` decodes here.
    let version = r.read_record_header("header version info", 2)?;
    let protocol_version = ProtocolVersion {
        major: read_word32(r, "protocol major")?,
        minor: read_word32(r, "software tag")?,
    };
    r.close_record(version)?;
    let contains_leios_cert = r.read_bool()?;
    let eb_announcement = read_nullable(r, |r| {
        let indef = r.read_record_header("endorser block announcement", 2)?;
        let hash = read_header_hash32(r)?;
        let size = read_word32(r, "endorser block references size")? as u32;
        r.close_record(indef)?;
        Ok(EbReferencesAnnouncement { hash, size })
    })?;
    r.close_record(indef)?;
    r.expect_full("dijkstra header body")?;

    let mut nonce_input = Vec::with_capacity(1 + output.len());
    nonce_input.push(b'N');
    nonce_input.extend_from_slice(&output);

    Ok(BlockHeader {
        header_hash: dijkstra_header_hash(body_cbor, &kes_signature),
        prev_hash,
        issuer_vkey,
        vrf_vkey,
        vrf_result: VrfOutput { output, proof },
        block_number,
        slot,
        epoch_nonce: Hash32::ZERO,
        body_size,
        body_hash,
        operational_cert,
        protocol_version,
        kes_signature,
        nonce_vrf_output: blake2b_256(&nonce_input).to_vec(),
        nonce_vrf_proof: Vec::new(),
        header_protocol: HeaderProtocol::Praos,
        leios: Some(Box::new(LeiosHeaderFields {
            body_cbor: body_cbor.to_vec(),
            contains_leios_cert,
            eb_announcement,
        })),
    })
}

/// `decodeNullStrictMaybe`: null, or the value.
fn read_nullable<'b, T>(
    r: &mut Reader<'b>,
    value: impl FnOnce(&mut Reader<'b>) -> Result<T, SerializationError>,
) -> Result<Option<T>, SerializationError> {
    if r.peek_major()? == Type::Null {
        r.read_null()?;
        return Ok(None);
    }
    value(r).map(Some)
}

/// `DecCBOR LeiosCert` (`Decoding/DecCBOR.hs:696-712`).
fn read_leios_cert(r: &mut Reader<'_>) -> Result<LeiosCert, SerializationError> {
    let indef = r.read_record_header("Leios certificate", 2)?;
    let signers = read_header_bytes(r)?;
    if signers.len() > MAX_LEIOS_CERT_SIGNERS_BYTES {
        return Err(error(format!(
            "the signers of a Leios certificate have {} bytes, more than {MAX_LEIOS_CERT_SIGNERS_BYTES}",
            signers.len()
        )));
    }
    let signature = read_header_bytes(r)?;
    // `rawDecodeFixedSized @(SigDSIGN BLS12381MinSigDSIGN)`: 48 bytes that decompress to a
    // point on the curve. The subgroup is checked by the verification, not here
    // (cardano-crypto-class `DSIGN/BLS12381/Internal.hs:507-519`).
    blst::min_sig::Signature::uncompress(&signature)
        .map_err(|e| error(format!("the signature of a Leios certificate: {e:?}")))?;
    r.close_record(indef)?;
    Ok(LeiosCert { signers, signature })
}

/// Where the parts of a transaction in a block are, as offsets into the block's CBOR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxSpans {
    pub body: Range<usize>,
    pub witness_set: Range<usize>,
    /// `None`: null.
    pub auxiliary_data: Option<Range<usize>>,
    pub is_valid: bool,
}

/// A block `[header, block_body]` with its header and its certificates decoded and its
/// transactions only located.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DijkstraBlockParts {
    pub header: BlockHeader,
    pub header_span: Range<usize>,
    /// The block body, which the body hash and the body size are taken over.
    pub body_span: Range<usize>,
    pub transactions: Vec<TxSpans>,
    pub certs: DijkstraBlockCerts,
}

/// Split the CBOR of a block, without the era envelope, into its parts.
///
/// Every record is checked down to the parts of the transactions. What is in a transaction is
/// only walked over.
pub fn split_block(cbor: &[u8]) -> Result<DijkstraBlockParts, SerializationError> {
    let mut r = Reader::for_era(cbor, Era::Dijkstra);
    let r = &mut r;
    // `decodeRecordNamed "Block" (const 2)`
    let block_indef = r.read_record_header("dijkstra block", 2)?;
    let header_start = r.position();
    let header = read_header(r)?;
    let header_span = header_start..r.position();

    // `decodeRecordNamed "DijkstraBlockBodyRaw" (const 3)`
    let body_start = r.position();
    let body_indef = r.read_record_header("dijkstra block body", 3)?;
    let mut transactions = Vec::new();
    r.for_each_array_item(|r| {
        let tx = split_transaction(r)?;
        if transactions.len() == MAX_TXS_PER_BLOCK {
            return Err(error(format!(
                "a block of more than {MAX_TXS_PER_BLOCK} transactions"
            )));
        }
        transactions.push(tx);
        Ok(())
    })?;
    let certs = DijkstraBlockCerts {
        leios: read_nullable(r, read_leios_cert)?,
        peras: read_nullable(r, read_header_bytes)?,
    };
    r.close_record(body_indef)?;
    let body_span = body_start..r.position();
    r.close_record(block_indef)?;
    r.expect_full("block")?;
    Ok(DijkstraBlockParts {
        header,
        header_span,
        body_span,
        transactions,
        certs,
    })
}

/// `decodeRecordNamed "DijkstraTx" (const 4)` (`Tx.hs:139-146`). The flag is mandatory in a
/// block and may be `false`, unlike in the mempool form.
fn split_transaction(r: &mut Reader<'_>) -> Result<TxSpans, SerializationError> {
    fn item(r: &mut Reader<'_>) -> Result<Range<usize>, SerializationError> {
        let start = r.position();
        r.skip()?;
        Ok(start..r.position())
    }
    let indef = r.read_record_header("dijkstra transaction in a block", 4)?;
    let body = item(r)?;
    let witness_set = item(r)?;
    let auxiliary_data = read_nullable(r, item)?;
    let is_valid = r.read_bool()?;
    r.close_record(indef)?;
    Ok(TxSpans {
        body,
        witness_set,
        auxiliary_data,
        is_valid,
    })
}

/// Decode a block from its CBOR without the era envelope.
pub(crate) fn decode_dijkstra_block(
    cbor: &[u8],
    mode: DecodeMode,
) -> Result<Block, SerializationError> {
    let parts = split_block(cbor)?;
    let transactions = parts
        .transactions
        .iter()
        .enumerate()
        .map(|(index, spans)| {
            decode_transaction_in_block(cbor, spans, mode)
                .map_err(|e| error(format!("transaction {index} of a Dijkstra block: {e}")))
        })
        .collect::<Result<_, _>>()?;
    Ok(Block {
        header: parts.header,
        transactions,
        era: Era::Dijkstra,
        raw_cbor: None,
        byron: None,
        dijkstra: Some(Box::new(parts.certs)),
    })
}

/// A transaction of an endorser block: in the form that it has in a block, and nothing after it
/// (`decodeEbTxs`, ouroboros-consensus 12.0.1 `Shelley/Leios.hs`, with `decCBOR` of `Tx TopTx`).
pub(crate) fn decode_endorsed_transaction(cbor: &[u8]) -> Result<Transaction, SerializationError> {
    let mut r = Reader::for_era(cbor, Era::Dijkstra);
    let spans = split_transaction(&mut r)?;
    r.expect_full("transaction")?;
    decode_transaction_in_block(cbor, &spans, DecodeMode::Full)
}

fn decode_transaction_in_block(
    block: &[u8],
    spans: &TxSpans,
    mode: DecodeMode,
) -> Result<Transaction, SerializationError> {
    fn whole<'b, T>(
        cbor: &'b [u8],
        what: &str,
        decode: impl FnOnce(&mut Reader<'b>, Era) -> Result<T, SerializationError>,
    ) -> Result<T, SerializationError> {
        let mut r = Reader::for_era(cbor, Era::Dijkstra);
        let value = decode(&mut r, Era::Dijkstra)?;
        r.expect_full(what)?;
        Ok(value)
    }
    let raw_body = &block[spans.body.clone()];
    let raw_witnesses = &block[spans.witness_set.clone()];
    let body = whole(raw_body, "transaction body", |r, _| {
        decode_dijkstra_tx_body(r)
    })?;
    let witness_set = match mode {
        DecodeMode::Full => whole(raw_witnesses, "witness set", decode_conway_witness_set)?,
        DecodeMode::Minimal => {
            // Skipped, but not without the checks that every era makes on the way.
            whole(raw_witnesses, "witness set", |r, era| {
                skip_witness_set_with(r, |r| read_redeemers(r, era).map(drop))
            })?;
            empty_witness_set()
        }
    };
    let auxiliary_data = spans
        .auxiliary_data
        .clone()
        .map(|span| whole(&block[span], "auxiliary data", decode_auxiliary_data))
        .transpose()?;
    Ok(Transaction {
        // `txIdTxBody`: the hash of the original bytes of the body.
        hash: blake2b_256(raw_body),
        era: Era::Dijkstra,
        // As in every era since Alonzo, `raw_cbor` is `[body, witnesses, is_valid, aux]`, the
        // form that `decode_transaction_for_era` and the fee's size read. The four parts are
        // the original ones.
        raw_cbor: Some(super::era_babbage::reconstruct_alonzo_plus_tx_raw_cbor(
            raw_body,
            raw_witnesses,
            spans.is_valid,
            auxiliary_data.as_ref(),
        )),
        body,
        witness_set,
        is_valid: spans.is_valid,
        auxiliary_data,
        raw_body_cbor: Some(raw_body.to_vec()),
        raw_witness_cbor: Some(raw_witnesses.to_vec()),
    })
}
