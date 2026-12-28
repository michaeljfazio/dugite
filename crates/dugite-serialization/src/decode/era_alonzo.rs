//! In-house decoder for the Alonzo era (era tag 5).
//!
//! # Alonzo block wire format
//!
//! After stripping the HFC envelope `[era_tag, inner]`, the inner CBOR is:
//!
//! ```text
//! block = [header, tx_bodies, tx_witness_sets, auxiliary_data_set, invalid_transactions]
//! ```
//!
//! **5 elements** — Alonzo introduced the `invalid_transactions` field (array of
//! tx indices whose `is_valid` flag is `false`). Shelley/Allegra/Mary have 4.
//!
//! ## Header structure (same as Shelley)
//!
//! ```text
//! header = [header_body, kes_signature]
//! header_body = [
//!   block_number,        ; 0 — u64
//!   slot,                ; 1 — u64
//!   prev_hash,           ; 2 — bytes(32) or null
//!   issuer_vkey,         ; 3 — bytes(32)
//!   vrf_vkey,            ; 4 — bytes(32)
//!   nonce_vrf_cert,      ; 5 — [bytes(64), bytes(80)]
//!   leader_vrf_cert,     ; 6 — [bytes(64), bytes(80)]
//!   block_body_size,     ; 7 — u64
//!   block_body_hash,     ; 8 — bytes(32)
//!   op_cert_hot_vkey,    ; 9 — bytes(32)
//!   op_cert_seq_number,  ; 10 — u64
//!   op_cert_kes_period,  ; 11 — u64
//!   op_cert_sigma,       ; 12 — bytes(64)
//!   protocol_major,      ; 13 — u64
//!   protocol_minor,      ; 14 — u64
//! ]
//! ```
//!
//! Fields 9–12 are the operational certificate fields (inline in Shelley/Alonzo).
//!
//! ## Tx body additions over Shelley
//!
//! Allegra added:
//! - key 8: validity_interval_start (slot, u64)
//!
//! Mary added:
//! - key 9: mint ({ policy_id => { asset_name => int } })
//!
//! Alonzo added:
//! - key 11: script_data_hash (bytes(32))
//! - key 13: collateral ([* transaction_input])
//! - key 14: required_signers ([* addr_keyhash(28)]) — padded to Hash32
//! - key 15: network_id (uint 0|1)
//!
//! ## Witness set additions over Shelley
//!
//! - key 3: plutus_v1_scripts ([* bytes])
//! - key 4: plutus_data ([* plutus_data])
//! - key 5: redeemers ([* [tag, index, plutus_data, ex_units]])
//!
//! ## invalid_transactions
//!
//! The 5th element of the block array is `[* tx_index]`. A transaction at
//! `tx_index` in the tx_bodies/witnesses arrays has `is_valid = false`:
//! its collateral inputs are consumed; regular inputs/outputs are skipped.

use crate::decode::era_shelley::read_pre_conway_update_proposal;
use crate::decode::helpers::{
    read_hash28, read_hash32, read_lovelace, read_metadatum, read_network_id,
};
use crate::decode::raw::KeepRaw;
use crate::decode::reader::Reader;
use crate::decode::tree::{into_pairs, read_tree, Frame, Open};
use crate::error::SerializationError;
use dugite_primitives::block::{Block, BlockHeader};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash28, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    AuxiliaryData, BootstrapWitness, Certificate, NativeScript, OutputDatum, PlutusData, Redeemer,
    RedeemerTag, Transaction, TransactionBody, TransactionInput, TransactionMetadatum,
    TransactionOutput, TransactionWitnessSet, VKeyWitness,
};
use dugite_primitives::value::{AssetName, Lovelace, Value};
use minicbor::data::Type;
use num_bigint::BigInt;
use std::collections::BTreeMap;

// ============================================================================
// Decode mode
// ============================================================================

/// Controls whether the witness set is decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeMode {
    /// Decode body, witnesses, aux data.
    Full,
    /// Decode body and aux data only; witness set is left empty.
    Minimal,
}

// ============================================================================
// Top-level entry points
// ============================================================================

/// Decode an Alonzo block from the inner CBOR (after HFC envelope stripping).
pub fn decode_alonzo_block(inner_cbor: &[u8]) -> Result<Block, SerializationError> {
    decode_alonzo_block_mode(inner_cbor, DecodeMode::Full)
}

/// Decode an Alonzo block in minimal mode (witness set skipped).
pub fn decode_alonzo_block_minimal(inner_cbor: &[u8]) -> Result<Block, SerializationError> {
    decode_alonzo_block_mode(inner_cbor, DecodeMode::Minimal)
}

/// Decode JUST the block header from the inner header CBOR (issue #654 —
/// eager per-peer header validation in the ChainSync receive loop).
///
/// Covers Allegra, Mary, and Alonzo eras — all three share the same
/// header format (TPraos with split nonce/leader VRF outputs). See
/// `era_conway::decode_conway_block_header` for the contract.
pub fn decode_alonzo_block_header(inner_cbor: &[u8]) -> Result<BlockHeader, SerializationError> {
    let mut r = Reader::new(inner_cbor);
    let raw = KeepRaw::parse_with(&mut r, decode_alonzo_header_inner)?;
    // `decodeFullAnnotator`: a byte after the header is a decode failure (leftover).
    r.expect_full("block header")?;
    let header_hash = blake2b_256(raw.raw);
    let mut h = raw.value;
    h.header_hash = header_hash;
    Ok(h)
}

// ============================================================================
// Block decoder (shared by Allegra/Mary/Alonzo)
// ============================================================================

/// Decode an Alonzo (or Allegra/Mary) block with a specific era label.
///
/// `era` is the era to stamp on the resulting `Block` and `Transaction` structs.
/// The 4-element vs 5-element block structure is determined by `has_invalid_txs`.
pub(crate) fn decode_alonzo_family_block(
    inner_cbor: &[u8],
    era: Era,
    has_invalid_txs: bool,
    mode: DecodeMode,
) -> Result<Block, SerializationError> {
    decode_alonzo_family_block_spans(inner_cbor, era, has_invalid_txs, mode, None)
}

/// [`decode_alonzo_family_block`], additionally recording the `(start, end)` offsets (into
/// `inner_cbor`) of each body component into `spans`: the typed measure of the segments the
/// block-body hash covers.
pub(crate) fn decode_alonzo_family_block_spans(
    inner_cbor: &[u8],
    era: Era,
    has_invalid_txs: bool,
    mode: DecodeMode,
    mut spans: Option<&mut Vec<(usize, usize)>>,
) -> Result<Block, SerializationError> {
    let mut r = Reader::for_era(inner_cbor, era);

    // Haskell `decodeRecordNamed "Block" (const blockSize)`: definite, or indefinite with the
    // break after the last component.
    let expected_len = if has_invalid_txs { 5 } else { 4 };
    let block_indef = r.read_record_header("alonzo-family block", expected_len)?;

    // -------------------------------------------------------------------------
    // 1. Header
    // -------------------------------------------------------------------------
    let header = {
        let raw = KeepRaw::parse_with(&mut r, decode_alonzo_header_inner)?;
        let header_hash = blake2b_256(raw.raw);
        let mut h = raw.value;
        h.header_hash = header_hash;
        h
    };

    // -------------------------------------------------------------------------
    // 2. tx_bodies — array of KeepRaw<TransactionBody>, DEFINITE OR INDEFINITE.
    //
    // Mainnet blocks encode tx_bodies as an indefinite-length array (`9f … ff`)
    // in some blocks (e.g. Allegra epoch 238, slot 17625607). The previous
    // `read_array_header().unwrap_or(0)` treated indefinite (None) as zero txs,
    // skipped every body, and then misread the first tx body (a map) as the
    // witness array — "expected array, got map at position 1007". Read until the
    // break byte for the indefinite case (matches the Shelley decoder fix).
    let bodies_start = r.position();
    let tx_count_hdr = r.read_array_header()?;
    let alloc_cap = r.safe_alloc_capacity(tx_count_hdr.unwrap_or(0));
    let mut raw_bodies: Vec<Vec<u8>> = Vec::with_capacity(alloc_cap);
    let mut parsed_bodies: Vec<TransactionBody> = Vec::with_capacity(alloc_cap);

    let mut bi = 0u64;
    loop {
        match tx_count_hdr {
            Some(n) if bi >= n => break,
            None if r.peek_major()? == minicbor::data::Type::Break => {
                r.skip()?; // consume the indefinite-array break byte
                break;
            }
            _ => {}
        }
        let body = KeepRaw::parse_with(&mut r, |r| decode_alonzo_tx_body(r, era))?;
        raw_bodies.push(body.raw.to_vec());
        parsed_bodies.push(body.value);
        bi += 1;
    }
    if let Some(spans) = spans.as_mut() {
        spans.push((bodies_start, r.position()));
    }

    // -------------------------------------------------------------------------
    // 3. tx_witness_sets — DEFINITE OR INDEFINITE.
    // -------------------------------------------------------------------------
    let witnesses_start = r.position();
    let witness_count_hdr = r.read_array_header()?;
    let ws_alloc_cap = r.safe_alloc_capacity(witness_count_hdr.unwrap_or(0));
    let mut raw_witnesses: Vec<Vec<u8>> = Vec::with_capacity(ws_alloc_cap);
    let mut parsed_witnesses: Vec<Option<TransactionWitnessSet>> = Vec::with_capacity(ws_alloc_cap);

    let mut wi = 0u64;
    loop {
        match witness_count_hdr {
            Some(n) if wi >= n => break,
            None if r.peek_major()? == minicbor::data::Type::Break => {
                r.skip()?;
                break;
            }
            _ => {}
        }
        if mode == DecodeMode::Full {
            let ws = KeepRaw::parse_with(&mut r, |r| decode_alonzo_witness_set(r, era))?;
            raw_witnesses.push(ws.raw.to_vec());
            parsed_witnesses.push(Some(ws.value));
        } else {
            let ws_start = r.position();
            skip_witness_set_with(&mut r, |r| r.read_array(read_redeemer).map(drop))?;
            raw_witnesses.push(r.slice_from(ws_start).to_vec());
            parsed_witnesses.push(None);
        }
        wi += 1;
    }
    if let Some(spans) = spans.as_mut() {
        spans.push((witnesses_start, r.position()));
    }

    // -------------------------------------------------------------------------
    // 4. auxiliary_data_set
    // -------------------------------------------------------------------------
    let aux_start = r.position();
    let aux_map = decode_alonzo_aux_data_map(&mut r, era)?;
    crate::decode::helpers::check_block_indices_in_range(
        "Auxiliarydata",
        aux_map.keys().map(|k| u64::from(*k)),
        parsed_bodies.len(),
    )?;
    if let Some(spans) = spans.as_mut() {
        spans.push((aux_start, r.position()));
    }

    // -------------------------------------------------------------------------
    // 5. invalid_transactions (Alonzo+ only)
    // -------------------------------------------------------------------------
    let mut invalid_tx_indices: Vec<u64> = Vec::new();
    if has_invalid_txs {
        let invalid_start = r.position();
        // DEFINITE OR INDEFINITE array of tx indices.
        let inv_count_hdr = r.read_array_header()?;
        let mut ii = 0u64;
        loop {
            match inv_count_hdr {
                Some(n) if ii >= n => break,
                None if r.peek_major()? == minicbor::data::Type::Break => {
                    r.skip()?;
                    break;
                }
                _ => {}
            }
            let idx = r.read_uint()?;
            crate::decode::helpers::check_block_indices_in_range(
                "IsValid",
                [idx],
                parsed_bodies.len(),
            )?;
            invalid_tx_indices.push(idx);
            ii += 1;
        }
        if let Some(spans) = spans.as_mut() {
            spans.push((invalid_start, r.position()));
        }
    }
    r.close_record(block_indef)?;
    // The block is decoded from an exact byte string (a BlockFetch tag-24 payload via
    // `unwrapCBORinCBOR`, or a ChainDB slice via `parseBlock`), so a byte after it is a
    // leftover: "trailing bytes in CBOR-in-CBOR" / `TrailingDataError` in Haskell.
    r.expect_full("block")?;
    let valid_flags = crate::decode::helpers::valid_flags_from_ascending(
        parsed_bodies.len(),
        &invalid_tx_indices,
    )?;

    // -------------------------------------------------------------------------
    // Build transactions
    // -------------------------------------------------------------------------
    let transactions: Result<Vec<Transaction>, SerializationError> = parsed_bodies
        .into_iter()
        .enumerate()
        .map(|(i, body)| {
            let raw_body = raw_bodies[i].clone();
            let tx_hash = blake2b_256(&raw_body);

            let is_valid = valid_flags[i];

            let witness_set = match parsed_witnesses.get(i).and_then(|w| w.as_ref()) {
                Some(ws) => ws.clone(),
                None => empty_witness_set(),
            };
            let raw_witness = raw_witnesses.get(i).cloned();
            let auxiliary_data = aux_map.get(&(i as u32)).cloned();

            // Reconstruct full wire-format tx CBOR for fee-size calculation.
            // Haskell toCBORForSizeComputation (Alonzo+) = array(3)[body,wits,aux];
            // we build array(4) and fee_tx_size() subtracts the 1-byte is_valid.
            let raw_cbor = if has_invalid_txs {
                // Alonzo+ era: include the is_valid byte.
                Some(
                    crate::decode::era_babbage::reconstruct_alonzo_plus_tx_raw_cbor(
                        &raw_body,
                        raw_witness.as_deref().unwrap_or(&[0xA0]),
                        is_valid,
                        auxiliary_data.as_ref(),
                    ),
                )
            } else {
                // Pre-Alonzo era (Shelley/Allegra/Mary via this path when
                // has_invalid_txs=false): no is_valid byte; wire = array(3).
                Some(
                    crate::decode::era_shelley::reconstruct_pre_alonzo_tx_raw_cbor(
                        &raw_body,
                        raw_witness.as_deref().unwrap_or(&[0xA0]),
                        auxiliary_data.as_ref(),
                    ),
                )
            };

            Ok(Transaction {
                hash: tx_hash,
                era,
                body,
                witness_set,
                is_valid,
                auxiliary_data,
                raw_cbor,
                raw_body_cbor: Some(raw_body),
                raw_witness_cbor: raw_witness,
            })
        })
        .collect();
    let transactions = transactions?;

    Ok(Block {
        header,
        transactions,
        era,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    })
}

fn decode_alonzo_block_mode(
    inner_cbor: &[u8],
    mode: DecodeMode,
) -> Result<Block, SerializationError> {
    decode_alonzo_family_block(inner_cbor, Era::Alonzo, true, mode)
}

fn empty_witness_set() -> TransactionWitnessSet {
    TransactionWitnessSet {
        vkey_witnesses: Vec::new(),
        native_scripts: Vec::new(),
        bootstrap_witnesses: Vec::new(),
        plutus_v1_scripts: Vec::new(),
        plutus_v2_scripts: Vec::new(),
        plutus_v3_scripts: Vec::new(),
        plutus_data: Vec::new(),
        redeemers: Vec::new(),
        raw_redeemers_cbor: None,
        raw_plutus_data_cbor: None,
        original_script_data_hash: None,
    }
}

// ============================================================================
// Header decoder (same as Shelley — 15-field inline opcert)
// ============================================================================

pub(crate) fn decode_alonzo_header_inner(
    r: &mut Reader<'_>,
) -> Result<BlockHeader, SerializationError> {
    // Shelley, Allegra, Mary and Alonzo share the TPraos header (`BHeaderRaw` / `BHBody`,
    // `Cardano.Protocol.TPraos.BlockHeader`), so one decoder covers all four.
    crate::decode::era_shelley::decode_shelley_header_inner(r)
}

// ============================================================================
// Transaction body decoder
// ============================================================================

/// Decode an Alonzo (or Allegra/Mary) transaction body.
///
/// The map key set depends on the era:
/// - Shelley: keys 0–7
/// - Allegra: + key 8 (validity_interval_start)
/// - Mary: + key 9 (mint)
/// - Alonzo: + keys 11, 13, 14, 15
pub(crate) fn decode_alonzo_tx_body(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<TransactionBody, SerializationError> {
    let mut inputs: Vec<TransactionInput> = Vec::new();
    let mut outputs: Vec<TransactionOutput> = Vec::new();
    let mut fee = Lovelace(0);
    // Keys seen in the body map, for the required-key and duplicate-key checks
    // (#1345, #1364). Allegra and Mary share `AllegraTxBodyRaw`
    // (`type MaryTxBodyRaw l = AllegraTxBodyRaw MultiAsset l MaryEra`).
    let mut seen_keys: u64 = 0;
    let type_name = match era {
        Era::Alonzo => "AlonzoTxBodyRaw",
        _ => "AllegraTxBodyRaw",
    };
    let mut ttl: Option<SlotNo> = None;
    let mut certificates: Vec<Certificate> = Vec::new();
    let mut withdrawals: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
    let mut auxiliary_data_hash: Option<Hash32> = None;
    let mut validity_interval_start: Option<SlotNo> = None;
    let mut mint: BTreeMap<Hash28, BTreeMap<AssetName, i64>> = BTreeMap::new();
    let mut script_data_hash: Option<Hash32> = None;
    let mut collateral: Vec<TransactionInput> = Vec::new();
    let mut required_signers: Vec<Hash32> = Vec::new();
    let mut network_id: Option<u8> = None;
    let mut update: Option<dugite_primitives::transaction::UpdateProposal> = None;

    let map_len = r.read_map_header()?;
    let n_entries = match map_len {
        Some(n) => n as i64,
        None => -1,
    };

    let mut i = 0i64;
    loop {
        if n_entries >= 0 && i >= n_entries {
            break;
        }
        if n_entries < 0 {
            let ty = r.peek_major()?;
            if ty == Type::Break {
                r.skip()?;
                break;
            }
        }
        i += 1;

        let key = r.read_uint()?;
        crate::decode::helpers::mark_body_key(&mut seen_keys, key, type_name)?;
        match key {
            0 => {
                inputs = r.read_array(read_tx_input)?;
            }
            1 => {
                outputs = r.read_array(|r| read_alonzo_tx_output_with_raw(r, era))?;
            }
            2 => {
                fee = read_lovelace(r)?;
            }
            3 => {
                ttl = Some(SlotNo(r.read_uint()?));
            }
            4 => {
                certificates = r.read_array(|r| read_alonzo_certificate(r))?;
            }
            5 => {
                withdrawals = read_withdrawals(r)?;
            }
            6 => {
                // update = [proposed_protocol_parameter_updates, epoch]
                // Decoded so the boundary handler can apply pre-Conway PPUPs.
                // See `era_shelley::read_pre_conway_update_proposal` and #624.
                // `era` (Allegra/Mary/Alonzo here) selects the embedded PPU's
                // valid key set (issue #1013).
                update = Some(read_pre_conway_update_proposal(r, era)?);
            }
            7 => {
                auxiliary_data_hash = Some(read_hash32(r)?);
            }
            8 => {
                // validity_interval_start (Allegra+)
                validity_interval_start = Some(SlotNo(r.read_uint()?));
            }
            9 => {
                // mint (Mary+): { policy_id => { asset_name => int } }
                mint = read_mint_map(r)?;
            }
            11 if matches!(era, Era::Alonzo) => {
                // script_data_hash (Alonzo-only; Allegra/Mary reject)
                script_data_hash = Some(read_hash32(r)?);
            }
            13 if matches!(era, Era::Alonzo) => {
                // collateral (Alonzo-only; Allegra/Mary reject)
                collateral = r.read_array(read_tx_input)?;
            }
            14 if matches!(era, Era::Alonzo) => {
                // required_signers (Alonzo-only): [* addr_keyhash(28)] → padded to Hash32
                required_signers = r.read_array(|r| {
                    let h28 = read_hash28(r)?;
                    Ok(h28.to_hash32_padded())
                })?;
            }
            15 if matches!(era, Era::Alonzo) => {
                // network_id (Alonzo-only; Allegra/Mary reject)
                network_id = Some(read_network_id(r)?);
            }
            _ => {
                // Unknown/out-of-era tx-body key — HARD REJECT, per upstream
                // per-era SparseKeyed bodyFields catch-all (invalidField n ->
                // cborError). Allegra/Mary know 0..9; Alonzo adds 11,13,14,15
                // (NOT 10,12). See #31-E.
                return Err(SerializationError::CborDecode(format!(
                    "{era:?} tx body: unknown/invalid key {key}"
                )));
            }
        }
    }

    // Haskell `decodeSparse` required-key check (cardano-ledger-binary `Coders.hs`
    // L552-559, `unusedRequiredKeys` L642-653): keys 0 (inputs), 1 (outputs) and 2
    // (fee) must be present, no decoder-version gate. See #1345.
    crate::decode::helpers::require_body_keys(
        &format!("{era:?} tx body"),
        seen_keys,
        &[(0, "inputs"), (1, "outputs"), (2, "fee")],
    )?;

    Ok(TransactionBody {
        inputs,
        outputs,
        fee,
        ttl,
        certificates,
        withdrawals,
        auxiliary_data_hash,
        validity_interval_start,
        mint,
        script_data_hash,
        collateral,
        required_signers,
        network_id,
        collateral_return: None,      // Babbage+
        total_collateral: None,       // Babbage+
        reference_inputs: Vec::new(), // Babbage+
        update,
        voting_procedures: BTreeMap::new(), // Conway+
        proposal_procedures: Vec::new(),    // Conway+
        treasury_value: None,
        donation: None,
        sub_transactions: Vec::new(), // Dijkstra+
        starting_account_balance_intervals: Vec::new(),
        account_balance_intervals: Vec::new(), // Dijkstra+
        direct_deposits: BTreeMap::new(),      // Dijkstra+
        guards: Vec::new(),                    // Dijkstra+
    })
}

fn read_tx_input(r: &mut Reader<'_>) -> Result<TransactionInput, SerializationError> {
    // Haskell `TxIn`: `decodeRecordNamed "TxIn" (const 2)`, identical in every era.
    crate::decode::era_conway::read_tx_input(r)
}

/// Read an Alonzo-era transaction output: `[address, value]` or `[address, value, datum_hash]`.
///
/// Alonzo outputs are always the legacy array format (not the Babbage map format).
fn read_alonzo_tx_output(
    r: &mut Reader<'_>,
    _era: Era,
) -> Result<TransactionOutput, SerializationError> {
    // Haskell `Alonzo/TxOut.hs`: `decodeListLenOrIndef`; definite 2 or 3, or an indefinite
    // array of 2 or 3 elements closed by a break ("Excess terms in txout" otherwise).
    let arr_len = r.read_array_header()?;
    if !matches!(arr_len, Some(2) | Some(3) | None) {
        return Err(SerializationError::CborDecode(format!(
            "alonzo tx_out: expected array(2) or array(3), got {arr_len:?}"
        )));
    }

    let addr_bytes = r.read_bytes_vec()?;
    let address = r
        .decode_address(&addr_bytes)
        .map_err(|e| SerializationError::InvalidData(format!("alonzo output address: {e}")))?;

    let value = read_value(r)?;

    let has_datum_hash = match arr_len {
        Some(n) => n == 3,
        None => r.peek_major()? != Type::Break,
    };
    let datum = if has_datum_hash {
        let dh = read_hash32(r)?;
        OutputDatum::DatumHash(dh)
    } else {
        OutputDatum::None
    };
    r.close_record(arr_len.is_none())?;

    Ok(TransactionOutput {
        address,
        value,
        datum,
        script_ref: None,
        is_legacy: true,
        raw_cbor: None,
    })
}

/// Read an Alonzo-family (Allegra / Mary / Alonzo) `transaction_output` from the
/// reader and capture its original CBOR bytes in `raw_cbor`.
///
/// Wraps [`read_alonzo_tx_output`] with [`KeepRaw::parse_with`] so that pre-Conway
/// outputs carry the exact wire bytes they were decoded from, matching the Conway
/// path's [`crate::decode::era_conway`] `read_babbage_tx_output_with_raw`. Without
/// this, every Mary/Alonzo output reaches the ledger with `raw_cbor == None`,
/// forcing `raw_cbor`-dependent paths (e.g. Rule 5 min-UTxO size) onto a re-encode
/// fallback. See issue #857.
fn read_alonzo_tx_output_with_raw(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<TransactionOutput, SerializationError> {
    let raw = KeepRaw::parse_with(r, |r| read_alonzo_tx_output(r, era))?;
    let mut output = raw.value;
    output.raw_cbor = Some(raw.raw.to_vec());
    Ok(output)
}

/// Read a Value: either a plain uint (ADA only) or `[coin, multiasset_map]`.
pub(crate) fn read_value(r: &mut Reader<'_>) -> Result<Value, SerializationError> {
    let ty = r.peek_major()?;
    match ty {
        Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
            let coin = r.read_uint()?;
            Ok(Value::lovelace(coin))
        }
        Type::Array | Type::ArrayIndef => {
            // Haskell `decodeMaryValue` pair is `RecD MaryValue` below decoder version 12:
            // the indefinite form is `9f ff <coin> <multiasset>` (see `Reader::read_recd_header`).
            let indef = r.read_recd_header("value array", 2)?;
            let coin = Lovelace(r.read_uint()?);
            let multi_asset = read_multiasset_map_u64(r)?;
            r.close_record(indef)?;
            if multi_asset.is_empty() {
                Ok(Value::lovelace(coin.0))
            } else {
                Ok(Value { coin, multi_asset })
            }
        }
        other => Err(SerializationError::CborDecode(format!(
            "value: expected uint or array, got {other}"
        ))),
    }
}

fn read_multiasset_map_u64(
    r: &mut Reader<'_>,
) -> Result<BTreeMap<Hash28, BTreeMap<AssetName, u64>>, SerializationError> {
    // Both the outer policy map and inner asset maps may be definite or
    // indefinite-length. Use read_map() which handles both transparently.
    let entries = r.read_map(
        |r| {
            let policy_bytes = r.read_bytes_cow()?;
            Hash28::try_from(&*policy_bytes).map_err(|_| SerializationError::InvalidLength {
                expected: 28,
                got: policy_bytes.len(),
            })
        },
        |r| {
            let asset_entries = r.read_map(
                |r| {
                    let name_bytes = r.read_bytes_vec()?;
                    AssetName::new(name_bytes).map_err(|_| {
                        SerializationError::CborDecode("multiasset: asset name too long".into())
                    })
                },
                |r| r.read_uint(),
            )?;
            let mut assets: BTreeMap<AssetName, u64> = BTreeMap::new();
            for (k, v) in asset_entries {
                assets.insert(k, v);
            }
            Ok(assets)
        },
    )?;
    // Haskell `decodeMultiAsset` (Mary/Value.hs) for decoder version < 9
    // (Alonzo/Babbage era CBOR) uses `decodeWithPrunning`:
    //
    // ```haskell
    // decodeWithPrunning =
    //   pruneZeroMultiAsset . MultiAsset <$> decodeMap decCBOR (decodeMap decCBOR decodeAmount)
    // pruneZeroMultiAsset = filterMultiAsset (\_ _ -> (/= 0))
    // ```
    //
    // Zero-quantity assets are ACCEPTED on the wire and pruned, and a policy
    // whose asset map becomes (or arrives) empty is dropped entirely
    // (`filterMultiAsset` guards `not (null newAssetMap)`). The pruned value
    // is what the ledger stores and what Plutus ScriptContexts see — keeping
    // zeros made every script walking such a Value over-cost vs cardano-node
    // (#730). Conway (v9+) instead REJECTS zeros — see
    // era_conway::read_multiasset_map_u64.
    // `pruneZeroMultiAsset . MultiAsset <$> decodeMap ..` (cardano-ledger 95b369053fd3
    // `eras/mary/impl/src/Cardano/Ledger/Mary/Value.hs` L345-346): the policy map is built
    // FIRST (a repeated policy keeps its LAST entry), THEN pruned. Pruning each entry before
    // the last-wins insert kept `{P:{a:5}}` from `{P:{a:5}, P:{a:0}}` or `{P:{a:5}, P:{}}`,
    // where Haskell drops P.
    let pruned = crate::decode::era_alonzo::prune_zero_multi_asset(entries.into_iter().collect());
    crate::decode::helpers::check_multiasset_small_enough(&pruned)?;
    Ok(pruned)
}

/// `pruneZeroMultiAsset` (`Mary/Value.hs`): drop zero quantities, then drop a policy whose
/// asset map is (or became) empty. Applied to the ALREADY last-wins policy map.
pub(crate) fn prune_zero_multi_asset<A: Ord, Q: Default + PartialEq>(
    policies: BTreeMap<Hash28, BTreeMap<A, Q>>,
) -> BTreeMap<Hash28, BTreeMap<A, Q>> {
    policies
        .into_iter()
        .filter_map(|(policy, mut assets)| {
            assets.retain(|_, q| *q != Q::default());
            (!assets.is_empty()).then_some((policy, assets))
        })
        .collect()
}

/// Read a mint map: `{ policy_id => { asset_name => int } }`.
/// Quantities are signed (minting is positive, burning is negative).
fn read_mint_map(
    r: &mut Reader<'_>,
) -> Result<BTreeMap<Hash28, BTreeMap<AssetName, i64>>, SerializationError> {
    // Both the outer policy map and inner asset maps may be definite or
    // indefinite-length. Use read_map() which handles both transparently.
    let entries = r.read_map(
        |r| {
            // key: policy_id bytes(28)
            let policy_bytes = r.read_bytes_cow()?;
            Hash28::try_from(&*policy_bytes).map_err(|_| SerializationError::InvalidLength {
                expected: 28,
                got: policy_bytes.len(),
            })
        },
        |r| {
            // value: { asset_name => signed_int }
            let asset_entries = r.read_map(
                |r| {
                    let name_bytes = r.read_bytes_vec()?;
                    AssetName::new(name_bytes).map_err(|_| {
                        SerializationError::CborDecode("mint: asset name too long".into())
                    })
                },
                |r| crate::decode::helpers::mint_amount(r),
            )?;
            let mut assets: BTreeMap<AssetName, i64> = BTreeMap::new();
            for (k, v) in asset_entries {
                assets.insert(k, v);
            }
            Ok(assets)
        },
    )?;
    // Same pre-v9 `decodeWithPrunning` semantics as `read_multiasset_map_u64`
    // above: the mint field shares Haskell's `decodeMultiAsset` (with a signed
    // amount decoder), so zero quantities are pruned and emptied policies
    // dropped.
    // `pruneZeroMultiAsset . MultiAsset <$> decodeMap ..` (cardano-ledger 95b369053fd3
    // `eras/mary/impl/src/Cardano/Ledger/Mary/Value.hs` L345-346): the policy map is built
    // FIRST (a repeated policy keeps its LAST entry), THEN pruned. Pruning each entry before
    // the last-wins insert kept `{P:{a:5}}` from `{P:{a:5}, P:{a:0}}` or `{P:{a:5}, P:{}}`,
    // where Haskell drops P.
    let pruned = crate::decode::era_alonzo::prune_zero_multi_asset(entries.into_iter().collect());
    crate::decode::helpers::check_multiasset_small_enough(&pruned)?;
    Ok(pruned)
}

fn read_withdrawals(r: &mut Reader<'_>) -> Result<BTreeMap<Vec<u8>, Lovelace>, SerializationError> {
    // Withdrawals: { reward_account_bytes => coin }, definite or indefinite. The duplicate
    // rule is `decodeMap`'s (see `era_shelley::read_withdrawals`).
    crate::decode::era_shelley::read_withdrawals(r)
}

// ============================================================================
// Certificate decoder (Alonzo — same as Shelley certs 0-6)
// ============================================================================

/// Read a single certificate from CBOR. Re-exported as `read_alonzo_cert_inner` for
/// use by the Babbage decoder which shares the same certificate encoding.
pub(crate) fn read_alonzo_cert_inner(
    r: &mut Reader<'_>,
) -> Result<Certificate, SerializationError> {
    read_alonzo_certificate(r)
}

fn read_alonzo_certificate(r: &mut Reader<'_>) -> Result<Certificate, SerializationError> {
    // Allegra through Babbage certificates are the Shelley `ShelleyTxCert` (same
    // `decodeRecordSum`, tags 0-6): one decoder serves every era.
    crate::decode::era_shelley::read_shelley_certificate(r)
}

/// A 28-byte hash as read by the certificate decoders (test-only here: the production
/// certificate path is `era_shelley::read_shelley_certificate`).
#[cfg(test)]
fn read_hash28_cert(r: &mut Reader<'_>) -> Result<Hash28, SerializationError> {
    let bytes = r.read_bytes_cow()?;
    Hash28::try_from(&*bytes).map_err(|_| SerializationError::InvalidLength {
        expected: 28,
        got: bytes.len(),
    })
}

// ============================================================================
// Witness set decoder
// ============================================================================

/// Decode an Allegra, Mary or Alonzo witness set. Keys 3 and up exist in Alonzo only.
///
/// ```text
/// transaction_witness_set = {
///   ? 0 : [* vkeywitness],       ; vkey_witnesses
///   ? 1 : [* native_script],     ; native_scripts
///   ? 2 : [* bootstrap_witness], ; bootstrap_witnesses
///   ? 3 : [* bytes],             ; plutus_v1_scripts
///   ? 4 : [* plutus_data],       ; plutus_data
///   ? 5 : [* [tag, idx, data, ex_units]], ; redeemers
/// }
/// ```
pub(crate) fn decode_alonzo_witness_set(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<TransactionWitnessSet, SerializationError> {
    let mut vkey_witnesses: Vec<VKeyWitness> = Vec::new();
    let mut native_scripts = Vec::new();
    let mut bootstrap_witnesses = Vec::new();
    let mut plutus_v1_scripts: Vec<Vec<u8>> = Vec::new();
    let mut raw_plutus_data: Option<Vec<u8>> = None;
    let mut plutus_data: Vec<PlutusData> = Vec::new();
    let mut raw_redeemers: Option<Vec<u8>> = None;
    let mut redeemers: Vec<Redeemer> = Vec::new();

    let map_len = r.read_map_header()?;
    let n_entries = match map_len {
        Some(n) => n as i64,
        None => -1,
    };

    let mut i = 0i64;
    let mut seen_keys = 0u64;
    loop {
        if n_entries >= 0 && i >= n_entries {
            break;
        }
        if n_entries < 0 {
            let ty = r.peek_major()?;
            if ty == Type::Break {
                r.skip()?;
                break;
            }
        }
        i += 1;

        let key = r.read_uint()?;
        crate::decode::helpers::mark_witness_set_key(&mut seen_keys, key, era)?;
        match key {
            0 => {
                vkey_witnesses = r.read_array(|r| {
                    // Haskell `WitVKey`: `decodeRecordNamed "WitVKey" (const 2)`.
                    let indef = r.read_record_header("vkeywitness", 2)?;
                    let vkey = r.read_bytes_exact(Reader::WITNESS_VKEY_SIZE, "vkey")?;
                    let signature =
                        r.read_bytes_exact(Reader::WITNESS_SIGNATURE_SIZE, "signature")?;
                    r.close_record(indef)?;
                    Ok(VKeyWitness { vkey, signature })
                })?;
            }
            1 => {
                native_scripts = r.read_array(|r| read_native_script(r, era))?;
            }
            2 => {
                bootstrap_witnesses = r.read_array(|r| {
                    // Haskell `BootstrapWitness`: `decodeRecordNamed ... (const 4)`.
                    let indef = r.read_record_header("bootstrap_witness", 4)?;
                    let vkey = r.read_bytes_exact(Reader::WITNESS_VKEY_SIZE, "vkey")?;
                    let sig = r.read_bytes_exact(Reader::WITNESS_SIGNATURE_SIZE, "signature")?;
                    let chain_code = r.read_chain_code()?;
                    let attrs = r.read_bytes_vec()?;
                    r.close_record(indef)?;
                    Ok(BootstrapWitness {
                        vkey,
                        signature: sig,
                        chain_code,
                        attributes: attrs,
                    })
                })?;
            }
            // `ShelleyTxWits` is the witness set of Allegra and Mary too (`Allegra/TxWits.hs`
            // L23, `Mary/TxWits.hs`), and it has keys 0 to 2 only (`Shelley/TxWits.hs` L242-265).
            3.. if era != Era::Alonzo => {
                return Err(SerializationError::CborDecode(format!(
                    "witness set: unknown key {key}"
                )));
            }
            3 => {
                // plutus_v1_scripts: [* bytes]
                plutus_v1_scripts = r.read_array(|r| r.read_bytes_vec())?;
            }
            4 => {
                // plutus_data: [* plutus_data]
                // Capture raw bytes for script_data_hash computation.
                let pd_start = r.position();
                let items = r.read_array(|r| read_plutus_data(r))?;
                raw_plutus_data = Some(r.slice_from(pd_start).to_vec());
                plutus_data = items;
            }
            5 => {
                // redeemers: [* [tag, index, data, ex_units]]
                let rd_start = r.position();
                let items = r.read_array(|r| read_redeemer(r))?;
                raw_redeemers = Some(r.slice_from(rd_start).to_vec());
                // Haskell Map.fromList semantics: duplicate (tag, index)
                // entries collapse, last wins (#753). Raw bytes above keep
                // the duplicates for script-integrity hashing.
                redeemers = crate::decode::helpers::dedup_redeemers_last_wins(items);
            }
            6 | 7 => {
                crate::decode::helpers::read_no_plutus_scripts(r, key, era)?;
            }
            _ => {
                // Haskell cardano-ledger decodes the witness set via SparseKeyed
                // with field-picker `txWitnessField n = invalidField n`, so an
                // unknown map key hard-fails the decode (invalidField -> Invalid n
                // -> invalidKey -> cborError). Not version-gated — reject in every
                // era (Allegra/Mary/Alonzo all route through this decoder). Mirror
                // that strictness here instead of silently skipping.
                return Err(SerializationError::CborDecode(format!(
                    "witness set: unknown key {key}"
                )));
            }
        }
    }

    crate::decode::helpers::collapse_address_witnesses(
        era,
        &mut vkey_witnesses,
        &mut bootstrap_witnesses,
    )?;

    Ok(TransactionWitnessSet {
        vkey_witnesses,
        native_scripts,
        bootstrap_witnesses,
        plutus_v1_scripts,
        plutus_v2_scripts: Vec::new(),
        plutus_v3_scripts: Vec::new(),
        plutus_data,
        redeemers,
        raw_redeemers_cbor: raw_redeemers,
        raw_plutus_data_cbor: raw_plutus_data,
        original_script_data_hash: None,
    })
}

/// Read a single native script from CBOR. Re-exported as `read_native_script_from_cbor` for
/// use by the Babbage decoder which shares the same native script encoding.
pub(crate) fn read_native_script_from_cbor(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<NativeScript, SerializationError> {
    read_native_script(r, era)
}

fn read_native_script(r: &mut Reader<'_>, era: Era) -> Result<NativeScript, SerializationError> {
    read_native_script_dialect(r, crate::decode::native_script::Dialect::for_era(era))
}

/// Auxiliary-data native scripts decode through the same per-era `Timelock` decoder as
/// witness-set scripts: `Alonzo/TxAuxData.hs:245-257` (`decodeStrictSeq decCBOR`) and
/// `Allegra/TxAuxData.hs:189-210` both reach `DecCBOR (Annotator (NativeScript era))`.
fn read_aux_native_script(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<NativeScript, SerializationError> {
    read_native_script(r, era)
}

fn read_native_script_dialect(
    r: &mut Reader<'_>,
    dialect: crate::decode::native_script::Dialect,
) -> Result<NativeScript, SerializationError> {
    // Iterative and unbounded in depth, like Haskell's `Timelock` decoder
    // (`Allegra/Scripts.hs:235-245`, cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5);
    // see `decode::native_script`. Accepts definite and indefinite outer arrays
    // (`decodeRecordSum` -> `decodeListLenOrIndef`, issue #862).
    crate::decode::native_script::read_native_script(r, dialect)
}

/// Advance past one witness set exactly as the typed witness-set decoders consume it, building
/// nothing (the `minimal` block mode).
///
/// A structural walk is not enough: the only `RecD` a witness set holds is the `ExUnits` of a
/// redeemer, and below decoder version 12 its indefinite form `9f ff <mem> <steps>` is an
/// empty array followed by two sibling fields, which a structural walk measures wrongly. So the
/// redeemers entry (key 5) is read by the real redeemer decoder, `redeemers`, and every other
/// entry (none of which holds a `RecD`) is skipped structurally.
pub(crate) fn skip_witness_set_with<F>(
    r: &mut Reader<'_>,
    mut redeemers: F,
) -> Result<(), SerializationError>
where
    F: FnMut(&mut Reader<'_>) -> Result<(), SerializationError>,
{
    // `for_each_field_entry` also refuses a repeated key (`SparseKeyed` / `decodeSparseKeyed`,
    // no decoder-version gate), the same refusal the full decode makes.
    r.for_each_field_entry(|r, key| if key == 5 { redeemers(r) } else { r.skip() })
}

/// Read a single Plutus redeemer: `[tag, index, plutus_data, ex_units]`.
pub(crate) fn read_redeemer(r: &mut Reader<'_>) -> Result<Redeemer, SerializationError> {
    // Haskell `decodeRecordNamed "Redeemer" (const 4)`.
    let indef = r.read_record_header("redeemer", 4)?;
    let tag_u = r.read_uint()?;
    let tag = match tag_u {
        0 => RedeemerTag::Spend,
        1 => RedeemerTag::Mint,
        2 => RedeemerTag::Cert,
        3 => RedeemerTag::Reward,
        other => {
            return Err(SerializationError::CborDecode(format!(
                "redeemer tag: unknown {other}"
            )));
        }
    };
    // `AsIx` is a `Word32` (`decodeWord32`, range-checked).
    let index = crate::decode::helpers::read_word32(r)? as u32;
    let data = read_plutus_data(r)?;
    let ex_units = crate::decode::era_conway::read_ex_units(r)?;
    r.close_record(indef)?;
    Ok(Redeemer {
        tag,
        index,
        data,
        ex_units,
    })
}

/// Read a Plutus data value (recursive).
///
/// Plutus data encoding (CDDL):
/// ```text
/// plutus_data
///   = #6.121([* plutus_data])    ; Constr 0
///   / #6.122([* plutus_data])    ; Constr 1
///   ...
///   / #6.127([* plutus_data])    ; Constr 6
///   / #6.1280([* plutus_data])   ; Constr 7
///   ...
///   / #6.1400([* plutus_data])   ; Constr 127
///   / #6.102([int, [* plutus_data]]) ; other alternatives
///   / { * plutus_data => plutus_data } ; map
///   / [* plutus_data]            ; list
///   / big_int                    ; integer
///   / bounded_bytes              ; bytes (possibly indefinite-length)
/// ```
pub(crate) fn read_plutus_data(r: &mut Reader<'_>) -> Result<PlutusData, SerializationError> {
    read_plutus_data_tree(r)
}

/// Recover the original CBOR byte span of each element in a preserved
/// `plutus_data` witness array (`witness_set.raw_plutus_data_cbor`).
///
/// **Datum hashes are `blake2b256` over the *original* datum bytes** — Haskell
/// memoises the raw CBOR (`MemoBytes`/`Data`) and hashes that, never a
/// re-encoding. On-chain datums are frequently encoded in non-canonical forms
/// that a structural re-encoder cannot reproduce: the general `Constr` form
/// (CBOR tag 102) for small constructor indices, definite-length field arrays
/// where the canonical form is indefinite, non-minimal integers, etc. Decoding
/// such a datum to `PlutusData` and re-encoding yields a *different* hash, which
/// breaks the `MissingDatumWitness` / `ExtraDatumWitness` Phase-1 checks (the
/// recomputed hash matches neither the required input-datum hash nor the
/// allowed set). This helper re-splits the preserved raw array into the exact
/// per-element byte spans so the caller can hash each verbatim.
///
/// Returns `None` if `raw` does not parse as a `plutus_data` array (the caller
/// then falls back to canonical re-encoding, which is correct for datums the
/// node *constructs* itself — those have no original wire bytes). The spans are
/// returned in array order, 1:1 with the decoded `witness_set.plutus_data`.
pub fn plutus_data_element_spans(raw: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut r = Reader::new(raw);
    let mut spans: Vec<Vec<u8>> = Vec::new();
    // The witness `plutus_data` field is a plain array pre-Conway and a
    // tag-258 set in Conway; `read_set` consumes either form transparently.
    let result: Result<Vec<()>, SerializationError> = r.read_set(|r| {
        let start = r.position();
        read_plutus_data(r)?;
        spans.push(r.slice_from(start).to_vec());
        Ok(())
    });
    result.ok().map(|_| spans)
}

/// Container kinds of a [`PlutusData`] tree, shared with the Conway decoder.
pub(crate) enum PdKind {
    List,
    Map,
    Constr(u64),
}

/// Assemble a finished [`PlutusData`] container from its items (a map's arrive
/// flat, `k0, v0, k1, v1, ..`).
pub(crate) fn pd_finish(kind: PdKind, items: Vec<PlutusData>) -> PlutusData {
    match kind {
        PdKind::List => PlutusData::List(items),
        PdKind::Map => PlutusData::Map(into_pairs(items)),
        PdKind::Constr(c) => PlutusData::Constr(c, items),
    }
}

/// Read a `PlutusData` value, iteratively.
///
/// There is deliberately no nesting limit. Haskell's `decodeData` (plutus-core
/// `PlutusCore.Data`) and the ledger's `Serialise Data` wrapper recurse without a
/// depth counter; the only bounds are the 64-byte leaf limit and the transaction
/// size, so a valid datum or redeemer can nest about 16,000 levels. The recursion
/// lives on an explicit heap stack (`decode::tree`), not on the native stack, so a
/// fuzz-generated run of `0x9f` bytes (audit #544) costs memory proportional to its
/// length and cannot overflow.
fn read_plutus_data_tree(r: &mut Reader<'_>) -> Result<PlutusData, SerializationError> {
    read_tree(r, open_plutus_data, pd_finish)
}

/// Read one `PlutusData` head: a scalar leaf, or a container header whose items
/// the driver then reads.
fn open_plutus_data(r: &mut Reader<'_>) -> Result<Open<PlutusData, PdKind>, SerializationError> {
    let ty = r.peek_major()?;
    match ty {
        Type::Tag => {
            // #831 finding 2: `cborg`'s `peekTokenType` (which upstream
            // `cardano-ledger`'s `PlutusData` `Serialise` instance is
            // built on) maps ONLY the 1-byte inline tag header (`0xc2`
            // positive / `0xc3` negative) to `TypeInteger` -> the bignum
            // decode path. Any wider, non-minimal encoding of the same
            // tag value (e.g. `d8 02`, `d9 00 02`) is `TypeTag` ->
            // `decodeConstr`, which fails since 2/3 aren't valid
            // constructor tags. Peek the raw header byte BEFORE
            // consuming the tag so a wide-form 2/3 can be routed away
            // from the bignum arms and into the "unknown tag" rejection,
            // matching Haskell's acceptance boundary exactly.
            let is_inline_bignum_header = matches!(r.peek_byte(), Some(0xc2) | Some(0xc3));
            let tag_n = read_tag_value(r)?;
            match (is_inline_bignum_header, tag_n) {
                (true, 2) => {
                    // Positive bignum: tag was already consumed, just read bytes.
                    // CBOR 3.4.3 + Cardano `bounded_bytes`: the mantissa may
                    // be encoded as indefinite-length chunks. Use the
                    // chunked-aware reader (#673). The mantissa is a PlutusData
                    // ByteString leaf, so enforce the 64-byte-per-chunk bound
                    // (Note [The 64-byte limit], #28).
                    let bytes = r.read_bounded_plutus_bytes()?;
                    let val = BigInt::from_bytes_be(num_bigint::Sign::Plus, &bytes);
                    Ok(Open::Leaf(PlutusData::Integer(val)))
                }
                (true, 3) => {
                    // Negative bignum: mantissa is a PlutusData ByteString leaf — bounded (#28).
                    let bytes = r.read_bounded_plutus_bytes()?;
                    let n = BigInt::from_bytes_be(num_bigint::Sign::Plus, &bytes);
                    Ok(Open::Leaf(PlutusData::Integer(-BigInt::from(1) - n)))
                }
                (_, tag_n @ 121..=127) => {
                    // Constr alternative 0..6: tag = 121 + N
                    let fields = r.read_array_header()?;
                    Ok(Open::Branch(Frame::new(
                        PdKind::Constr(tag_n - 121),
                        false,
                        fields,
                        false,
                    )))
                }
                (_, tag_n @ 1280..=1400) => {
                    // Constr alternative 7..127: tag = 1280 + (N - 7)
                    let fields = r.read_array_header()?;
                    Ok(Open::Branch(Frame::new(
                        PdKind::Constr(tag_n - 1280 + 7),
                        false,
                        fields,
                        false,
                    )))
                }
                (_, 102) => {
                    // Alternative encoding: [constructor_index, [* plutus_data]]
                    //
                    // #831 finding 1: Haskell's `decodeConstrExtended` uses
                    // `decodeListLenOrIndef`, which accepts BOTH a
                    // definite-length array(2) and an indefinite-length
                    // array closed by an explicit break — it does not
                    // require definite-length here. Accept both forms,
                    // consuming the trailing break for the indefinite case.
                    let arr_len = r.read_array_header()?;
                    match arr_len {
                        Some(2) | None => {
                            let constructor = r.read_uint()?;
                            let fields = r.read_array_header()?;
                            Ok(Open::Branch(Frame::new(
                                PdKind::Constr(constructor),
                                false,
                                fields,
                                arr_len.is_none(),
                            )))
                        }
                        Some(n) => Err(SerializationError::CborDecode(format!(
                            "plutus_data constr(102): expected array(2), got Some({n})"
                        ))),
                    }
                }
                (_, other) => Err(SerializationError::CborDecode(format!(
                    "plutus_data: unknown tag {other}"
                ))),
            }
        }
        Type::Map | Type::MapIndef => {
            let n = r.read_map_header()?;
            Ok(Open::Branch(Frame::new(PdKind::Map, true, n, false)))
        }
        Type::Array | Type::ArrayIndef => {
            let n = r.read_array_header()?;
            Ok(Open::Branch(Frame::new(PdKind::List, false, n, false)))
        }
        Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
            let v = r.read_uint()?;
            Ok(Open::Leaf(PlutusData::Integer(BigInt::from(v))))
        }
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Int => {
            let v = r.read_int()?;
            Ok(Open::Leaf(PlutusData::Integer(BigInt::from(v))))
        }
        Type::Bytes | Type::BytesIndef => {
            // PlutusData ByteString leaf: enforce the plutus 64-byte-per-chunk
            // bound (Note [The 64-byte limit]). Definite > 64 => Err; each
            // indefinite chunk must be <= 64 (total unbounded). See #28.
            let bytes = r.read_bounded_plutus_bytes()?;
            Ok(Open::Leaf(PlutusData::Bytes(bytes)))
        }
        other => Err(SerializationError::CborDecode(format!(
            "plutus_data: unexpected type {other}"
        ))),
    }
}

/// Peek and consume a CBOR tag value (major type 6) without consuming the
/// tagged value that follows.
///
/// CBOR tag encoding:
/// - 0xc0..0xd7: tag value 0..23 inline in the first byte (major=6, info=val)
/// - 0xd8 NN: 1-byte tag (info=24, then 1 byte for value)
/// - 0xd9 NN NN: 2-byte tag (info=25, then 2 bytes BE)
/// - 0xda NN NN NN NN: 4-byte tag (info=26, then 4 bytes BE)
/// - 0xdb NN×8: 8-byte tag (info=27, then 8 bytes BE)
///
/// Advances the reader past the tag header only; the tagged value is left
/// for the caller to consume.
fn read_tag_value(r: &mut Reader<'_>) -> Result<u64, SerializationError> {
    r.read_tag()
}

// ============================================================================
// Auxiliary data decoder
// ============================================================================

/// Decode the auxiliary_data_set map: `{ tx_index => auxiliary_data }`.
///
/// Handles both definite- and indefinite-length CBOR maps. cn 11.0.1 emits
/// indefinite-length aux_data_set on preview / preprod for Babbage blocks
/// containing CIP-20 transaction messages (issue #673 — sibling of #615e
/// which fixed tx_bodies/tx_witness_sets/invalid_transactions but missed
/// the aux_data_set map). Using `read_map_header()?.unwrap_or(0)` silently
/// treated the indef variant as empty and left the `0xff` break byte for
/// the next decoder, which then failed with "expected array, got u8".
pub(crate) fn decode_alonzo_aux_data_map(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<BTreeMap<u32, AuxiliaryData>, SerializationError> {
    // `IntMap` (`decodeIntMap`): a repeated transaction index is refused from decoder version 9
    // and keeps the last entry below it, see `Reader::read_decode_map`.
    r.read_decode_map(crate::decode::helpers::read_aux_data_key, |r| {
        decode_alonzo_auxiliary_data(r, era)
    })
}

/// Highest PostAlonzo (tag-259) auxiliary-data key valid for `era`.
///
/// Issue #1014. Oracle-verified against `IntersectMBO/cardano-ledger` at
/// pinned commit `4849c13d6f70e5ab46add9af6e0ec5c537b61f69` (SHA confirmed
/// resolving via `gh api repos/IntersectMBO/cardano-ledger/commits/<sha>`),
/// `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/TxAuxData.hs`.
///
/// `DecCBOR (AlonzoTxAuxData era)` is the SAME instance reused verbatim
/// across Alonzo/Babbage/Conway/Dijkstra (`type TxAuxData BabbageEra =
/// AlonzoTxAuxData BabbageEra`, etc — no era-keyed branch in Haskell at all).
/// Both its decode paths (`decodeSparseKeyed` at PV>=12,
/// `SparseKeyed`/`auxDataField` below it) hard-reject a key with no case arm:
/// `decoderByKey _ -> Nothing` -> `decodeSparseKeyed`'s `Unknown field key`
/// `failMsg`; `auxDataField n = invalidField n` -> `invalidKey`. Neither has
/// an "ignore unknown key" fallback.
///
/// What makes the cap differ BY ERA despite the one shared instance is that
/// each of keys 2-5 individually calls `guardPlutus <lang>` before decoding
/// its script list (`libs/cardano-ledger-core/.../Plutus/Language.hs`): key 2
/// (`plutus_v1_script`) needs decoder PV>=5, key 3 (`plutus_v2_script`)
/// PV>=7, key 4 (`plutus_v3_script`) PV>=9, key 5 (`plutus_v4_script`,
/// Dijkstra-only) PV>=12 — and each era's real chain only ever carries PVs
/// inside its own fixed range, so the PV floor reproduces an effective
/// per-era cap. Independently confirmed against each era's own CDDL, which
/// caps `auxiliary_data_map` at exactly these keys: `alonzo.cddl` 0-2,
/// `babbage.cddl` 0-3, `conway.cddl` 0-4, `dijkstra.cddl` 0-5. Keys 0
/// (`metadata`) and 1 (`native_scripts`) carry no `guardPlutus` gate and are
/// valid in every era that reaches this branch.
///
/// `AuxiliaryData` has no `plutus_v4_scripts` field, so a Dijkstra key 5 (`guardPlutus
/// PlutusV4`, decoder PV >= 12) is decoded as a list of byte strings and dropped; the
/// aux-data hash covers `raw_cbor`, which keeps it. Below Dijkstra key 5 is rejected.
///
/// Byron/Shelley/Allegra/Mary cannot reach the tag-259 branch at all: their `TxAuxData`
/// has no `Tag` arm, so [`decode_alonzo_auxiliary_data`] rejects the tag before any key.
///
/// **Mechanism caveat**: this cap is a per-era CEILING; upstream's real
/// mechanism is "all of keys 0-5 always have a match arm, keys 2-5
/// individually PV-gated inside their own arm" — a shared decoder plus a
/// guard, not a per-era key SET. The two models agree for every key that
/// exists today because every gated key happens to be Plutus-version-shaped
/// and every era's floor lines up with the corresponding `guardPlutus`
/// threshold (see the table above). They are not the same model: if
/// upstream ever adds a NEW aux-data key that is NOT PV-gated (unlike every
/// key 0-5 today), a ceiling here would silently reject it while upstream
/// accepts — re-derive this function from the live `auxDataField`/
/// `decoderByKey` table rather than assuming a wider ceiling is correct.
fn max_aux_data_key(era: Era) -> u64 {
    match era {
        Era::Byron | Era::Shelley | Era::Allegra | Era::Mary => 1,
        Era::Alonzo => 2,
        Era::Babbage => 3,
        Era::Conway => 4,
        Era::Dijkstra => 5,
    }
}

/// The `Version` cardano-ledger decodes `era`'s blocks and transactions with
/// (`eraProtVerLow`). Aux-data grammar branches on it through `ifDecoderVersionAtLeast`:
/// the `RecD` / `decodeRecordNamed` split and indefinite Plutus bytes at 12, duplicate
/// metadata labels at 9, and `guardPlutus` (see [`max_aux_data_key`]).
fn aux_decoder_version(era: Era) -> u8 {
    crate::decode::reader::decoder_version_for_era(era)
}

/// `Map Word64 Metadatum` (`decCBOR`): a definite or indefinite map. From decoder version 9 a
/// repeated label is a decode failure (`decodeMapByKey` ->
/// `decodeMapLikeEnforceNoDuplicates`, `Decoder.hs:810-832`); below 9 the later entry wins
/// (`Map.fromList`).
fn read_aux_metadata_map(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<BTreeMap<u64, TransactionMetadatum>, SerializationError> {
    let enforce_unique = aux_decoder_version(era) >= 9;
    let mut result = BTreeMap::new();
    r.for_each_map_entry(|r| {
        let label = r.read_uint()?;
        let value = read_metadatum(r)?;
        if result.insert(label, value).is_some() && enforce_unique {
            return Err(SerializationError::CborDecode(format!(
                "{era:?} auxiliary_data metadata: duplicate label {label}"
            )));
        }
        Ok(())
    })?;
    Ok(result)
}

/// `decodeStrictSeq decCBOR :: [NativeScript]`: a definite or indefinite list whose
/// elements decode with the era's `Timelock` dialect.
fn read_aux_native_script_list(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<Vec<NativeScript>, SerializationError> {
    let mut scripts = Vec::new();
    r.for_each_array_item(|r| {
        scripts.push(read_aux_native_script(r, era)?);
        Ok(())
    })?;
    Ok(scripts)
}

/// `decCBOR :: [PlutusBinary]`: a list of byte strings. `PlutusBinary` decodes through
/// `decodeByteArray`, which accepts an indefinite byte string only from decoder version 12
/// (`Decoder.hs:1429-1448`).
fn read_aux_plutus_list(r: &mut Reader<'_>, era: Era) -> Result<Vec<Vec<u8>>, SerializationError> {
    let indefinite_bytes = aux_decoder_version(era) >= 12;
    let mut scripts = Vec::new();
    r.for_each_array_item(|r| {
        if !indefinite_bytes && r.peek_major()? != Type::Bytes {
            return Err(SerializationError::CborDecode(format!(
                "{era:?} auxiliary_data: plutus script must be a definite byte string"
            )));
        }
        scripts.push(r.read_bytes_owned()?);
        Ok(())
    })?;
    Ok(scripts)
}

/// Close the two-element `[metadata, scripts]` record: `matchSize` for a definite array, the
/// break for an indefinite one (`decodeListLikeT`, `Decoder.hs:700-720`).
fn close_aux_array(r: &mut Reader<'_>, len: Option<u64>) -> Result<(), SerializationError> {
    match len {
        Some(2) => Ok(()),
        Some(n) => Err(SerializationError::CborDecode(format!(
            "auxiliary_data: expected array(2), got array({n})"
        ))),
        None => r.expect_break(),
    }
}

/// Decode an auxiliary data value with exactly the grammar cardano-ledger
/// (f649f9751074d2ab3de033fc3912f29c9862c1f5) applies to `era`'s `TxAuxData`.
///
/// The single auxiliary-data decoder, shared by every era (#984).
///
/// | era                 | bare map | `[metadata, scripts]`  | `#6.259 {..}` | anything else |
/// |---------------------|----------|------------------------|---------------|---------------|
/// | Shelley             | yes      | no                     | no            | no            |
/// | Allegra, Mary       | yes      | definite 2 only        | no            | no            |
/// | Alonzo - Conway     | yes      | definite 2 only        | yes           | no            |
/// | Dijkstra (PV >= 12) | yes      | definite or indefinite | yes           | no            |
///
/// - Shelley (`Shelley/TxAuxData.hs:63-68`) derives `DecCBOR` from `Map Word64 Metadatum`.
/// - Allegra and Mary (`Allegra/TxAuxData.hs:189-210`) dispatch on `peekTokenType`: any map
///   token is the bare form, any list token is `RecD`, everything else fails.
/// - Alonzo and later (`Alonzo/TxAuxData.hs:217-261`, `:302-313`) add `TypeTag` (tag 259
///   through `SparseKeyed` / `decodeSparseKeyed`); Babbage, Conway and Dijkstra use
///   `AlonzoTxAuxData` unchanged (`Babbage/TxAuxData.hs:24`, `Conway/TxAuxData.hs:24`,
///   `Dijkstra/TxAuxData.hs:24`).
/// - `RecD` below decoder version 12 is `decodeRecordNamed "RecD" (const 2) (pure ..)`: its body
///   reads nothing, so the length check (definite) or the break (indefinite) happens right
///   after the header and the fields follow. `9f 82 ..` therefore fails with "Excess terms
///   in array", while `9f ff <map> <list>` is accepted. From version 12 the record is
///   `decodeRecordNamed "AlonzoTxAuxDataRaw" (const 2)` around the field reads, so an
///   indefinite two-element array is accepted.
/// - Inside tag 259 the keys are 0 metadata, 1 native scripts, 2/3/4/5 Plutus V1/V2/V3/V4
///   (each behind `guardPlutus`, see [`max_aux_data_key`]). An unknown or repeated key fails,
///   and the tag number must be exactly 259.
///
/// `raw_cbor` is the span the decoder consumed, which is the span the aux-data hash covers.
/// For every ordinary value that is exactly one CBOR item; the one exception is the
/// `9f ff <map> <list>` oddity above, where Haskell consumes the bytes of all four items.
/// A whole BLOCK carrying `9f ff a0 80` aux data decodes too: `decode_block_envelope` no longer
/// measures the inner block structurally (which took `9f ff` for a complete item and truncated
/// the block), and the body-hash component spans fall back to the typed decoders when a
/// structural walk meets an empty indefinite array.
///
/// **Unknown/out-of-era tag-259 keys are HARD-REJECTED** (issue #1014), see
/// [`max_aux_data_key`] for the full oracle citation.
pub(crate) fn decode_alonzo_auxiliary_data(
    r: &mut Reader<'_>,
    era: Era,
) -> Result<AuxiliaryData, SerializationError> {
    let raw_start = r.position();

    let mut metadata = BTreeMap::new();
    let mut native_scripts: Vec<NativeScript> = Vec::new();
    let mut plutus_v1_scripts: Vec<Vec<u8>> = Vec::new();
    let mut plutus_v2_scripts: Vec<Vec<u8>> = Vec::new();
    let mut plutus_v3_scripts: Vec<Vec<u8>> = Vec::new();

    let has_array_form = !matches!(era, Era::Byron | Era::Shelley);
    let has_tag_form = !matches!(era, Era::Byron | Era::Shelley | Era::Allegra | Era::Mary);

    match r.peek_major()? {
        // Bare metadata map. Haskell `encodeMap` emits an INDEFINITE map for > 23 labels
        // (#932), so both forms are accepted.
        Type::Map | Type::MapIndef => {
            metadata = read_aux_metadata_map(r, era)?;
        }
        // `[metadata, native_scripts]`.
        Type::Array | Type::ArrayIndef if has_array_form => {
            let len = r.read_array_header()?;
            if era == Era::Dijkstra {
                metadata = read_aux_metadata_map(r, era)?;
                native_scripts = read_aux_native_script_list(r, era)?;
                close_aux_array(r, len)?;
            } else {
                close_aux_array(r, len)?;
                metadata = read_aux_metadata_map(r, era)?;
                native_scripts = read_aux_native_script_list(r, era)?;
            }
        }
        // PostAlonzo: `#6.259 { 0 => metadata, 1 => [native_scripts], 2.. => [plutus] }`.
        Type::Tag if has_tag_form => {
            r.expect_tag(259)?;
            let max_key = max_aux_data_key(era);
            // `for_each_field_entry` handles both definite and indefinite maps (sibling of
            // #673) and rejects a repeated key (`applyField` / `decodeSparseKeyed`).
            r.for_each_field_entry(|r, k| {
                match k {
                    0 => metadata = read_aux_metadata_map(r, era)?,
                    1 => native_scripts.extend(read_aux_native_script_list(r, era)?),
                    // Plutus script vectors, each gated on `max_key` (issue #1014 - the
                    // `guardPlutus`-derived per-era floor: key 2 needs Alonzo+, key 3
                    // Babbage+, key 4 Conway+, key 5 Dijkstra).
                    2 if max_key >= 2 => plutus_v1_scripts = read_aux_plutus_list(r, era)?,
                    3 if max_key >= 3 => plutus_v2_scripts = read_aux_plutus_list(r, era)?,
                    4 if max_key >= 4 => plutus_v3_scripts = read_aux_plutus_list(r, era)?,
                    // `plutus_v4_script`: `AuxiliaryData` has no field for it, so the list is
                    // validated and dropped. The aux-data hash covers `raw_cbor`.
                    5 if max_key >= 5 => {
                        read_aux_plutus_list(r, era)?;
                    }
                    // Unknown/out-of-era key: HARD REJECT (#1014), per upstream
                    // `decoderByKey` / `auxDataField` / `invalidField`.
                    _ => {
                        return Err(SerializationError::CborDecode(format!(
                            "{era:?} auxiliary_data (tag 259): unknown/invalid key {k}"
                        )));
                    }
                }
                Ok(())
            })?;
        }
        other => {
            return Err(SerializationError::CborDecode(format!(
                "{era:?} auxiliary_data: expected a metadata map{}, got {other}",
                match (has_array_form, has_tag_form) {
                    (false, _) => "",
                    (true, false) => " or a [metadata, scripts] array",
                    (true, true) => ", a [metadata, scripts] array or tag 259",
                }
            )));
        }
    }

    let raw_bytes = r.slice_from(raw_start).to_vec();
    Ok(AuxiliaryData {
        metadata,
        native_scripts,
        plutus_v1_scripts,
        plutus_v2_scripts,
        plutus_v3_scripts,
        raw_cbor: Some(raw_bytes),
    })
}

// ============================================================================
// Standalone tx decoder (Allegra / Mary / Alonzo era family)
// ============================================================================

/// Decode a standalone Alonzo-family transaction from raw CBOR bytes.
///
/// Covers Allegra (era_id=2), Mary (era_id=3), and Alonzo (era_id=4).
/// Alonzo's standalone tx format is `[body_map, witness_set_map, ?is_valid_bool, aux_data]`
/// (the flag may be omitted); Allegra and Mary are `ShelleyTx`, exactly
/// `[body_map, witness_set_map, aux_data]`.
///
/// The `era` argument is stamped onto the returned [`Transaction`] and controls
/// which body fields are decoded (Allegra adds validity_start, Mary adds mint,
/// Alonzo adds script_data_hash/collateral/required_signers).
///
/// The transaction hash is `blake2b_256(raw_body_cbor)`.
pub(crate) fn decode_alonzo_family_tx_standalone(
    cbor: &[u8],
    era: Era,
) -> Result<Transaction, SerializationError> {
    let mut r = Reader::for_era(cbor, era);

    // Allegra and Mary decode a `ShelleyTx` (`RecD`: `array(3)` or `9f ff <body> <wits> <aux>`);
    // Alonzo decodes an `AlonzoTx` (`decodeRecordNamed "AlonzoTx" fst`: definite 3 or 4,
    // or indefinite with the break after the last field, the `isValid` flag optional).
    let pre_alonzo = matches!(era, Era::Allegra | Era::Mary);
    let alonzo_tx_len = if pre_alonzo {
        crate::decode::era_shelley::open_pre_alonzo_tx_envelope(&mut r, "tx")?;
        None
    } else {
        let len = r.read_array_header()?;
        if !matches!(len, Some(3) | Some(4) | None) {
            return Err(SerializationError::CborDecode(format!(
                "{era:?} tx: expected array(3) or array(4), got {len:?}"
            )));
        }
        Some(len)
    };

    // 1. Body — capture raw bytes for hash computation
    let body_raw = KeepRaw::parse_with(&mut r, |r| decode_alonzo_tx_body(r, era))?;
    let raw_body_cbor = body_raw.raw.to_vec();
    let tx_hash = blake2b_256(&raw_body_cbor);
    let body = body_raw.value;

    // 2. Witness set
    let ws_raw = KeepRaw::parse_with(&mut r, |r| decode_alonzo_witness_set(r, era))?;
    let raw_witness_cbor = ws_raw.raw.to_vec();
    let witness_set = ws_raw.value;

    // 3. is_valid bool. Alonzo peeks the token type (a bool is the flag, anything else means
    // it was omitted). Allegra and Mary have no flag at all (`ShelleyTx`).
    let mut flag_supplied = false;
    let is_valid = if !pre_alonzo && r.peek_major()? == Type::Bool {
        flag_supplied = true;
        r.read_bool()?
    } else {
        true
    };

    // 4. Auxiliary data (null or a value)
    let auxiliary_data = {
        let ty = r.peek_major()?;
        if ty == Type::Null {
            r.read_null()?;
            None
        } else {
            Some(decode_alonzo_auxiliary_data(&mut r, era)?)
        }
    };
    if let Some(len) = alonzo_tx_len {
        r.close_sum_record(len, if flag_supplied { 4 } else { 3 })?;
    }
    // A standalone transaction is a GenTx payload: Haskell decodes it with
    // `unwrapCBORinCBOR` (Shelley `FromCBOR (GenTx ...)`), which refuses leftover bytes.
    r.expect_full("transaction")?;

    Ok(Transaction {
        hash: tx_hash,
        era,
        body,
        witness_set,
        is_valid,
        auxiliary_data,
        raw_cbor: Some(cbor.to_vec()),
        raw_body_cbor: Some(raw_body_cbor),
        raw_witness_cbor: Some(raw_witness_cbor),
    })
}

/// Decode a single Alonzo-family (Allegra / Mary / Alonzo) `transaction_output`
/// CBOR value.
///
/// Alonzo outputs are always the legacy array form: `[address, value]` or
/// `[address, value, datum_hash]`. The `era` is forwarded to
/// [`read_alonzo_tx_output`] for diagnostic context.
///
/// Used by [`crate::decode::decode_transaction_output`] (Allegra/Mary/Alonzo
/// dispatch) and by `dugite-uplc`'s phase-2 evaluator to decode resolved-UTxO
/// CBOR pairs.
pub(crate) fn decode_alonzo_tx_output_standalone(
    cbor: &[u8],
    era: Era,
) -> Result<TransactionOutput, SerializationError> {
    // Re-decoding an output the ledger already holds: lenient addresses, whatever era it
    // was created in.
    let mut r = Reader::new(cbor).with_lenient_addresses();
    let raw = KeepRaw::parse_with(&mut r, |r| read_alonzo_tx_output(r, era))?;
    let mut output = raw.value;
    output.raw_cbor = Some(raw.raw.to_vec());
    Ok(output)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::era_conway::read_ex_units;
    use dugite_primitives::era::Era;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// CBOR for `[coin, {policy(28×fill) -> {"" -> amount}}]`.
    fn value_one_asset_cbor(coin: u8, fill: u8, amount: u8) -> Vec<u8> {
        let mut v = vec![0x82, coin, 0xa1, 0x58, 0x1c];
        v.extend([fill; 28]);
        v.extend([0xa1, 0x40, amount]);
        v
    }

    /// #730: Haskell `decodeMultiAsset` at decoder version < 9 PRUNES
    /// zero-quantity assets (`pruneZeroMultiAsset`) and drops policies whose
    /// asset map becomes empty. A value whose only asset is zero collapses to
    /// an ada-only Value (the ledger / Plutus ScriptContext never see the
    /// zero entry).
    #[test]
    fn pre_conway_value_zero_quantity_asset_pruned() {
        let bytes = value_one_asset_cbor(0x0a, 0x11, 0x00);
        let mut r = Reader::new(&bytes);
        let v = read_value(&mut r).expect("zero amount accepted pre-Conway");
        assert_eq!(v.coin.0, 10);
        assert!(
            v.multi_asset.is_empty(),
            "zero-quantity asset must be pruned: {:?}",
            v.multi_asset
        );
    }

    /// Mixed case: only the zero entry is pruned; non-zero assets survive.
    #[test]
    fn pre_conway_value_partial_zero_prune() {
        // [10, {policy(0x11) -> {"" -> 0}, policy(0x22) -> {"" -> 5}}]
        let mut bytes = vec![0x82, 0x0a, 0xa2, 0x58, 0x1c];
        bytes.extend([0x11; 28]);
        bytes.extend([0xa1, 0x40, 0x00, 0x58, 0x1c]);
        bytes.extend([0x22; 28]);
        bytes.extend([0xa1, 0x40, 0x05]);
        let mut r = Reader::new(&bytes);
        let v = read_value(&mut r).expect("decode");
        assert_eq!(v.multi_asset.len(), 1);
        let (policy, assets) = v.multi_asset.iter().next().unwrap();
        assert_eq!(policy.as_bytes(), &[0x22; 28]);
        assert_eq!(assets.values().copied().collect::<Vec<u64>>(), vec![5]);
    }

    /// A wire-empty inner asset map is dropped pre-Conway (`filterMultiAsset`
    /// guards `not (null newAssetMap)` over the as-decoded map).
    #[test]
    fn pre_conway_value_empty_asset_map_dropped() {
        // [10, {policy(0x11) -> {}}]
        let mut bytes = vec![0x82, 0x0a, 0xa1, 0x58, 0x1c];
        bytes.extend([0x11; 28]);
        bytes.push(0xa0);
        let mut r = Reader::new(&bytes);
        let v = read_value(&mut r).expect("decode");
        assert!(v.multi_asset.is_empty());
    }

    /// The mint field shares Haskell's `decodeMultiAsset`: zero quantities are
    /// pruned pre-Conway.
    #[test]
    fn pre_conway_mint_zero_quantity_pruned() {
        // {policy(0x11) -> {"" -> 0}}
        let mut bytes = vec![0xa1, 0x58, 0x1c];
        bytes.extend([0x11; 28]);
        bytes.extend([0xa1, 0x40, 0x00]);
        let mut r = Reader::new(&bytes);
        let mint = read_mint_map(&mut r).expect("decode");
        assert!(mint.is_empty(), "zero mint quantity must be pruned");
    }

    /// `plutus_data_element_spans` must return each datum's *original* bytes
    /// verbatim, so the hash matches Haskell's `MemoBytes` hash even when the
    /// datum is encoded non-canonically.
    ///
    /// Vector: mainnet datum `5ff23baed5…` (Koios `datum_info`), encoded with
    /// the **general `Constr` form** (CBOR tag 102, `d866`) and a definite
    /// 6-field array `86` for constructor index 0 — a form the canonical Plutus
    /// encoder (tag 121, indefinite) would never produce. A definite outer
    /// array of one element wraps it (`0x81`).
    #[test]
    fn test_plutus_data_element_spans_preserves_noncanonical_bytes() {
        let datum = "d866820086581ca3250750af6227b5a7dc689de94c83728a9d1d4029cc232d4a46f81e1a041cdb40581c023cec350597bdf2a2b6945e62e0111d9808caf7a9353a2ab91e8beb50534f434945545932354c4d4239323332581c63a3bc3807c6a51f85570ad9a82ed46bdb96feeabae6c4aa0526d4ed181e";
        let datum_bytes = hex(datum);
        let mut array = vec![0x81u8]; // array(1)
        array.extend_from_slice(&datum_bytes);

        let spans = plutus_data_element_spans(&array).expect("spans");
        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans[0], datum_bytes,
            "span must be the verbatim datum bytes"
        );

        let h = dugite_primitives::hash::blake2b_256(&spans[0]).to_hex();
        assert_eq!(
            h, "5ff23baed51ec22e9342ace92e6dd9976be5ded109575f58a8a2419f064818d0",
            "hash of the original bytes must equal the on-chain datum hash"
        );
    }

    /// Indefinite-array form and multiple elements split correctly.
    #[test]
    fn test_plutus_data_element_spans_indefinite_multi() {
        // 9f 182a 43aabbcc ff  — indefinite array of [ I(42), B(aabbcc) ]
        let raw = hex("9f182a43aabbccff");
        let spans = plutus_data_element_spans(&raw).expect("spans");
        assert_eq!(spans, vec![hex("182a"), hex("43aabbcc")]);
    }

    /// Pre-Conway leniency guard (backlog #31-C over-strictness inverse).
    ///
    /// Alonzo/Babbage are protocol-version < 9, so their `set` fields must stay
    /// LENIENT: `cardano-ledger-binary`'s `decodeSet` only enforces
    /// no-duplicates at PV9+; pre-PV9 it silently dedups via `Set.fromList`.
    /// `read_pool_params` here decodes `pool_owners` via the lenient
    /// [`Reader::read_set`], which must accept a duplicate `addr_keyhash`
    /// without error. This pins that leniency so the Conway-only switch to
    /// `read_set_strict` cannot accidentally tighten pre-Conway decoders.
    #[test]
    fn alonzo_pool_owners_set_accepts_duplicate_lenient() {
        // tag(258) [h28, h28] — the SAME 28-byte key twice.
        let key = [0x11u8; 28];
        let mut data = vec![0xd9, 0x01, 0x02]; // tag 258
        data.extend(vec![0x82]); // array(2)
        data.extend(cbor_bytes(&key));
        data.extend(cbor_bytes(&key));

        let mut r = Reader::new(&data);
        // This is exactly the call Alonzo `read_pool_params` makes for
        // `pool_owners`. It must NOT reject the duplicate at PV < 9.
        let owners: Vec<Hash28> = r
            .read_set(read_hash28_cert)
            .expect("pre-Conway set must accept duplicate elements (lenient)");
        // The lenient reader keeps both physical elements (no dedup, no fail).
        assert_eq!(owners.len(), 2);
        assert_eq!(owners[0], owners[1]);
    }

    // ── SparseKeyed duplicate field-key rejection (backlog #31-D) ──────────────

    /// tag(259) aux-data field map rejects a duplicate field key.
    ///
    /// `decodeSparseKeyed` tracks the seen field keys (`Set Word`) and
    /// hard-fails the second occurrence; this rejection is un-gated.
    #[test]
    fn alonzo_tag259_aux_duplicate_field_key_rejected() {
        // tag(259) { 0: {}, 0: {} } — field key 0 (metadata) twice.
        let mut data = vec![0xd9, 0x01, 0x03]; // tag 259
        data.extend(vec![0xa2]); // map(2)
        data.extend(cbor_uint(0));
        data.extend(cbor_map0()); // empty metadata map
        data.extend(cbor_uint(0));
        data.extend(cbor_map0());

        let mut r = Reader::new(&data);
        let result = decode_alonzo_auxiliary_data(&mut r, Era::Alonzo);
        assert!(
            matches!(result, Err(SerializationError::CborDecode(_))),
            "duplicate tag-259 aux field key must be rejected, got {result:?}"
        );
    }

    #[test]
    fn alonzo_tag259_aux_unique_field_keys_ok() {
        // tag(259) { 0: { 5 => 7 } } — sanity the strict path still decodes.
        let mut metadata_map = vec![0xa1]; // map(1)
        metadata_map.extend(cbor_uint(5));
        metadata_map.extend(cbor_uint(7));

        let mut data = vec![0xd9, 0x01, 0x03]; // tag 259
        data.extend(vec![0xa1]); // map(1)
        data.extend(cbor_uint(0));
        data.extend(&metadata_map);

        let mut r = Reader::new(&data);
        let aux = decode_alonzo_auxiliary_data(&mut r, Era::Alonzo)
            .expect("unique aux field keys decode");
        assert_eq!(aux.metadata.len(), 1);
    }

    // ── Issue #1014: PostAlonzo aux-data unknown/out-of-era keys ───────────

    /// Build `tag(259) { <entries> }` from already-CBOR-encoded (key, value)
    /// pairs — at most 23 entries (definite map header fits in one byte).
    fn tag259_aux(entries: &[(u64, Vec<u8>)]) -> Vec<u8> {
        assert!(entries.len() <= 23);
        let mut data = vec![0xd9, 0x01, 0x03]; // tag 259
        data.push(0xa0 | entries.len() as u8);
        for (k, v) in entries {
            data.extend(cbor_uint(*k));
            data.extend(v.clone());
        }
        data
    }

    /// Issue #1014: the shared PostAlonzo (tag 259) aux-data decoder used to
    /// silently SKIP any key it didn't recognise (`_ => { r.skip()?; }`),
    /// including key 5+ under a LIVE CONWAY network today — the same defect
    /// class #1013 fixed for `ProtocolParamUpdate`, but this one was
    /// reachable on mainnet, not just an unreleased era. Oracle-verified
    /// against `IntersectMBO/cardano-ledger@4849c13d6f70e5ab46add9af6e0ec5c537b61f69`:
    /// `DecCBOR (AlonzoTxAuxData era)` hard-rejects any key with no case arm
    /// in EITHER decode branch (`decoderByKey _ -> Nothing` /
    /// `auxDataField n = invalidField n`) — see `max_aux_data_key`'s doc
    /// comment for the full citation.
    #[test]
    fn conway_aux_data_key_5_unknown_hard_rejected() {
        let data = tag259_aux(&[(5, cbor_arr(&[]))]);
        let mut r = Reader::new(&data);
        let result = decode_alonzo_auxiliary_data(&mut r, Era::Conway);
        assert!(
            matches!(result, Err(SerializationError::CborDecode(_))),
            "key 5 (plutus_v4_script, Dijkstra-only) must be rejected under \
             Era::Conway, got {result:?}"
        );
    }

    /// Issue #1014: every key genuinely valid under Conway (0-4) must still
    /// decode AND populate the right field — the guard against converting
    /// the #1013-shaped silent-accept into a false reject (worse than the
    /// original bug), and against a routing mistake that decodes but drops
    /// the bytes into the wrong vec.
    #[test]
    fn conway_aux_data_keys_0_through_4_all_decode_and_populate() {
        let metadata_entry = {
            let mut m = vec![0xa1]; // map(1)
            m.extend(cbor_uint(7));
            m.extend(cbor_uint(42));
            m
        };
        let data = tag259_aux(&[
            (0, metadata_entry),
            (1, cbor_arr(&[])), // native_scripts: empty (shape covered elsewhere)
            (2, cbor_arr(&[&cbor_bytes(&[0xaa])])),
            (3, cbor_arr(&[&cbor_bytes(&[0xbb])])),
            (4, cbor_arr(&[&cbor_bytes(&[0xcc])])),
        ]);
        let mut r = Reader::new(&data);
        let aux = decode_alonzo_auxiliary_data(&mut r, Era::Conway)
            .expect("keys 0-4 must all decode under Era::Conway");
        assert_eq!(aux.metadata.get(&7), Some(&TransactionMetadatum::Int(42)));
        assert_eq!(aux.native_scripts.len(), 0);
        assert_eq!(aux.plutus_v1_scripts, vec![vec![0xaa]]);
        assert_eq!(aux.plutus_v2_scripts, vec![vec![0xbb]]);
        assert_eq!(aux.plutus_v3_scripts, vec![vec![0xcc]]);
    }

    /// Issue #1014: keys 0 (`metadata`) and 1 (`native_scripts`) carry no
    /// `guardPlutus` gate upstream and decode in every era that has the tag-259 arm
    /// (`Alonzo/TxAuxData.hs:302-313`). Shelley, Allegra and Mary have no `TypeTag` arm at all
    /// (`Shelley/TxAuxData.hs:63-68`, `Allegra/TxAuxData.hs:189-197`), so the whole value is
    /// refused there (#1169).
    #[test]
    fn aux_data_keys_0_and_1_valid_where_tag_259_exists() {
        let data = tag259_aux(&[(0, cbor_map0()), (1, cbor_arr(&[]))]);
        for era in [Era::Alonzo, Era::Babbage, Era::Conway, Era::Dijkstra] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                result.is_ok(),
                "keys 0/1 must decode under {era:?}, got {result:?}"
            );
        }
        for era in [Era::Shelley, Era::Allegra, Era::Mary] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                result.is_err(),
                "tag 259 must be refused under {era:?}, got {result:?}"
            );
        }
    }

    /// Issue #1014: key 2 (`plutus_v1_script`) needs `guardPlutus PlutusV1`
    /// (decoder PV>=5) upstream, satisfied starting Alonzo. Shelley/
    /// Allegra/Mary (PV 2-4) never reach it.
    #[test]
    fn aux_data_key_2_rejected_pre_alonzo_accepted_alonzo_plus() {
        let data = tag259_aux(&[(2, cbor_arr(&[]))]);

        for era in [Era::Shelley, Era::Allegra, Era::Mary] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                matches!(result, Err(SerializationError::CborDecode(_))),
                "key 2 (plutus_v1_script) must be rejected under {era:?} \
                 (pre-Alonzo), got {result:?}"
            );
        }
        for era in [Era::Alonzo, Era::Babbage, Era::Conway, Era::Dijkstra] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                result.is_ok(),
                "key 2 must decode under {era:?} (Alonzo+), got {result:?}"
            );
        }
    }

    /// Issue #1014: key 3 (`plutus_v2_script`) needs `guardPlutus PlutusV2`
    /// (decoder PV>=7) upstream, satisfied starting Babbage.
    #[test]
    fn aux_data_key_3_rejected_pre_babbage_accepted_babbage_plus() {
        let data = tag259_aux(&[(3, cbor_arr(&[]))]);

        for era in [Era::Shelley, Era::Allegra, Era::Mary, Era::Alonzo] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                matches!(result, Err(SerializationError::CborDecode(_))),
                "key 3 (plutus_v2_script) must be rejected under {era:?} \
                 (pre-Babbage), got {result:?}"
            );
        }
        for era in [Era::Babbage, Era::Conway, Era::Dijkstra] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                result.is_ok(),
                "key 3 must decode under {era:?} (Babbage+), got {result:?}"
            );
        }
    }

    /// Issue #1014: key 4 (`plutus_v3_script`) needs `guardPlutus PlutusV3`
    /// (decoder PV>=9) upstream, satisfied starting Conway. This is the
    /// headline live-network case: a Babbage-era tx (PV7-8) claiming a
    /// PlutusV3 aux-data script list must be rejected, not silently skipped.
    #[test]
    fn aux_data_key_4_rejected_pre_conway_accepted_conway_plus() {
        let data = tag259_aux(&[(4, cbor_arr(&[]))]);

        for era in [
            Era::Shelley,
            Era::Allegra,
            Era::Mary,
            Era::Alonzo,
            Era::Babbage,
        ] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                matches!(result, Err(SerializationError::CborDecode(_))),
                "key 4 (plutus_v3_script) must be rejected under {era:?} \
                 (pre-Conway), got {result:?}"
            );
        }
        for era in [Era::Conway, Era::Dijkstra] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                result.is_ok(),
                "key 4 must decode under {era:?} (Conway+), got {result:?}"
            );
        }
    }

    /// Issue #1014: key 5 (`plutus_v4_script`) is genuinely valid upstream
    /// from Dijkstra onward (`dijkstra.cddl` caps `auxiliary_data_map` at
    /// 0-5, `guardPlutus PlutusV4` needs decoder PV>=12), but
    /// `AuxiliaryData` has no `plutus_v4_scripts` field to decode it into.
    /// Key 5 (`plutus_v4_script`) is behind `guardPlutus PlutusV4`, decoder PV >= 12: only
    /// Dijkstra accepts it (`Alonzo/TxAuxData.hs:299`, `Plutus/Language.hs:645`). Every earlier
    /// era rejects it. `AuxiliaryData` has no V4 field, so the list is validated and dropped.
    #[test]
    fn aux_data_key_5_accepted_only_by_dijkstra() {
        let data = tag259_aux(&[(5, cbor_arr(&[&cbor_bytes(&[0xdd])]))]);
        for era in [
            Era::Shelley,
            Era::Allegra,
            Era::Mary,
            Era::Alonzo,
            Era::Babbage,
            Era::Conway,
        ] {
            let mut r = Reader::new(&data);
            let result = decode_alonzo_auxiliary_data(&mut r, era);
            assert!(
                matches!(result, Err(SerializationError::CborDecode(_))),
                "key 5 must be rejected under {era:?}, got {result:?}"
            );
        }
        let mut r = Reader::new(&data);
        let aux = decode_alonzo_auxiliary_data(&mut r, Era::Dijkstra)
            .expect("key 5 decodes under Dijkstra");
        assert_eq!(aux.raw_cbor.as_deref(), Some(&data[..]));
    }

    /// Metadata LABEL maps are `Map Word64 Metadatum` (`decodeMap`): below decoder version 9 a
    /// repeated label keeps the LAST value (`Map.fromList`), from version 9 it is refused
    /// (`Decoder.hs` L800-820). This pins the version below 9 (Shelley..Babbage).
    #[test]
    fn alonzo_metadata_label_map_last_wins_below_decoder_version_9() {
        // map(2) { 5 => 7, 5 => 9 } — the SAME label twice.
        let mut data = vec![0xa2]; // map(2)
        data.extend(cbor_uint(5));
        data.extend(cbor_uint(7));
        data.extend(cbor_uint(5));
        data.extend(cbor_uint(9));

        let mut r = Reader::new(&data).with_decoder_version(8);
        let md = crate::decode::helpers::read_metadata_map(&mut r)
            .expect("a repeated label decodes below decoder version 9 (last wins)");
        assert_eq!(md.get(&5), Some(&TransactionMetadatum::Int(9i128)));

        // From decoder version 9 (the default `Reader::new`, Conway) the same bytes are refused.
        let mut r = Reader::new(&data);
        assert!(crate::decode::helpers::read_metadata_map(&mut r).is_err());
    }

    // -----------------------------------------------------------------------
    // CBOR encoding helpers
    // -----------------------------------------------------------------------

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

    fn cbor_arr(items: &[&[u8]]) -> Vec<u8> {
        assert!(items.len() <= 23);
        let mut v = vec![0x80 | items.len() as u8];
        for item in items {
            v.extend_from_slice(item);
        }
        v
    }

    fn cbor_map0() -> Vec<u8> {
        vec![0xa0]
    }

    #[allow(dead_code)]
    fn cbor_null() -> Vec<u8> {
        vec![0xf6]
    }

    /// Build a minimal Alonzo block CBOR (inner, after envelope stripping).
    fn make_alonzo_block(n_txs: usize) -> Vec<u8> {
        // VRF cert = array(2)[output(64), proof(80)]
        let vrf_output = cbor_bytes(&[0u8; 64]);
        let vrf_proof = cbor_bytes(&[0u8; 80]);
        let vrf_cert = cbor_arr(&[&vrf_output, &vrf_proof]);

        // Header body: 15 fields (same as Shelley)
        let mut hb = vec![0x8f]; // array(15)
        hb.extend(cbor_uint(42)); // block_number
        hb.extend(cbor_uint(654321)); // slot
        hb.extend(cbor_bytes(&[0xba; 32])); // prev_hash
        hb.extend(cbor_bytes(&[0x01; 32])); // issuer_vkey
        hb.extend(cbor_bytes(&[0x02; 32])); // vrf_vkey
        hb.extend(&vrf_cert); // nonce_vrf_cert
        hb.extend(&vrf_cert); // leader_vrf_cert
        hb.extend(cbor_uint(0)); // body_size
        hb.extend(cbor_bytes(&[0x00; 32])); // body_hash
        hb.extend(cbor_bytes(&[0x03; 32])); // op_hot_vkey
        hb.extend(cbor_uint(0)); // op_seq
        hb.extend(cbor_uint(0)); // op_kes
        hb.extend(cbor_bytes(&[0x04; 64])); // op_sigma
        hb.extend(cbor_uint(5)); // proto_major
        hb.extend(cbor_uint(0)); // proto_minor

        let kes_sig = cbor_bytes(&[0x05; 448]);
        let mut header = vec![0x82]; // array(2)[header_body, kes_sig]
        header.extend(&hb);
        header.extend(&kes_sig);

        // tx_bodies = array(n_txs) of minimal bodies
        let mut tx_bodies_v = Vec::new();
        let mut tx_witnesses_v = Vec::new();
        if n_txs <= 23 {
            tx_bodies_v.push(0x80 | n_txs as u8);
            tx_witnesses_v.push(0x80 | n_txs as u8);
        }
        for _ in 0..n_txs {
            // {0: [], 1: [], 2: 1000000}
            let mut tb = vec![0xa3];
            tb.extend(cbor_uint(0));
            tb.push(0x80); // empty inputs
            tb.extend(cbor_uint(1));
            tb.push(0x80); // empty outputs
            tb.extend(cbor_uint(2));
            tb.extend(cbor_uint(1_000_000));
            tx_bodies_v.extend(&tb);
            tx_witnesses_v.push(0xa0); // empty witness set
        }

        // aux_data_set = {}
        let aux_data = cbor_map0();

        // invalid_transactions = []
        let invalid_txs = vec![0x80]; // array(0)

        // block = array(5)[header, tx_bodies, tx_witnesses, aux_data, invalid_txs]
        let mut block = vec![0x85]; // array(5)
        block.extend(&header);
        block.extend(&tx_bodies_v);
        block.extend(&tx_witnesses_v);
        block.extend(&aux_data);
        block.extend(&invalid_txs);
        block
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[test]
    fn alonzo_empty_block_decodes() {
        let cbor = make_alonzo_block(0);
        let block = decode_alonzo_block(&cbor).unwrap();
        assert_eq!(block.era, Era::Alonzo);
        assert_eq!(block.transactions.len(), 0);
        assert_eq!(block.header.slot.0, 654321);
        assert_eq!(block.header.block_number.0, 42);
    }

    #[test]
    fn alonzo_single_tx_valid_flag() {
        let cbor = make_alonzo_block(1);
        let block = decode_alonzo_block(&cbor).unwrap();
        assert_eq!(block.transactions.len(), 1);
        assert!(block.transactions[0].is_valid);
    }

    #[test]
    fn alonzo_invalid_tx_is_marked() {
        // Build a block with 2 txs, tx index 1 is invalid.
        let mut cbor = make_alonzo_block(2);
        // The invalid_txs array is `[0x80]` = empty array(0).
        // Replace the last byte sequence with `[0x81, 0x01]` = array(1)[uint(1)].
        // Find and replace the trailing empty invalid_txs array.
        let pos = cbor.len() - 1; // last byte is 0x80
        assert_eq!(cbor[pos], 0x80, "expected empty invalid_txs array at end");
        cbor.pop();
        cbor.push(0x81); // array(1)
        cbor.push(0x01); // uint(1)

        let block = decode_alonzo_block(&cbor).unwrap();
        assert!(block.transactions[0].is_valid, "tx 0 should be valid");
        assert!(!block.transactions[1].is_valid, "tx 1 should be invalid");
    }

    #[test]
    fn alonzo_block_5_elements_required() {
        // array(4) instead of array(5) should fail
        let data = vec![0x84, 0x00, 0x00, 0x00, 0x00];
        let result = decode_alonzo_block(&data);
        assert!(result.is_err());
    }

    #[test]
    fn alonzo_header_hash_is_blake2b256_of_header_cbor() {
        let cbor = make_alonzo_block(0);
        let block = decode_alonzo_block(&cbor).unwrap();

        let mut r = Reader::new(&cbor);
        r.read_array_header().unwrap();
        let header_start = r.position();
        r.skip().unwrap();
        let header_bytes = r.slice_from(header_start);
        let expected_hash = blake2b_256(header_bytes);
        assert_eq!(block.header.header_hash, expected_hash);
    }

    #[test]
    fn alonzo_tx_hash_is_blake2b256_of_body_cbor() {
        let cbor = make_alonzo_block(1);
        let block = decode_alonzo_block(&cbor).unwrap();
        assert_eq!(block.transactions.len(), 1);

        let mut r = Reader::new(&cbor);
        r.read_array_header().unwrap();
        r.skip().unwrap(); // skip header
        r.read_array_header().unwrap();
        let body_start = r.position();
        r.skip().unwrap();
        let body_bytes = r.slice_from(body_start);
        let expected_hash = blake2b_256(body_bytes);
        assert_eq!(block.transactions[0].hash, expected_hash);
    }

    #[test]
    fn alonzo_script_data_hash_decoded() {
        // Build a tx body with script_data_hash (key 11)
        let sdh = [0xde; 32];
        let mut tb = vec![0xa4]; // map(4)
        tb.extend(cbor_uint(0));
        tb.push(0x80); // inputs []
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs []
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(500_000)); // fee
        tb.extend(cbor_uint(11));
        tb.extend(cbor_bytes(&sdh)); // script_data_hash

        let raw_sdh = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Alonzo)
        })
        .unwrap();
        assert_eq!(
            raw_sdh.value.script_data_hash,
            Some(Hash32::from_bytes(sdh))
        );
    }

    // ── #31-E: per-era unknown/out-of-era tx-body key rejection ─────────────
    // decode_alonzo_tx_body is SHARED across Allegra/Mary/Alonzo (era threaded).
    // Allegra/Mary know {0..9}; Alonzo adds {11,13,14,15} (NOT 10,12,16+).

    /// Helper: minimal map(2) tx body {0:[], <key>:0} for unknown-key probes.
    fn alonzo_body_with_extra_key(key: u64) -> Vec<u8> {
        let mut tb = vec![0xa2]; // map(2)
        tb.extend(cbor_uint(0));
        tb.push(0x80); // inputs []
        tb.extend(cbor_uint(key));
        tb.extend(cbor_uint(0)); // arbitrary value
        tb
    }

    #[test]
    fn allegra_body_key_11_rejected() {
        // Key 11 (script_data_hash) is Alonzo-only — Allegra must reject it.
        let tb = alonzo_body_with_extra_key(11);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Allegra)
        });
        assert!(
            result.is_err(),
            "Allegra tx-body key 11 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn allegra_body_key_13_rejected() {
        // Key 13 (collateral) is Alonzo-only — Allegra must reject it.
        let tb = alonzo_body_with_extra_key(13);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Allegra)
        });
        assert!(
            result.is_err(),
            "Allegra tx-body key 13 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn mary_body_key_11_rejected() {
        // Key 11 (script_data_hash) is Alonzo-only — Mary must reject it.
        let tb = alonzo_body_with_extra_key(11);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Mary)
        });
        assert!(
            result.is_err(),
            "Mary tx-body key 11 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn alonzo_body_key_10_rejected() {
        // Key 10 is NOT in the Alonzo bodyFields domain — must be rejected.
        let tb = alonzo_body_with_extra_key(10);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Alonzo)
        });
        assert!(
            result.is_err(),
            "Alonzo tx-body key 10 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn alonzo_body_key_12_rejected() {
        // Key 12 is NOT in the Alonzo bodyFields domain — must be rejected.
        let tb = alonzo_body_with_extra_key(12);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Alonzo)
        });
        assert!(
            result.is_err(),
            "Alonzo tx-body key 12 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn alonzo_body_key_16_rejected() {
        // Key 16 (collateral_return) is Babbage+ — Alonzo must reject it.
        let tb = alonzo_body_with_extra_key(16);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Alonzo)
        });
        assert!(
            result.is_err(),
            "Alonzo tx-body key 16 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn alonzo_body_key_15_accepted() {
        // Key 15 (network_id) is the highest valid Alonzo key.
        let mut tb = vec![0xa4]; // map(2)
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs [] (required key, #1345)
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(0)); // fee (required key, #1345)
        tb.extend(cbor_uint(0));
        tb.push(0x80); // inputs []
        tb.extend(cbor_uint(15));
        tb.extend(cbor_uint(1)); // network_id = mainnet
        let raw = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Alonzo)
        })
        .unwrap();
        assert_eq!(raw.value.network_id, Some(1));
    }

    #[test]
    fn alonzo_rejects_babbage_keys_16_17_18() {
        // Cross-era discriminator: keys 16/17/18 (Babbage collateral_return /
        // total_collateral / reference_inputs) MUST be rejected by Alonzo even
        // though Babbage accepts them. See babbage_accepts_keys_16_17_18.
        for key in [16u64, 17, 18] {
            let tb = alonzo_body_with_extra_key(key);
            let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
                decode_alonzo_tx_body(r, Era::Alonzo)
            });
            assert!(
                result.is_err(),
                "Alonzo tx-body key {key} must be rejected, got {result:?}"
            );
        }
    }

    #[test]
    fn alonzo_collateral_decoded() {
        // Build a tx body with collateral (key 13)
        let tx_id = [0xaa; 32];
        let mut inp = cbor_arr(&[&cbor_bytes(&tx_id), &cbor_uint(0)]);
        let mut collateral_arr = vec![0x81]; // array(1)
        collateral_arr.append(&mut inp);

        let mut tb = vec![0xa4]; // map(3)
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs [] (required key, #1345)
        tb.extend(cbor_uint(0));
        tb.push(0x80); // inputs []
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(200_000)); // fee
        tb.extend(cbor_uint(13));
        tb.extend(&collateral_arr);

        let raw = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Alonzo)
        })
        .unwrap();
        assert_eq!(raw.value.collateral.len(), 1);
        assert_eq!(raw.value.collateral[0].transaction_id.as_bytes(), &tx_id);
    }

    #[test]
    fn alonzo_required_signers_padded_to_hash32() {
        // required_signers (key 14): [* addr_keyhash(28)] → padded to Hash32
        let signer = [0xcc; 28];
        let mut arr = vec![0x81]; // array(1)
        arr.extend(cbor_bytes(&signer));

        let mut tb = vec![0xa4]; // map(3)
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs [] (required key, #1345)
        tb.extend(cbor_uint(0));
        tb.push(0x80);
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(100_000));
        tb.extend(cbor_uint(14));
        tb.extend(&arr);

        let raw = KeepRaw::parse_with(&mut Reader::new(&tb), |r| {
            decode_alonzo_tx_body(r, Era::Alonzo)
        })
        .unwrap();
        assert_eq!(raw.value.required_signers.len(), 1);
        // First 28 bytes match the signer; last 4 are zero-padding
        let h32 = raw.value.required_signers[0];
        assert_eq!(&h32.as_bytes()[..28], &signer);
        assert_eq!(&h32.as_bytes()[28..], &[0u8; 4]);
    }

    #[test]
    fn plutus_data_integer() {
        let data = [0x05u8]; // uint(5)
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(pd, PlutusData::Integer(BigInt::from(5u64)));
    }

    #[test]
    fn plutus_data_bytes() {
        let payload = [0xde, 0xad, 0xbe, 0xef];
        let data = cbor_bytes(&payload);
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(pd, PlutusData::Bytes(payload.to_vec()));
    }

    #[test]
    fn plutus_data_constr_121() {
        // tag(121) array(0) — Constr 0 with no fields
        let mut data = vec![0xd8, 0x79]; // tag(121) — 0xc0 | 0x18 (1-byte), value 121 = 0x79
        data.push(0x80); // array(0)
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(pd, PlutusData::Constr(0, vec![]));
    }

    #[test]
    fn plutus_data_constr_1280() {
        // tag(1280) array(0) — Constr 7 with no fields
        // 1280 = 0x500; tag encoding: 0xd9 0x05 0x00
        let mut data = vec![0xd9, 0x05, 0x00]; // tag(1280)
        data.push(0x80); // array(0)
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(pd, PlutusData::Constr(7, vec![]));
    }

    #[test]
    fn plutus_data_map() {
        // {0 => 1}
        let mut data = vec![0xa1]; // map(1)
        data.push(0x00); // uint(0)
        data.push(0x01); // uint(1)
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(
            pd,
            PlutusData::Map(vec![(
                PlutusData::Integer(BigInt::from(0u64)),
                PlutusData::Integer(BigInt::from(1u64))
            )])
        );
    }

    #[test]
    fn plutus_data_list() {
        // [1, 2]
        let mut data = vec![0x82]; // array(2)
        data.push(0x01);
        data.push(0x02);
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(
            pd,
            PlutusData::List(vec![
                PlutusData::Integer(BigInt::from(1u64)),
                PlutusData::Integer(BigInt::from(2u64))
            ])
        );
    }

    #[test]
    fn alonzo_minimal_mode_skips_witnesses() {
        let cbor = make_alonzo_block(1);
        let block = decode_alonzo_block_minimal(&cbor).unwrap();
        assert!(block.transactions[0].witness_set.vkey_witnesses.is_empty());
        assert!(block.transactions[0].witness_set.redeemers.is_empty());
    }

    // ── Plutus data edge cases ────────────────────────────────────────────

    #[test]
    fn plutus_data_constr_102_alternative_encoding() {
        // tag(102) [constructor, [fields]] — alternative for constr 128+
        let mut data = vec![0xd8, 0x66]; // tag(102)
        data.push(0x82); // array(2)
        data.extend(cbor_uint(200)); // constructor
        data.push(0x80); // empty fields
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert!(matches!(pd, PlutusData::Constr(200, _)));
    }

    #[test]
    fn plutus_data_constr_102_wrong_arity_rejected() {
        let data = vec![0xd8, 0x66, 0x81, 0x00];
        let mut r = Reader::new(&data);
        assert!(read_plutus_data(&mut r).is_err());
    }

    #[test]
    fn plutus_data_constr_102_indefinite_outer_array_accepted() {
        // #831 finding 1: `d8 66 9f 00 80 ff` = tag 102, indefinite
        // `[0, []]` => Constr 0 []. Haskell's `decodeConstrExtended`
        // uses `decodeListLenOrIndef`, which accepts an indefinite
        // outer array closed by an explicit break; `read_plutus_data`
        // previously required `Some(2)` and rejected this.
        let data = vec![0xd8, 0x66, 0x9f, 0x00, 0x80, 0xff];
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(pd, PlutusData::Constr(0, vec![]));
    }

    #[test]
    fn plutus_data_constr_102_indefinite_missing_break_rejected() {
        // Same as above with the trailing break omitted.
        let data = vec![0xd8, 0x66, 0x9f, 0x00, 0x80];
        let mut r = Reader::new(&data);
        assert!(read_plutus_data(&mut r).is_err());
    }

    #[test]
    fn plutus_data_wide_header_bignum_tag2_rejected() {
        // #831 finding 2: `d8 02 41 05` is tag 2 via the non-minimal
        // 1-byte-argument header (`0xd8 0x02`) rather than the minimal
        // inline form (`0xc2`). `cborg`'s `peekTokenType` maps ONLY the
        // inline `0xc2`/`0xc3` headers to the bignum path; a wide-header
        // encoding of tag 2/3 must be rejected as an unknown
        // constructor tag, not silently accepted as a bignum.
        let mut data = vec![0xd8, 0x02];
        data.extend(cbor_bytes(&[0x05]));
        let mut r = Reader::new(&data);
        assert!(read_plutus_data(&mut r).is_err());
    }

    #[test]
    fn plutus_data_wide_header_bignum_tag3_rejected() {
        let mut data = vec![0xd9, 0x00, 0x03];
        data.extend(cbor_bytes(&[0x05]));
        let mut r = Reader::new(&data);
        assert!(read_plutus_data(&mut r).is_err());
    }

    #[test]
    fn plutus_data_positive_bignum_tag2() {
        // tag(2) bstr — positive bignum
        let mut data = vec![0xc2];
        data.extend(cbor_bytes(&[0x01, 0x00])); // 256
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(pd, PlutusData::Integer(BigInt::from(256u64)));
    }

    #[test]
    fn plutus_data_negative_bignum_tag3() {
        let mut data = vec![0xc3];
        data.extend(cbor_bytes(&[0x00])); // -(0)-1 = -1
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(pd, PlutusData::Integer(BigInt::from(-1i32)));
    }

    #[test]
    fn plutus_data_negative_int() {
        // -5 = major 1, info 4 = 0x24
        let data = [0x24u8];
        let mut r = Reader::new(&data);
        let pd = read_plutus_data(&mut r).unwrap();
        assert_eq!(pd, PlutusData::Integer(BigInt::from(-5i32)));
    }

    #[test]
    fn plutus_data_unknown_tag_rejected() {
        let mut data = vec![0xd9, 0x10, 0x00]; // tag(4096) — unknown
        data.push(0x80);
        let mut r = Reader::new(&data);
        assert!(read_plutus_data(&mut r).is_err());
    }

    #[test]
    fn plutus_data_unexpected_type_rejected() {
        // null (major 7) is not valid plutus_data
        let data = [0xf6u8];
        let mut r = Reader::new(&data);
        assert!(read_plutus_data(&mut r).is_err());
    }

    #[test]
    fn read_ex_units_decodes() {
        // [mem, steps]
        let mut data = vec![0x82];
        data.extend(cbor_uint(100));
        data.extend(cbor_uint(2_000));
        let mut r = Reader::new(&data);
        let eu = read_ex_units(&mut r).unwrap();
        assert_eq!(eu.mem, 100);
        assert_eq!(eu.steps, 2_000);
    }

    #[test]
    fn read_ex_units_rejects_wrong_arity() {
        let data = [0x83, 0x00, 0x00, 0x00];
        let mut r = Reader::new(&data);
        assert!(read_ex_units(&mut r).is_err());
    }

    // ── Redeemer ───────────────────────────────────────────────────────────

    #[test]
    fn read_redeemer_all_tags() {
        for (tag_u, expected_tag) in [
            (0u64, RedeemerTag::Spend),
            (1, RedeemerTag::Mint),
            (2, RedeemerTag::Cert),
            (3, RedeemerTag::Reward),
        ] {
            let mut data = vec![0x84]; // array(4)
            data.extend(cbor_uint(tag_u));
            data.extend(cbor_uint(0));
            data.push(0x00); // plutus_data = uint(0)
            data.push(0x82); // ex_units array(2)
            data.extend(cbor_uint(1));
            data.extend(cbor_uint(2));
            let mut r = Reader::new(&data);
            let red = read_redeemer(&mut r).unwrap();
            assert_eq!(red.tag, expected_tag);
            assert_eq!(red.ex_units.mem, 1);
            assert_eq!(red.ex_units.steps, 2);
        }
    }

    /// `AlonzoPlutusPurpose` has tags 0-3 only (`Alonzo/Scripts.hs` L405-413): Vote and
    /// Propose are Conway purposes.
    #[test]
    fn read_redeemer_refuses_conway_purposes() {
        for tag_u in [4u64, 5] {
            let mut data = vec![0x84];
            data.extend(cbor_uint(tag_u));
            data.extend(cbor_uint(0));
            data.push(0x00);
            data.extend([0x82, 0x01, 0x02]);
            let mut r = Reader::new(&data);
            assert!(read_redeemer(&mut r).is_err(), "tag {tag_u}");
        }
    }

    #[test]
    fn read_redeemer_unknown_tag_rejected() {
        let mut data = vec![0x84];
        data.extend(cbor_uint(99));
        data.extend(cbor_uint(0));
        data.push(0x00);
        data.push(0x82);
        data.push(0x00);
        data.push(0x00);
        let mut r = Reader::new(&data);
        assert!(read_redeemer(&mut r).is_err());
    }

    #[test]
    fn read_redeemer_wrong_arity_rejected() {
        // array(3) instead of array(4)
        let data = [0x83, 0x00, 0x00, 0x00];
        let mut r = Reader::new(&data);
        assert!(read_redeemer(&mut r).is_err());
    }

    // ── Witness set: covers vkey, native, bootstrap, plutus_v1, data, redeemers ──

    /// Build a witness-set CBOR with a mix of keys.
    fn alonzo_ws_all_keys() -> Vec<u8> {
        let mut ws = vec![0xa6]; // map(6)

        // 0: vkey witnesses [[vkey, sig]]
        ws.extend(cbor_uint(0));
        ws.push(0x81);
        ws.push(0x82);
        ws.extend(cbor_bytes(&[0xAA; 32]));
        ws.extend(cbor_bytes(&[0xBB; 64]));

        // 1: native_scripts [[5, 100]]
        ws.extend(cbor_uint(1));
        ws.push(0x81);
        ws.push(0x82);
        ws.extend(cbor_uint(5));
        ws.extend(cbor_uint(100));

        // 2: bootstrap_witnesses [[vkey, sig, cc, attrs]]
        ws.extend(cbor_uint(2));
        ws.push(0x81);
        ws.push(0x84);
        ws.extend(cbor_bytes(&[0x01; 32]));
        ws.extend(cbor_bytes(&[0x02; 64]));
        ws.extend(cbor_bytes(&[0x03; 32]));
        ws.extend(cbor_bytes(&[]));

        // 3: plutus_v1_scripts [bytes]
        ws.extend(cbor_uint(3));
        ws.push(0x81);
        ws.extend(cbor_bytes(&[0xCA, 0xFE]));

        // 4: plutus_data [uint(7)]
        ws.extend(cbor_uint(4));
        ws.push(0x81);
        ws.extend(cbor_uint(7));

        // 5: redeemers [[0, 0, uint(0), [1, 1]]]
        ws.extend(cbor_uint(5));
        ws.push(0x81);
        ws.push(0x84);
        ws.extend(cbor_uint(0));
        ws.extend(cbor_uint(0));
        ws.push(0x00);
        ws.push(0x82);
        ws.extend(cbor_uint(1));
        ws.extend(cbor_uint(1));

        ws
    }

    #[test]
    fn alonzo_witness_set_all_keys_decode() {
        let ws_cbor = alonzo_ws_all_keys();
        let mut r = Reader::new(&ws_cbor);
        let ws = decode_alonzo_witness_set(&mut r, Era::Alonzo).unwrap();
        assert_eq!(ws.vkey_witnesses.len(), 1);
        assert_eq!(ws.native_scripts.len(), 1);
        assert_eq!(ws.bootstrap_witnesses.len(), 1);
        assert_eq!(ws.plutus_v1_scripts.len(), 1);
        assert_eq!(ws.plutus_data.len(), 1);
        assert_eq!(ws.redeemers.len(), 1);
        assert!(ws.raw_redeemers_cbor.is_some());
        assert!(ws.raw_plutus_data_cbor.is_some());
    }

    #[test]
    fn alonzo_witness_set_unknown_key_rejected() {
        // Haskell cardano-ledger SparseKeyed (txWitnessField n = invalidField n)
        // hard-fails an unknown witness-set map key. dugite must reject too.
        let mut ws = vec![0xa1];
        ws.extend(cbor_uint(99));
        ws.extend(cbor_uint(0));
        let mut r = Reader::new(&ws);
        let result = decode_alonzo_witness_set(&mut r, Era::Alonzo);
        assert!(
            matches!(result, Err(SerializationError::CborDecode(_))),
            "unknown witness-set key must be rejected, got {result:?}"
        );
    }

    // ── Standalone tx decoder (Alonzo family) ──────────────────────────────

    fn build_alonzo_standalone_tx(era: Era) -> Vec<u8> {
        // Allegra and Mary are `ShelleyTx`, `[body, witnesses, aux]`; Alonzo carries `isValid`.
        let has_is_valid = era == Era::Alonzo;
        let mut tx = vec![if has_is_valid { 0x84 } else { 0x83 }];
        // body
        tx.push(0xa3);
        tx.extend(cbor_uint(0));
        tx.push(0x80);
        tx.extend(cbor_uint(1));
        tx.push(0x80);
        tx.extend(cbor_uint(2));
        tx.extend(cbor_uint(500_000));
        // ws
        tx.push(0xa0);
        if has_is_valid {
            // is_valid
            tx.push(0xf5);
        }
        // aux
        tx.push(0xf6);
        tx
    }

    #[test]
    fn alonzo_standalone_tx_decodes() {
        let tx_cbor = build_alonzo_standalone_tx(Era::Alonzo);
        let tx = decode_alonzo_family_tx_standalone(&tx_cbor, Era::Alonzo).unwrap();
        assert_eq!(tx.era, Era::Alonzo);
        assert_eq!(tx.body.fee.0, 500_000);
        assert!(tx.is_valid);
    }

    #[test]
    fn allegra_standalone_tx_decodes() {
        let tx_cbor = build_alonzo_standalone_tx(Era::Allegra);
        let tx = decode_alonzo_family_tx_standalone(&tx_cbor, Era::Allegra).unwrap();
        assert_eq!(tx.era, Era::Allegra);
    }

    #[test]
    fn mary_standalone_tx_decodes() {
        let tx_cbor = build_alonzo_standalone_tx(Era::Mary);
        let tx = decode_alonzo_family_tx_standalone(&tx_cbor, Era::Mary).unwrap();
        assert_eq!(tx.era, Era::Mary);
    }

    #[test]
    fn alonzo_standalone_tx_rejects_wrong_arity() {
        // Haskell `AlonzoTx` is a 3- or 4-element record (the `isValid` flag is optional);
        // any other count fails `matchSize`.
        for cbor in [
            &[0x82, 0xa0, 0xa0][..],
            &[0x85, 0xa0, 0xa0, 0xf5, 0xf6, 0xf6][..],
        ] {
            assert!(decode_alonzo_family_tx_standalone(cbor, Era::Alonzo).is_err());
        }
    }

    #[test]
    fn alonzo_standalone_tx_rejects_indefinite() {
        assert!(decode_alonzo_family_tx_standalone(&[0x9f, 0xff], Era::Alonzo).is_err());
    }

    #[test]
    fn alonzo_standalone_tx_with_aux_data() {
        let mut tx = vec![0x84];
        tx.push(0xa3);
        tx.extend(cbor_uint(0));
        tx.push(0x80);
        tx.extend(cbor_uint(1));
        tx.push(0x80);
        tx.extend(cbor_uint(2));
        tx.extend(cbor_uint(0));
        tx.push(0xa0);
        tx.push(0xf5);
        // aux = tag(259) {}
        tx.push(0xd9);
        tx.push(0x01);
        tx.push(0x03);
        tx.push(0xa0);
        let tx_decoded = decode_alonzo_family_tx_standalone(&tx, Era::Alonzo).unwrap();
        assert!(tx_decoded.auxiliary_data.is_some());
    }

    #[test]
    fn alonzo_standalone_tx_invalid_flag() {
        // is_valid = false (0xf4)
        let mut tx = vec![0x84];
        tx.push(0xa3);
        tx.extend(cbor_uint(0));
        tx.push(0x80);
        tx.extend(cbor_uint(1));
        tx.push(0x80);
        tx.extend(cbor_uint(2));
        tx.extend(cbor_uint(0));
        tx.push(0xa0);
        tx.push(0xf4); // false
        tx.push(0xf6);
        let tx_decoded = decode_alonzo_family_tx_standalone(&tx, Era::Alonzo).unwrap();
        assert!(!tx_decoded.is_valid);
    }

    // ── Native script wrapper ─────────────────────────────────────────────

    #[test]
    fn native_script_from_cbor_wraps_read_native_script() {
        let mut data = vec![0x82];
        data.extend(cbor_uint(0));
        data.extend(cbor_bytes(&[0x77; 28]));
        let mut r = Reader::new(&data);
        let ns = read_native_script_from_cbor(&mut r, Era::Alonzo).unwrap();
        assert!(matches!(ns, NativeScript::ScriptPubkey(_)));
    }

    // ── Alonzo PlutusData 64-byte ByteString-leaf bound (#28) ─────────────────
    //
    // The Alonzo PlutusData decoder is a SEPARATE code path from the Conway one
    // (with inline tag-2/tag-3 bignum arms), so it needs its own coverage of
    // Note [The 64-byte limit] / decodeBoundedBytes(IndefLen).

    /// Definite-length CBOR byte string header + payload (Alonzo test helper).
    fn def_bytes(payload: &[u8]) -> Vec<u8> {
        let n = payload.len();
        let mut v = if n <= 23 {
            vec![0x40 | n as u8]
        } else if n <= 0xff {
            vec![0x58, n as u8]
        } else {
            let b = (n as u16).to_be_bytes();
            vec![0x59, b[0], b[1]]
        };
        v.extend_from_slice(payload);
        v
    }

    /// Indefinite-length CBOR byte string (`0x5f <chunks> 0xff`).
    fn indef_bytes(chunks: &[&[u8]]) -> Vec<u8> {
        let mut v = vec![0x5fu8];
        for c in chunks {
            v.extend_from_slice(&def_bytes(c));
        }
        v.push(0xff);
        v
    }

    fn decode_alonzo_pd(cbor: &[u8]) -> Result<PlutusData, SerializationError> {
        let mut r = Reader::new(cbor);
        read_plutus_data(&mut r)
    }

    #[test]
    fn alonzo_plutus_bytes_definite_64_ok_65_err() {
        let ok = vec![0xABu8; 64];
        assert_eq!(
            decode_alonzo_pd(&def_bytes(&ok)).expect("64 ok"),
            PlutusData::Bytes(ok)
        );
        let bad = vec![0xABu8; 65];
        let err = decode_alonzo_pd(&def_bytes(&bad)).expect_err("65 must reject");
        assert!(matches!(&err, SerializationError::CborDecode(m) if m.contains("64 bytes")));
    }

    #[test]
    fn alonzo_plutus_bytes_indef_chunk_64_ok_65_err() {
        let ok = vec![0x11u8; 64];
        assert_eq!(
            decode_alonzo_pd(&indef_bytes(&[&ok])).expect("64 chunk ok"),
            PlutusData::Bytes(ok)
        );
        let bad = vec![0x11u8; 65];
        let err = decode_alonzo_pd(&indef_bytes(&[&bad])).expect_err("65 chunk must reject");
        assert!(matches!(&err, SerializationError::CborDecode(m) if m.contains("64 bytes")));
    }

    #[test]
    fn alonzo_plutus_bytes_indef_two_64_chunks_total_128_ok() {
        let a = vec![0x22u8; 64];
        let b = vec![0x33u8; 64];
        let pd = decode_alonzo_pd(&indef_bytes(&[&a, &b])).expect("128 total ok");
        let mut expected = a.clone();
        expected.extend_from_slice(&b);
        assert_eq!(pd, PlutusData::Bytes(expected));
    }

    #[test]
    fn alonzo_plutus_bytes_indef_zero_length_chunk_ok() {
        let empty: &[u8] = &[];
        let b = vec![0x44u8; 8];
        let pd = decode_alonzo_pd(&indef_bytes(&[empty, &b])).expect("0-length chunk ok");
        assert_eq!(pd, PlutusData::Bytes(b));
    }

    #[test]
    fn alonzo_plutus_bignum_mantissa_64_ok_65_err() {
        // tag(2) positive bignum mantissa: 0xc2 then bytes.
        let ok = vec![0x01u8; 64];
        let mut cbor_ok = vec![0xc2u8];
        cbor_ok.extend_from_slice(&def_bytes(&ok));
        assert!(matches!(
            decode_alonzo_pd(&cbor_ok).expect("64 mantissa ok"),
            PlutusData::Integer(_)
        ));

        let bad = vec![0x01u8; 65];
        let mut cbor_bad = vec![0xc2u8];
        cbor_bad.extend_from_slice(&def_bytes(&bad));
        let err = decode_alonzo_pd(&cbor_bad).expect_err("65 mantissa must reject");
        assert!(matches!(&err, SerializationError::CborDecode(m) if m.contains("64 bytes")));

        // tag(3) negative bignum: 65-byte indef chunk mantissa must also reject.
        let mut cbor_neg = vec![0xc3u8];
        cbor_neg.extend_from_slice(&indef_bytes(&[&bad]));
        let err3 = decode_alonzo_pd(&cbor_neg).expect_err("tag3 65 indef chunk must reject");
        assert!(matches!(&err3, SerializationError::CborDecode(m) if m.contains("64 bytes")));
    }

    /// OVER-STRICTNESS GUARD (Alonzo): a >64-byte non-PlutusData bytestring
    /// (e.g. an Alonzo PlutusV1 script blob) still decodes via the generic
    /// owned reader. The bound is PlutusData-leaf only.
    #[test]
    fn alonzo_over_strictness_guard_non_plutus_blob_over_64_ok() {
        let blob = vec![0x7Eu8; 128];
        let cbor = def_bytes(&blob);
        let mut r = Reader::new(&cbor);
        assert_eq!(
            r.read_bytes_owned()
                .expect(">64 non-plutus blob must decode"),
            blob
        );
    }

    /// Fix #744 — block-decoded Alonzo tx must have raw_cbor populated.
    /// Same invariant as Babbage: raw_cbor.len() = 1 + body + witness + 1 + 1.
    #[test]
    fn block_decoded_alonzo_tx_has_raw_cbor() {
        let cbor = make_alonzo_block(1);
        let block = decode_alonzo_block(&cbor).unwrap();
        let tx = &block.transactions[0];

        assert!(
            tx.raw_cbor.is_some(),
            "block-decoded Alonzo tx must have raw_cbor populated for fee calculation"
        );
        let raw = tx.raw_cbor.as_ref().unwrap();
        assert_eq!(
            raw[0], 0x84,
            "Alonzo tx raw_cbor must start with 0x84 (array-4)"
        );

        let body_len = tx.raw_body_cbor.as_ref().map_or(0, |b| b.len());
        let witness_len = tx.raw_witness_cbor.as_ref().map_or(0, |b| b.len());
        let expected_len = 1 + body_len + witness_len + 1 + 1;
        assert_eq!(
            raw.len(),
            expected_len,
            "raw_cbor.len()={} expected={}",
            raw.len(),
            expected_len
        );
    }

    #[test]
    fn alonzo_with_raw_captures_original_bytes_857() {
        // The captured raw_cbor is the exact original span, not a re-encode.
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60];
            v.extend_from_slice(&[0u8; 28]);
            v
        };
        let mut out_arr = vec![0x82]; // array(2)
        out_arr.extend(cbor_bytes(&addr_bytes));
        out_arr.extend(cbor_uint(3_000_000));

        let mut r = Reader::new(&out_arr);
        let out = read_alonzo_tx_output_with_raw(&mut r, Era::Alonzo).unwrap();
        assert_eq!(
            out.raw_cbor.as_deref(),
            Some(out_arr.as_slice()),
            "raw_cbor must hold the exact original Alonzo output bytes"
        );
    }

    // ── #1023: pre-Conway eras must KEEP decoding MIR (tag 6) and
    //    GenesisKeyDelegation (tag 5) — the fix is scoped to Conway/Dijkstra
    //    ONLY. `read_alonzo_certificate` (this file) is the shared decoder
    //    behind Allegra, Mary, Alonzo AND Babbage (`era_babbage.rs` calls
    //    `read_alonzo_cert_inner` directly — see that file's key-4 arm), so
    //    a single test here is the guard for all four. Oracle-verified: all
    //    four eras alias `type TxCert <Era> = ShelleyTxCert <Era>`
    //    (`IntersectMBO/cardano-ledger@4849c13d6f70e5ab46add9af6e0ec5c537b61f69`,
    //    e.g. `eras/alonzo/impl/.../Alonzo/TxCert.hs:12`), whose decoder
    //    (`Shelley/TxCert.hs:475-487`) accepts both tags unconditionally —
    //    this is a REAL, still-valid pre-Conway certificate shape, not a
    //    historical curiosity, and dugite must keep decoding it to replay
    //    every pre-Conway block on mainnet.

    #[test]
    fn alonzo_family_certificate_tag5_genesis_key_delegation_still_decodes() {
        let mut cert = vec![0x84]; // array(4)
        cert.extend(cbor_uint(5));
        cert.extend(cbor_bytes(&[0x01; 28])); // genesis key hash
        cert.extend(cbor_bytes(&[0x02; 28])); // delegate key hash
        cert.extend(cbor_bytes(&[0x03; 32])); // vrf keyhash

        let mut r = Reader::new(&cert);
        let decoded = read_alonzo_cert_inner(&mut r)
            .expect("Allegra/Mary/Alonzo/Babbage must still decode GenesisKeyDelegation (tag 5)");
        match decoded {
            Certificate::GenesisKeyDelegation {
                genesis_hash,
                genesis_delegate_hash,
                vrf_keyhash,
            } => {
                assert_eq!(&genesis_hash.as_bytes()[..28], &[0x01; 28]);
                assert_eq!(&genesis_delegate_hash.as_bytes()[..28], &[0x02; 28]);
                assert_eq!(vrf_keyhash.as_bytes(), &[0x03; 32]);
            }
            other => panic!("expected GenesisKeyDelegation, got {other:?}"),
        }
    }

    #[test]
    fn alonzo_family_certificate_tag6_mir_still_decodes() {
        let mut cert = vec![0x82]; // outer array(2)
        cert.extend(cbor_uint(6));
        let mut mir = vec![0x82];
        mir.extend(cbor_uint(1)); // source = Treasury
        mir.extend(cbor_uint(9999)); // target = coin
        cert.extend(&mir);

        let mut r = Reader::new(&cert);
        let decoded = read_alonzo_cert_inner(&mut r)
            .expect("Allegra/Mary/Alonzo/Babbage must still decode MIR (tag 6)");
        match decoded {
            Certificate::MoveInstantaneousRewards {
                source: dugite_primitives::transaction::MIRSource::Treasury,
                target: dugite_primitives::transaction::MIRTarget::OtherAccountingPot(9999),
            } => {}
            other => panic!("expected MIR OtherAccountingPot(9999), got {other:?}"),
        }
    }
}

/// Required tx-body keys 0/1/2 (#1345). Allegra, Mary and Alonzo share this decoder.
///
/// Haskell `decodeSparse` (cardano-ledger-binary `Coders.hs` L552-559, `unusedRequiredKeys`
/// L642-653) fails with "field <name> with key <k>, not decoded." when a key of the
/// `requiredFields` list is absent; there is no decoder-version gate.
#[cfg(test)]
mod required_keys_1345 {
    use super::*;

    /// A body map holding exactly `keys` (each of 0..=3 with a minimal valid value).
    fn body(keys: &[u64]) -> Vec<u8> {
        let mut out = vec![0xa0 + keys.len() as u8];
        for &k in keys {
            out.push(k as u8);
            match k {
                0 | 1 => out.push(0x80),
                2 => out.push(0x00),
                _ => out.push(0x05),
            }
        }
        out
    }

    fn decode(bytes: &[u8], era: Era) -> Result<TransactionBody, SerializationError> {
        decode_alonzo_tx_body(&mut Reader::new(bytes), era)
    }

    #[test]
    fn every_required_key_present_is_accepted() {
        for era in [Era::Allegra, Era::Mary, Era::Alonzo] {
            let keys: &[u64] = &[0, 1, 2];
            decode(&body(keys), era).expect("all required keys present");
        }
    }

    #[test]
    fn each_missing_required_key_is_refused() {
        for era in [Era::Allegra, Era::Mary, Era::Alonzo] {
            for (missing, name) in [(0u64, "inputs"), (1, "outputs"), (2, "fee")] {
                let keys: Vec<u64> = [0u64, 1, 2].into_iter().filter(|k| *k != missing).collect();
                let err = decode(&body(&keys), era)
                    .expect_err("a body without a required key must be refused")
                    .to_string();
                assert!(
                    err.contains(&format!("field {name} with key {missing}, not decoded.")),
                    "unexpected error for missing key {missing}: {err}"
                );
            }
        }
    }

    #[test]
    fn all_missing_keys_are_reported_together() {
        for era in [Era::Allegra, Era::Mary, Era::Alonzo] {
            let keys: &[u64] = &[];
            let err = decode(&body(keys), era)
                .expect_err("empty body")
                .to_string();
            assert!(
                err.contains(
                    "field inputs with key 0, and field outputs with key 1, and field fee with key 2, not decoded."
                ),
                "unexpected error: {err}"
            );
        }
    }
}

/// A repeated tx-body map key is refused (#1364).
///
/// cardano-ledger rev 95b369053fd3: `applyField` (cardano-ledger-binary `Decoding/Coders.hs`
/// L565-572) fails `duplicateKey name tag` (L634-640) when a key is already in the `seen`
/// set; Dijkstra's `decodeSparseKeyed` (`Decoding/Decoder.hs` L1267-1276) fails
/// "Duplicate field key <k>". No decoder-version gate.
#[cfg(test)]
mod duplicate_key_1364 {
    use super::*;

    const ERAS: [Era; 3] = [Era::Allegra, Era::Mary, Era::Alonzo];
    const TAIL: &[(u8, &[u8])] = &[(3, &[0x05])];

    /// A body map of the entries `(key, value bytes)` in order, definite or indefinite length.
    fn body(entries: &[(u8, &[u8])], indefinite: bool) -> Vec<u8> {
        let mut out = if indefinite {
            vec![0xbf]
        } else {
            vec![0xa0 + entries.len() as u8]
        };
        for (k, v) in entries {
            if *k < 24 {
                out.push(*k);
            } else {
                out.extend([0x18, *k]);
            }
            out.extend_from_slice(v);
        }
        if indefinite {
            out.push(0xff);
        }
        out
    }

    /// The required keys with a minimal valid value each, then `extra` appended.
    fn required_then(extra: &[(u8, &[u8])]) -> Vec<(u8, Vec<u8>)> {
        let mut v: Vec<(u8, Vec<u8>)> = vec![(0, vec![0x80]), (1, vec![0x80]), (2, vec![0x00])];
        v.extend(extra.iter().map(|(k, b)| (*k, b.to_vec())));
        v
    }

    fn encode(entries: &[(u8, Vec<u8>)], indefinite: bool) -> Vec<u8> {
        let borrowed: Vec<(u8, &[u8])> = entries.iter().map(|(k, b)| (*k, b.as_slice())).collect();
        body(&borrowed, indefinite)
    }

    fn decode(bytes: &[u8], era: Era) -> Result<TransactionBody, SerializationError> {
        decode_alonzo_tx_body(&mut Reader::new(bytes), era)
    }

    fn expected(key: u8, era: Era) -> String {
        let name = if era == Era::Alonzo {
            "AlonzoTxBodyRaw"
        } else {
            "AllegraTxBodyRaw"
        };
        format!("Duplicate key: {key} while decoding type {name}")
    }

    #[test]
    fn body_without_a_repeat_is_accepted() {
        for era in ERAS {
            for indefinite in [false, true] {
                let b = encode(&required_then(TAIL), indefinite);
                decode(&b, era).expect("a body with every key once decodes");
            }
        }
    }

    /// Each key repeated with the SAME value (the dataset's `auto-repeated-entry`) and with a
    /// DIFFERENT value (last-wins would have taken it), definite and indefinite map.
    #[test]
    fn every_repeated_key_is_refused() {
        for era in ERAS {
            for indefinite in [false, true] {
                let base = required_then(TAIL);
                for (key, value) in base.clone() {
                    let mut same = base.clone();
                    same.push((key, value.clone()));
                    let mut other = base.clone();
                    other.push((key, if key == 2 { vec![0x01] } else { value.clone() }));
                    for entries in [same, other] {
                        let err = decode(&encode(&entries, indefinite), era)
                            .expect_err("a repeated key must be refused")
                            .to_string();
                        assert!(
                            err.contains(&expected(key, era)),
                            "key {key} {era:?} indefinite={indefinite}: unexpected error: {err}"
                        );
                    }
                }
            }
        }
    }

    /// The check is on the key, before the value is decoded: a repeat whose value is garbage is
    /// still reported as the duplicate.
    #[test]
    fn repeat_is_reported_before_its_value_is_decoded() {
        for era in ERAS {
            let mut entries = required_then(TAIL);
            entries.push((0, vec![0xff]));
            let err = decode(&encode(&entries, false), era)
                .expect_err("repeat")
                .to_string();
            assert!(err.contains(&expected(0, era)), "unexpected error: {err}");
        }
    }

    /// Order: the repeat is reported when it is met, before the required-key check at the end of
    /// the map. Haskell's `applyField` fails inside the loop; `unusedRequiredKeys` runs after it.
    #[test]
    fn repeat_with_a_required_key_missing_reports_the_repeat() {
        for era in ERAS {
            // Key 0 twice, keys 1 and 2 absent.
            let entries: Vec<(u8, Vec<u8>)> = vec![(0, vec![0x80]), (0, vec![0x80])];
            let err = decode(&encode(&entries, false), era)
                .expect_err("repeat")
                .to_string();
            assert!(err.contains(&expected(0, era)), "unexpected error: {err}");
            assert!(!err.contains("not decoded"), "unexpected error: {err}");
        }
    }

    /// Order: an unknown key met before the repeat is the error reported. Haskell's `applyField`
    /// (and `step`) only reach the duplicate check when they get to the second occurrence.
    #[test]
    fn unknown_key_before_the_repeat_reports_the_unknown_key() {
        for era in ERAS {
            let mut entries = required_then(TAIL);
            entries.push((99, vec![0x00]));
            entries.push((0, vec![0x80]));
            let err = decode(&encode(&entries, false), era)
                .expect_err("unknown key")
                .to_string();
            assert!(err.contains("99"), "unexpected error: {err}");
            assert!(!err.contains("uplicate"), "unexpected error: {err}");
        }
    }
}
