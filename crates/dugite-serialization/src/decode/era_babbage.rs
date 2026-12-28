//! In-house decoder for the Babbage era (era tag 6).
//!
//! # Babbage block wire format
//!
//! After stripping the HFC envelope `[era_tag, inner]`, the inner CBOR is:
//!
//! ```text
//! block = [header, tx_bodies, tx_witness_sets, auxiliary_data_set, invalid_transactions]
//! ```
//!
//! **5 elements** — same as Alonzo.
//!
//! ## Header differences from Alonzo
//!
//! The operational certificate is **promoted** to a nested struct:
//!
//! ```text
//! header_body = [
//!   block_number,            ; 0
//!   slot,                    ; 1
//!   prev_hash,               ; 2 bytes(32) or null
//!   issuer_vkey,             ; 3 bytes(32)
//!   vrf_vkey,                ; 4 bytes(32)
//!   vrf_result,              ; 5 [output_bytes(64), proof_bytes(80)]
//!   block_body_size,         ; 6 u64
//!   block_body_hash,         ; 7 bytes(32)
//!   operational_cert,        ; 8 [hot_vkey(32), seq_num, kes_period, sigma(64)]
//!   protocol_version,        ; 9 [major, minor]
//! ]
//! ```
//!
//! - Single `vrf_result` replaces `nonce_vrf_cert` + `leader_vrf_cert`.
//! - `operational_cert` is a 4-element array (was inline fields 9–12 in Alonzo).
//! - No nonce VRF proof field — Babbage/Conway Praos uses single VRF output.
//!
//! ## Tx body additions over Alonzo
//!
//! - key 16: collateral_return (post-Alonzo output format or legacy)
//! - key 17: total_collateral (coin)
//! - key 18: reference_inputs ([* transaction_input])
//!
//! ## TransactionOutput changes
//!
//! Babbage introduces a map-based output format (`{0: address, 1: value, ...}`)
//! alongside the legacy 2-element array format. Both are valid within the same block.
//!
//! The map format also supports inline datums (key 2, DatumOption) and script
//! references (key 3, ScriptRef encoded as tag(24) bytes).
//!
//! ## Witness set additions over Alonzo
//!
//! - key 6: plutus_v2_scripts ([* bytes])

use crate::decode::era_alonzo::{
    decode_alonzo_aux_data_map, read_plutus_data, read_value, DecodeMode,
};
use crate::decode::helpers::{read_hash28, read_hash32};
use crate::decode::raw::KeepRaw;
use crate::decode::reader::Reader;
use crate::error::SerializationError;
use dugite_primitives::address::Address;
use dugite_primitives::block::{Block, BlockHeader};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    BootstrapWitness, OutputDatum, PlutusData, Redeemer, RedeemerTag, ScriptRef, Transaction,
    TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet, VKeyWitness,
};
use dugite_primitives::value::Lovelace;
use minicbor::data::Type;
use std::collections::BTreeMap;

// ============================================================================
// Top-level entry points
// ============================================================================

/// Decode a Babbage block from the inner CBOR (after HFC envelope stripping).
pub fn decode_babbage_block(inner_cbor: &[u8]) -> Result<Block, SerializationError> {
    decode_babbage_block_mode(inner_cbor, DecodeMode::Full)
}

/// Decode a Babbage block in minimal mode (witness set skipped).
pub fn decode_babbage_block_minimal(inner_cbor: &[u8]) -> Result<Block, SerializationError> {
    decode_babbage_block_mode(inner_cbor, DecodeMode::Minimal)
}

/// Decode JUST the block header from the inner header CBOR (issue #654 —
/// eager per-peer header validation in the ChainSync receive loop). See
/// `era_conway::decode_conway_block_header` for the contract.
pub fn decode_babbage_block_header(inner_cbor: &[u8]) -> Result<BlockHeader, SerializationError> {
    let mut r = Reader::new(inner_cbor);
    let raw = KeepRaw::parse_with(&mut r, decode_babbage_header_inner)?;
    // `decodeFullAnnotator`: a byte after the header is a decode failure (leftover).
    r.expect_full("block header")?;
    let header_hash = blake2b_256(raw.raw);
    let mut h = raw.value;
    h.header_hash = header_hash;
    Ok(h)
}

fn decode_babbage_block_mode(
    inner_cbor: &[u8],
    mode: DecodeMode,
) -> Result<Block, SerializationError> {
    decode_babbage_block_spans(inner_cbor, mode, None)
}

/// [`decode_babbage_block_mode`], additionally recording the `(start, end)` offsets (into
/// `inner_cbor`) of each body component into `spans`: the typed measure of the segments the
/// block-body hash covers.
pub(crate) fn decode_babbage_block_spans(
    inner_cbor: &[u8],
    mode: DecodeMode,
    mut spans: Option<&mut Vec<(usize, usize)>>,
) -> Result<Block, SerializationError> {
    let mut r = Reader::for_era(inner_cbor, Era::Babbage);

    // block = array(5). Haskell `decodeRecordNamed "Block" (const 5)`: definite, or
    // indefinite with the break after the fifth component.
    let block_indef = r.read_record_header("babbage block", 5)?;

    // -------------------------------------------------------------------------
    // 1. Header
    // -------------------------------------------------------------------------
    let header = {
        let raw = KeepRaw::parse_with(&mut r, decode_babbage_header_inner)?;
        let header_hash = blake2b_256(raw.raw);
        let mut h = raw.value;
        h.header_hash = header_hash;
        h
    };

    // -------------------------------------------------------------------------
    // 2. tx_bodies (definite OR indefinite-length array — cn 11.0.1 uses
    //    indef on preview/preprod for Babbage; legacy mainnet uses definite).
    // -------------------------------------------------------------------------
    let mut raw_bodies: Vec<Vec<u8>> = Vec::new();
    let mut parsed_bodies: Vec<TransactionBody> = Vec::new();
    let bodies_start = r.position();
    r.for_each_array_item(|r| {
        let body = KeepRaw::parse_with(r, decode_babbage_tx_body)?;
        raw_bodies.push(body.raw.to_vec());
        parsed_bodies.push(body.value);
        Ok(())
    })?;
    if let Some(spans) = spans.as_mut() {
        spans.push((bodies_start, r.position()));
    }

    // -------------------------------------------------------------------------
    // 3. tx_witness_sets (definite OR indefinite)
    // -------------------------------------------------------------------------
    let mut raw_witnesses: Vec<Vec<u8>> = Vec::new();
    let mut parsed_witnesses: Vec<Option<TransactionWitnessSet>> = Vec::new();
    let witnesses_start = r.position();
    r.for_each_array_item(|r| {
        if mode == DecodeMode::Full {
            let ws = KeepRaw::parse_with(r, decode_babbage_witness_set)?;
            raw_witnesses.push(ws.raw.to_vec());
            parsed_witnesses.push(Some(ws.value));
        } else {
            let ws_start = r.position();
            crate::decode::era_alonzo::skip_witness_set_with(r, |r| {
                r.read_array(read_babbage_redeemer).map(drop)
            })?;
            raw_witnesses.push(r.slice_from(ws_start).to_vec());
            parsed_witnesses.push(None);
        }
        Ok(())
    })?;
    if let Some(spans) = spans.as_mut() {
        spans.push((witnesses_start, r.position()));
    }

    // -------------------------------------------------------------------------
    // 4. auxiliary_data_set
    // -------------------------------------------------------------------------
    let aux_start = r.position();
    let aux_map = decode_alonzo_aux_data_map(&mut r, Era::Babbage)?;
    crate::decode::helpers::check_block_indices_in_range(
        "Auxiliarydata",
        aux_map.keys().map(|k| u64::from(*k)),
        parsed_bodies.len(),
    )?;
    if let Some(spans) = spans.as_mut() {
        spans.push((aux_start, r.position()));
    }

    // -------------------------------------------------------------------------
    // 5. invalid_transactions (definite OR indefinite)
    // -------------------------------------------------------------------------
    let mut invalid_tx_indices: Vec<u64> = Vec::new();
    let invalid_start = r.position();
    r.for_each_array_item(|r| {
        let idx = r.read_uint()?;
        crate::decode::helpers::check_block_indices_in_range(
            "IsValid",
            [idx],
            parsed_bodies.len(),
        )?;
        invalid_tx_indices.push(idx);
        Ok(())
    })?;
    if let Some(spans) = spans.as_mut() {
        spans.push((invalid_start, r.position()));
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

            // Reconstruct full wire-format tx CBOR so that apply.rs can use
            // raw_cbor.len() as the tx_size for fee-minimum validation.
            // Haskell toCBORForSizeComputation (Alonzo+) = array(3)[body,wits,aux];
            // we build array(4) and fee_tx_size() subtracts the 1-byte is_valid.
            let raw_cbor = Some(reconstruct_alonzo_plus_tx_raw_cbor(
                &raw_body,
                raw_witness.as_deref().unwrap_or(&[0xA0]),
                is_valid,
                auxiliary_data.as_ref(),
            ));

            Ok(Transaction {
                hash: tx_hash,
                era: Era::Babbage,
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
        era: Era::Babbage,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    })
}

fn empty_witness_set() -> TransactionWitnessSet {
    TransactionWitnessSet {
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
    }
}

// ============================================================================
// Header decoder
// ============================================================================

pub(crate) fn decode_babbage_header_inner(
    r: &mut Reader<'_>,
) -> Result<BlockHeader, SerializationError> {
    // Babbage and Conway share the Praos header (`Cardano.Protocol.Praos.BlockHeader`:
    // `decodeRecordNamed "HeaderRaw"`, `decodeRecordNamed "HeaderBody"`, ten fields,
    // `CBORGroup` operational cert and protocol version), so one decoder covers both.
    crate::decode::era_conway::decode_conway_header_inner(r)
}

// ============================================================================
// Transaction body decoder
// ============================================================================

/// Decode a Babbage transaction body.
///
/// Extends Alonzo with keys 16, 17, 18.
fn decode_babbage_tx_body(r: &mut Reader<'_>) -> Result<TransactionBody, SerializationError> {
    // Parse the map header first; then for Babbage-specific keys, handle them.
    // Strategy: decode using the Alonzo body decoder for keys 0-15, and then
    // handle 16-18 in an extended post-processing pass.
    //
    // Since we need to handle all keys in a single pass, we duplicate the map
    // parsing loop but add cases for keys 16, 17, 18.

    let mut inputs: Vec<TransactionInput> = Vec::new();
    let mut outputs: Vec<TransactionOutput> = Vec::new();
    let mut fee = Lovelace(0);
    // Keys seen in the body map, for the required-key check below (#1345).
    let mut seen_keys: u64 = 0;
    let mut ttl: Option<SlotNo> = None;
    let mut certificates = Vec::new();
    let mut withdrawals = BTreeMap::new();
    let mut auxiliary_data_hash: Option<Hash32> = None;
    let mut validity_interval_start: Option<SlotNo> = None;
    let mut mint = BTreeMap::new();
    let mut script_data_hash: Option<Hash32> = None;
    let mut collateral: Vec<TransactionInput> = Vec::new();
    let mut required_signers = Vec::new();
    let mut network_id: Option<u8> = None;
    let mut collateral_return: Option<TransactionOutput> = None;
    let mut total_collateral: Option<Lovelace> = None;
    let mut reference_inputs: Vec<TransactionInput> = Vec::new();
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
        crate::decode::helpers::mark_body_key(&mut seen_keys, key, "BabbageTxBodyRaw")?;
        match key {
            0 => {
                inputs = r.read_array(read_tx_input)?;
            }
            1 => {
                outputs = r.read_array(|r| read_babbage_tx_output_with_raw(r))?;
            }
            2 => {
                fee = Lovelace(r.read_uint()?);
            }
            3 => {
                ttl = Some(SlotNo(r.read_uint()?));
            }
            4 => {
                // Re-use the Alonzo certificate decoder — same encoding in Babbage.
                certificates =
                    r.read_array(|r| crate::decode::era_alonzo::read_alonzo_cert_inner(r))?;
            }
            5 => {
                // withdrawals: { reward_account_bytes => coin }
                // Map may be definite or indefinite length.
                // The duplicate rule is `decodeMap`'s (see `era_shelley::read_withdrawals`).
                withdrawals = crate::decode::era_shelley::read_withdrawals(r)?;
            }
            6 => {
                // update = [proposed_protocol_parameter_updates, epoch]
                // Decoded so the boundary handler can apply pre-Conway PPUPs
                // (Babbage retained the legacy PPUP path until Conway).
                // See `era_shelley::read_pre_conway_update_proposal` and #624.
                // This function only ever decodes a Babbage tx body, so the
                // embedded PPU's valid key set (issue #1013) is unconditionally
                // `Era::Babbage`.
                update = Some(crate::decode::era_shelley::read_pre_conway_update_proposal(
                    r,
                    Era::Babbage,
                )?);
            }
            7 => {
                auxiliary_data_hash = Some(read_hash32(r)?);
            }
            8 => {
                validity_interval_start = Some(SlotNo(r.read_uint()?));
            }
            9 => {
                // mint: { policy_id => { asset_name => int } }
                mint = read_babbage_mint_map(r)?;
            }
            11 => {
                script_data_hash = Some(read_hash32(r)?);
            }
            13 => {
                collateral = r.read_array(read_tx_input)?;
            }
            14 => {
                required_signers = r.read_array(|r| {
                    let h28 = read_hash28(r)?;
                    Ok(h28.to_hash32_padded())
                })?;
            }
            15 => {
                // Haskell `Network` DecCBOR: `decodeWord8` + `word8ToNetwork` (0 or 1 only).
                network_id = Some(crate::decode::helpers::read_network_id(r)?);
            }
            16 => {
                // collateral_return: a post-Alonzo output (map or legacy array).
                // Capture raw_cbor to match Conway (#857): collateral_return is a
                // TransactionOutput subject to the same raw_cbor-dependent size checks.
                collateral_return = Some(read_babbage_tx_output_with_raw(r)?);
            }
            17 => {
                // total_collateral: coin
                total_collateral = Some(Lovelace(r.read_uint()?));
            }
            18 => {
                // reference_inputs: [* transaction_input]
                reference_inputs = r.read_array(read_tx_input)?;
            }
            _ => {
                // Unknown/out-of-era tx-body key — HARD REJECT, per upstream
                // Babbage SparseKeyed bodyFields catch-all (invalidField n ->
                // cborError). Babbage knows {0..9,11,13..18}; keys 10,12 are
                // NOT valid and are rejected here. See #31-E.
                return Err(SerializationError::CborDecode(format!(
                    "Babbage tx body: unknown/invalid key {key}"
                )));
            }
        }
    }

    // Haskell `decodeSparse` required-key check (cardano-ledger-binary `Coders.hs`
    // L552-559, `unusedRequiredKeys` L642-653): keys 0 (inputs), 1 (outputs) and 2
    // (fee) must be present, no decoder-version gate. See #1345.
    crate::decode::helpers::require_body_keys(
        "Babbage tx body",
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
        collateral_return,
        total_collateral,
        reference_inputs,
        update,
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
    })
}

fn read_tx_input(r: &mut Reader<'_>) -> Result<TransactionInput, SerializationError> {
    // Haskell `TxIn`: `decodeRecordNamed "TxIn" (const 2)`, identical in every era.
    crate::decode::era_conway::read_tx_input(r)
}

/// Read a Babbage mint map `{ policy_id => { asset_name => signed_int } }`.
///
/// Applies the same pre-Conway zero-pruning semantics as Alonzo's `read_mint_map`:
///
/// ```haskell
/// -- Haskell: decodeWithPrunning (pre-v9) = pruneZeroMultiAsset . MultiAsset <$> ...
/// -- pruneZeroMultiAsset = filterMultiAsset (\_ _ -> (/= 0))
/// ```
///
/// Zero-quantity assets MUST be dropped (and any policy whose entire asset map
/// becomes empty is dropped too).  Keeping zeros inflates `txInfoMint` in Plutus
/// V2 script contexts, causing spurious budget exhaustion (#730/#745).
fn read_babbage_mint_map(
    r: &mut Reader<'_>,
) -> Result<
    BTreeMap<dugite_primitives::hash::Hash28, BTreeMap<dugite_primitives::value::AssetName, i64>>,
    SerializationError,
> {
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::value::AssetName;
    // Both the outer policy map and inner asset maps may be definite or
    // indefinite-length. Use read_map() which handles both transparently.
    let entries = r.read_map(
        |r| {
            let policy_bytes = r.read_bytes()?;
            Hash28::try_from(policy_bytes).map_err(|_| SerializationError::InvalidLength {
                expected: 28,
                got: policy_bytes.len(),
            })
        },
        |r| {
            let asset_entries = r.read_map(
                |r| {
                    let name_bytes = r.read_bytes_vec()?;
                    AssetName::new(name_bytes).map_err(|_| {
                        SerializationError::CborDecode("mint: asset name too long".into())
                    })
                },
                |r| crate::decode::helpers::mint_amount(r),
            )?;
            let mut assets = BTreeMap::new();
            for (k, v) in asset_entries {
                assets.insert(k, v);
            }
            Ok(assets)
        },
    )?;
    // Pre-v9 pruning: drop zero-quantity assets and empty policies.
    // Mirrors era_alonzo::read_mint_map and Haskell `decodeWithPrunning`.
    // `pruneZeroMultiAsset . MultiAsset <$> decodeMap ..` (cardano-ledger 95b369053fd3
    // `eras/mary/impl/src/Cardano/Ledger/Mary/Value.hs` L345-346): the policy map is built
    // FIRST (a repeated policy keeps its LAST entry), THEN pruned. Pruning each entry before
    // the last-wins insert kept `{P:{a:5}}` from `{P:{a:5}, P:{a:0}}` or `{P:{a:5}, P:{}}`,
    // where Haskell drops P.
    let pruned = crate::decode::era_alonzo::prune_zero_multi_asset(entries.into_iter().collect());
    crate::decode::helpers::check_multiasset_small_enough(&pruned)?;
    Ok(pruned)
}

// ============================================================================
// Transaction output decoder (Babbage: legacy array OR post-Alonzo map)
// ============================================================================

/// Detect whether the current CBOR value is a Babbage map-form output or legacy array.
///
/// A Babbage output is either:
/// - Legacy array: `[address_bytes, value]` or `[address_bytes, value, datum_hash]`
/// - Map form: `{ 0 => address_bytes, 1 => value, ? 2 => datum_option, ? 3 => script_ref }`
///
/// The discriminator is the CBOR major type: Array = legacy, Map = post-Alonzo.
fn read_babbage_tx_output(r: &mut Reader<'_>) -> Result<TransactionOutput, SerializationError> {
    // Haskell `decodeBabbageTxOut` (`Babbage/TxOut.hs`) peeks the token type:
    // `TypeMapLenIndef | TypeMapLen -> decodeTxOut` (SparseKeyed), anything else
    // `oldTxOut` (`decodeListLenOrIndef`). cborg reports a `0xbb` (8-byte length) map
    // head as `TypeMapLen64`, which is not matched, so it fails in `oldTxOut`.
    let ty = r.peek_major()?;
    match ty {
        Type::Array | Type::ArrayIndef => {
            // Legacy Shelley-style: [address, value] or [address, value, datum_hash]
            read_babbage_legacy_output(r)
        }
        Type::Map | Type::MapIndef if r.peek_byte() != Some(0xbb) => {
            // Post-Alonzo map: {0: address, 1: value, 2: datum_option, 3: script_ref}
            read_babbage_map_output(r)
        }
        other => Err(SerializationError::CborDecode(format!(
            "babbage tx_out: expected array or map, got {other}"
        ))),
    }
}

/// Read a Babbage `transaction_output` from the reader and capture its original
/// CBOR bytes in `raw_cbor`.
///
/// Wraps [`read_babbage_tx_output`] with [`KeepRaw::parse_with`] so Babbage outputs
/// carry the exact wire bytes they were decoded from, matching the Conway path's
/// `read_babbage_tx_output_with_raw`. Without this, every Babbage output (and
/// collateral return) reached the ledger with `raw_cbor == None`, forcing
/// `raw_cbor`-dependent paths onto a re-encode fallback. See issue #857.
fn read_babbage_tx_output_with_raw(
    r: &mut Reader<'_>,
) -> Result<TransactionOutput, SerializationError> {
    let raw = KeepRaw::parse_with(r, read_babbage_tx_output)?;
    let mut output = raw.value;
    output.raw_cbor = Some(raw.raw.to_vec());
    Ok(output)
}

fn read_babbage_legacy_output(r: &mut Reader<'_>) -> Result<TransactionOutput, SerializationError> {
    // Haskell `oldTxOut`: `decodeListLenOrIndef`; definite 2 or 3, or an indefinite
    // array of 2 or 3 elements closed by a break.
    let arr_len = r.read_array_header()?;
    if !matches!(arr_len, Some(2) | Some(3) | None) {
        return Err(SerializationError::CborDecode(format!(
            "babbage legacy tx_out: expected array(2) or array(3), got {arr_len:?}"
        )));
    }

    let addr_bytes = r.read_bytes_vec()?;
    let address = r
        .decode_address(&addr_bytes)
        .map_err(|e| SerializationError::InvalidData(format!("babbage output address: {e}")))?;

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

/// Read the Babbage/Conway post-Alonzo map-form output.
///
/// ```text
/// post_alonzo_transaction_output = {
///   0 : address,
///   1 : value,
///   ? 2 : datum_option,   ; DatumHash or InlineDatum
///   ? 3 : script_ref,     ; tag(24) bytes(script_cbor)
/// }
/// ```
///
/// **Unknown keys are HARD-REJECTED** (issue #1013's sweep — the SAME defect
/// class as the `ProtocolParamUpdate` decoder, found by checking every other
/// sparse-keyed decoder in this crate). Oracle-verified against
/// `IntersectMBO/cardano-ledger` at pinned commit
/// `4849c13d6f70e5ab46add9af6e0ec5c537b61f69`,
/// `eras/babbage/impl/src/Cardano/Ledger/Babbage/TxOut.hs:606-659`:
/// `decodeTxOut` is `SparseKeyed`/`decodeSparseKeyed` (both branches, same
/// `natVersion @12` combinator split as `PParamsUpdate`) with
/// `bodyFields n = invalidField n` / `decoderByKey _ -> Nothing` for any key
/// outside 0-3, and `requiredFields = [(0, "addr")]` — key 0 is mandatory,
/// which dugite already enforces below. `type TxOut ConwayEra = BabbageTxOut
/// ConwayEra` and `type TxOut DijkstraEra = BabbageTxOut DijkstraEra`
/// (`Conway/TxOut.hs`, `Dijkstra/TxOut.hs`) — Conway and Dijkstra reuse this
/// exact decoder verbatim, so no era gating is needed here (unlike PPU): the
/// key set 0-3 is identical Babbage through Dijkstra. This is reachable by
/// EVERY post-Alonzo transaction output, not just governance transactions —
/// more reachable than the PPU bug this issue was filed for.
///
/// Routed through `for_each_field_entry` (issue #1012's primitive) rather
/// than the hand-rolled definite/indefinite loop this function used to carry
/// — the duplicated loop is exactly the "N-copies trap" this codebase tracks;
/// this also picks up duplicate-key rejection for free (Haskell's
/// `Set Word`-tracked `SparseKeyed`/`decodeSparseKeyed` reject a repeated key
/// too, un-gated by protocol version).
fn read_babbage_map_output(r: &mut Reader<'_>) -> Result<TransactionOutput, SerializationError> {
    let mut address: Option<Address> = None;
    let mut value: Option<dugite_primitives::value::Value> = None;
    let mut datum = OutputDatum::None;
    let mut script_ref: Option<ScriptRef> = None;

    r.for_each_field_entry(|r, key| {
        match key {
            0 => {
                let addr_bytes = r.read_bytes_vec()?;
                address = Some(r.decode_address(&addr_bytes).map_err(|e| {
                    SerializationError::InvalidData(format!("babbage map output address: {e}"))
                })?);
            }
            1 => {
                value = Some(read_value(r)?);
            }
            2 => {
                // datum_option = [0, bytes(32)]  ; DatumHash
                //              / [1, tag(24) bytes] ; InlineDatum
                datum = read_datum_option(r)?;
            }
            3 => {
                // script_ref: tag(24) bytes(script_cbor)
                // script_cbor = [type, script_bytes]
                script_ref = Some(read_script_ref(r)?);
            }
            _ => {
                return Err(SerializationError::CborDecode(format!(
                    "post_alonzo_transaction_output: unknown/invalid key {key}"
                )));
            }
        }
        Ok(())
    })?;

    let address = address.ok_or_else(|| {
        SerializationError::CborDecode("babbage map output: missing address (key 0)".into())
    })?;

    // `requiredFields = [(0, "addr"), (1, "val")]` (`Babbage/TxOut.hs:672-675`).
    let value = value.ok_or_else(|| {
        SerializationError::CborDecode("babbage map output: missing value (key 1)".into())
    })?;

    Ok(TransactionOutput {
        address,
        value,
        datum,
        script_ref,
        is_legacy: false,
        raw_cbor: None,
    })
}

/// Read a datum option: `[0, hash32] | [1, tag(24) bytes]`.
fn read_datum_option(r: &mut Reader<'_>) -> Result<OutputDatum, SerializationError> {
    // Haskell `Datum` is `Summands "Datum"` (`decodeRecordSum`): definite or indefinite.
    let indef = r.read_record_header("datum_option", 2)?;
    let disc = r.read_uint()?;
    let out = match disc {
        0 => {
            // DatumHash: bytes(32)
            OutputDatum::DatumHash(read_hash32(r)?)
        }
        1 => {
            // InlineDatum: tag(24) bytes containing PlutusData CBOR
            let inner_bytes = r.read_embedded_cbor_bytes()?.to_vec();
            // Parse the PlutusData from the inner bytes
            let mut inner_r = Reader::new(&inner_bytes);
            let data = read_plutus_data(&mut inner_r)?;
            // Haskell `decodeBinaryData` -> `decodeFull'`: exactly one PlutusData value.
            inner_r.expect_end("inline datum")?;
            OutputDatum::InlineDatum {
                data,
                raw_cbor: Some(inner_bytes),
            }
        }
        other => {
            return Err(SerializationError::CborDecode(format!(
                "datum_option: unknown discriminator {other}"
            )));
        }
    };
    r.close_record(indef)?;
    Ok(out)
}

/// Read a script reference: `tag(24) bytes([type, script_bytes])`.
///
/// The script_cbor inside tag(24) is `[type, payload_bytes]` where:
/// - type 0 = NativeScript
/// - type 1 = PlutusV1
/// - type 2 = PlutusV2
/// - type 3 / 4 = PlutusV3 / PlutusV4: refused, Babbage has neither language
fn read_script_ref(r: &mut Reader<'_>) -> Result<ScriptRef, SerializationError> {
    let inner_bytes = r.read_embedded_cbor_bytes()?.to_vec();
    let mut inner_r = Reader::new(&inner_bytes);
    // Haskell `Script` is `Summands "AlonzoScript"` (`decodeRecordSum`): the inner
    // `[type, script]` array may be definite or indefinite.
    let indef = inner_r.read_record_header("script_ref", 2)?;
    let script_type = inner_r.read_uint()?;
    let out = match script_type {
        // NativeScript — the value is the native script CBOR itself, read in place.
        // Its exact bytes are kept: they are the script's `MemoBytes`.
        0 => {
            let kept = KeepRaw::parse_with(&mut inner_r, |r| {
                crate::decode::era_alonzo::read_native_script_from_cbor(r, Era::Babbage)
            })?;
            ScriptRef::NativeScript {
                raw_cbor: Some(kept.raw.to_vec()),
                script: kept.value,
            }
        }
        1 => ScriptRef::PlutusV1(inner_r.read_bytes_vec()?),
        2 => ScriptRef::PlutusV2(inner_r.read_bytes_vec()?),
        // Babbage has no PlutusV3 or PlutusV4: a DECODE failure, at every Babbage protocol
        // version. cardano-ledger 95b369053fd3: `decodeScript` maps tags 3 and 4 to
        // `decodePlutusScript SPlutusV3`/`SPlutusV4` (`Alonzo/Scripts.hs:737-743`), which
        // reads the bytes and then calls the era's `mkPlutusScript` (`:695-702`). Babbage's
        // accepts V1 and V2 only (`Babbage/Scripts.hs:63-69`, `eraMaxLanguage = PlutusV2`,
        // `slang -> eraUnsupportedLanguage @BabbageEra slang`), which is `fail "<lang> isn't
        // supported in the Babbage era"` (`Alonzo/Scripts.hs:775-778`).
        3 | 4 => {
            inner_r.read_bytes_vec()?;
            let name = if script_type == 3 {
                "PlutusV3"
            } else {
                "PlutusV4"
            };
            return Err(SerializationError::CborDecode(format!(
                "script_ref: {name} isn't supported in the Babbage era"
            )));
        }
        other => {
            return Err(SerializationError::CborDecode(format!(
                "script_ref: unknown type {other}"
            )));
        }
    };
    inner_r.close_record(indef)?;
    // Haskell `decodeCIC` -> `decodeFullAnnotator`: no bytes may follow the script.
    inner_r.expect_end("script_ref")?;
    Ok(out)
}

// ============================================================================
// Witness set decoder
// ============================================================================

/// Decode a Babbage witness set.
///
/// Extends Alonzo with key 6 (plutus_v2_scripts).
fn decode_babbage_witness_set(
    r: &mut Reader<'_>,
) -> Result<TransactionWitnessSet, SerializationError> {
    let mut vkey_witnesses: Vec<VKeyWitness> = Vec::new();
    let mut native_scripts = Vec::new();
    let mut bootstrap_witnesses = Vec::new();
    let mut plutus_v1_scripts: Vec<Vec<u8>> = Vec::new();
    let mut plutus_v2_scripts: Vec<Vec<u8>> = Vec::new();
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
        crate::decode::helpers::mark_witness_set_key(&mut seen_keys, key, Era::Babbage)?;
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
                native_scripts = r.read_array(|r| {
                    crate::decode::era_alonzo::read_native_script_from_cbor(r, Era::Babbage)
                })?;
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
            3 => {
                plutus_v1_scripts = r.read_array(|r| r.read_bytes_vec())?;
            }
            4 => {
                let pd_start = r.position();
                let items = r.read_array(|r| read_plutus_data(r))?;
                raw_plutus_data = Some(r.slice_from(pd_start).to_vec());
                plutus_data = items;
            }
            5 => {
                let rd_start = r.position();
                let items = r.read_array(|r| read_babbage_redeemer(r))?;
                raw_redeemers = Some(r.slice_from(rd_start).to_vec());
                // Haskell Map.fromList semantics: duplicate (tag, index)
                // entries collapse, last wins (#753). Raw bytes above keep
                // the duplicates for script-integrity hashing.
                redeemers = crate::decode::helpers::dedup_redeemers_last_wins(items);
            }
            6 => {
                // plutus_v2_scripts (Babbage+)
                plutus_v2_scripts = r.read_array(|r| r.read_bytes_vec())?;
            }
            7 => crate::decode::helpers::read_no_plutus_scripts(r, key, Era::Babbage)?,
            _ => {
                // Haskell cardano-ledger decodes the witness set via SparseKeyed
                // with field-picker `txWitnessField n = invalidField n`, so an
                // unknown map key hard-fails the decode (invalidField -> Invalid n
                // -> invalidKey -> cborError). Not version-gated — reject in every
                // era. Mirror that strictness here instead of silently skipping.
                return Err(SerializationError::CborDecode(format!(
                    "witness set: unknown key {key}"
                )));
            }
        }
    }

    crate::decode::helpers::collapse_address_witnesses(
        dugite_primitives::era::Era::Babbage,
        &mut vkey_witnesses,
        &mut bootstrap_witnesses,
    )?;

    Ok(TransactionWitnessSet {
        vkey_witnesses,
        native_scripts,
        bootstrap_witnesses,
        plutus_v1_scripts,
        plutus_v2_scripts,
        plutus_v3_scripts: Vec::new(),
        plutus_v4_scripts: Vec::new(),
        plutus_data,
        redeemers,
        raw_redeemers_cbor: raw_redeemers,
        raw_plutus_data_cbor: raw_plutus_data,
        original_script_data_hash: None,
    })
}

fn read_babbage_redeemer(r: &mut Reader<'_>) -> Result<Redeemer, SerializationError> {
    // Babbage redeemers are same as Alonzo: [tag, index, data, ex_units]
    // Haskell `decodeRecordNamed "Redeemer" (const 4)`.
    let indef = r.read_record_header("babbage redeemer", 4)?;
    let tag_u = r.read_uint()?;
    let tag = match tag_u {
        0 => RedeemerTag::Spend,
        1 => RedeemerTag::Mint,
        2 => RedeemerTag::Cert,
        3 => RedeemerTag::Reward,
        other => {
            return Err(SerializationError::CborDecode(format!(
                "babbage redeemer tag: unknown {other}"
            )));
        }
    };
    // `AsIx` is a `Word32` (`decodeWord32`, range-checked).
    let index = crate::decode::helpers::read_word32(r)? as u32;
    let data = read_plutus_data(r)?;
    // `ExUnits` is `RecD` (the immediate-break form below decoder version 12).
    let ex_units = crate::decode::era_conway::read_ex_units(r)?;
    r.close_record(indef)?;
    Ok(Redeemer {
        tag,
        index,
        data,
        ex_units,
    })
}

// ============================================================================
// Standalone tx decoder (Babbage era)
// ============================================================================

/// Reconstruct the full wire-format CBOR for an Alonzo+ tx decoded from a block.
///
/// Alonzo/Babbage/Conway blocks store `[body, wits, is_valid, aux]` as SEPARATE
/// arrays within the block envelope.  The block decoders do not materialise the
/// full per-tx CBOR slice.  This function reassembles it so that
/// `Transaction.raw_cbor` has a byte-length equal to the on-wire tx size, which
/// `apply.rs` uses as `tx_size` for fee-minimum calculations.
///
/// Haskell: `toCBORForSizeComputation` (Alonzo+) = `array(3)[body, wits, aux]`
/// (the 3-element encoding without `is_valid`).  The canonical wire form is
/// `array(4)[body, wits, is_valid, aux]`.  `fee_tx_size()` in scripts.rs
/// detects `0x84` and subtracts 1, yielding the Haskell-compatible fee size.
///
/// Reconstruction (byte-exact):
/// ```text
/// [0x84]  raw_body  raw_witness  (0xF5|0xF4)  (aux_raw | 0xF6)
/// ```
pub(crate) fn reconstruct_alonzo_plus_tx_raw_cbor(
    raw_body: &[u8],
    raw_witness: &[u8],
    is_valid: bool,
    auxiliary_data: Option<&dugite_primitives::transaction::AuxiliaryData>,
) -> Vec<u8> {
    let is_valid_byte: u8 = if is_valid { 0xF5 } else { 0xF4 };
    let aux_bytes: &[u8] = match auxiliary_data {
        Some(aux) => aux.raw_cbor.as_deref().unwrap_or(&[0xF6]),
        None => &[0xF6],
    };
    let mut out = Vec::with_capacity(1 + raw_body.len() + raw_witness.len() + 1 + aux_bytes.len());
    out.push(0x84); // array(4)
    out.extend_from_slice(raw_body);
    out.extend_from_slice(raw_witness);
    out.push(is_valid_byte);
    out.extend_from_slice(aux_bytes);
    out
}

/// Decode a standalone Babbage-era transaction from raw CBOR bytes.
///
/// The standalone tx format is `[body_map, witness_set_map, is_valid_bool, aux_data]`.
///
/// The transaction hash is `blake2b_256(raw_body_cbor)`.
pub(crate) fn decode_babbage_tx_standalone(cbor: &[u8]) -> Result<Transaction, SerializationError> {
    use crate::decode::era_alonzo::decode_alonzo_auxiliary_data;

    let mut r = Reader::for_era(cbor, Era::Babbage);

    // tx = [body, witness_set, is_valid, aux_data]
    //
    // Haskell `AlonzoTx` (`Alonzo/Tx.hs:541`): `decodeRecordNamed "AlonzoTx" fst`, the
    // `isValid` flag optional (a bool after the witnesses is the flag, anything else means it
    // was omitted), so the record is 3 or 4 elements, definite or indefinite.
    let tx_len = r.read_array_header()?;
    if !matches!(tx_len, Some(3) | Some(4) | None) {
        return Err(SerializationError::CborDecode(format!(
            "babbage tx: expected array(3) or array(4), got {tx_len:?}"
        )));
    }

    // 1. Body — capture raw bytes for hash computation
    let body_raw = KeepRaw::parse_with(&mut r, |r| decode_babbage_tx_body(r))?;
    let raw_body_cbor = body_raw.raw.to_vec();
    let tx_hash = blake2b_256(&raw_body_cbor);
    let body = body_raw.value;

    // 2. Witness set
    let ws_raw = KeepRaw::parse_with(&mut r, |r| decode_babbage_witness_set(r))?;
    let raw_witness_cbor = ws_raw.raw.to_vec();
    let witness_set = ws_raw.value;

    // 3. is_valid bool (optional on the wire, see above)
    let (flag_supplied, is_valid) = if r.peek_major()? == Type::Bool {
        (true, r.read_bool()?)
    } else {
        (false, true)
    };

    // 4. Auxiliary data (null or a value)
    let auxiliary_data = {
        let ty = r.peek_major()?;
        if ty == Type::Null {
            r.read_null()?;
            None
        } else {
            Some(decode_alonzo_auxiliary_data(&mut r, Era::Babbage)?)
        }
    };
    r.close_sum_record(tx_len, if flag_supplied { 4 } else { 3 })?;
    // A standalone transaction is a GenTx payload: Haskell decodes it with
    // `unwrapCBORinCBOR` (Shelley `FromCBOR (GenTx ...)`), which refuses leftover bytes.
    r.expect_full("transaction")?;

    Ok(Transaction {
        hash: tx_hash,
        era: Era::Babbage,
        body,
        witness_set,
        is_valid,
        auxiliary_data,
        raw_cbor: Some(cbor.to_vec()),
        raw_body_cbor: Some(raw_body_cbor),
        raw_witness_cbor: Some(raw_witness_cbor),
    })
}

/// Decode a single Babbage `transaction_output` CBOR value.
///
/// Babbage outputs are either a legacy 2-or-3-element array or the
/// post-Alonzo `{ 0: addr, 1: value, ? 2: datum_option, ? 3: script_ref }`
/// map. The decoder accepts either form.
///
/// Used by [`crate::decode::decode_transaction_output`] (Babbage dispatch)
/// and by `dugite-uplc`'s phase-2 evaluator to decode resolved-UTxO CBOR
/// pairs.
pub(crate) fn decode_babbage_tx_output_standalone(
    cbor: &[u8],
) -> Result<TransactionOutput, SerializationError> {
    // Re-decoding an output the ledger already holds: lenient addresses, whatever era it
    // was created in.
    let mut r = Reader::new(cbor).with_lenient_addresses();
    let raw = KeepRaw::parse_with(&mut r, read_babbage_tx_output)?;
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
    use crate::decode::reader::Reader;
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::blake2b_256;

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

    #[allow(dead_code)]
    fn cbor_null() -> Vec<u8> {
        vec![0xf6]
    }

    /// Build a minimal Babbage block inner CBOR.
    fn make_babbage_block(n_txs: usize) -> Vec<u8> {
        // vrf_result = [output(64), proof(80)]
        let vrf_out = cbor_bytes(&[0u8; 64]);
        let vrf_proof = cbor_bytes(&[0u8; 80]);
        let vrf_result = cbor_arr(&[&vrf_out, &vrf_proof]);

        // operational_cert = [hot_vkey(32), seq_num, kes_period, sigma(64)]
        let op_cert = cbor_arr(&[
            &cbor_bytes(&[0x10u8; 32]), // hot_vkey
            &cbor_uint(0),              // seq_num
            &cbor_uint(0),              // kes_period
            &cbor_bytes(&[0x11u8; 64]), // sigma
        ]);

        // protocol_version = [6, 0]
        let proto_ver = cbor_arr(&[&cbor_uint(6), &cbor_uint(0)]);

        // header_body = array(10)
        let mut hb = vec![0x8a]; // array(10)
        hb.extend(cbor_uint(100)); // block_number
        hb.extend(cbor_uint(777777)); // slot
        hb.extend(cbor_bytes(&[0xcc; 32])); // prev_hash
        hb.extend(cbor_bytes(&[0x01; 32])); // issuer_vkey
        hb.extend(cbor_bytes(&[0x02; 32])); // vrf_vkey
        hb.extend(&vrf_result); // vrf_result
        hb.extend(cbor_uint(0)); // body_size
        hb.extend(cbor_bytes(&[0x00; 32])); // body_hash
        hb.extend(&op_cert); // operational_cert
        hb.extend(&proto_ver); // protocol_version

        let kes_sig = cbor_bytes(&[0x05; 448]);
        let mut header = vec![0x82];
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
            tb.push(0x80);
            tb.extend(cbor_uint(1));
            tb.push(0x80);
            tb.extend(cbor_uint(2));
            tb.extend(cbor_uint(1_000_000));
            tx_bodies_v.extend(&tb);
            tx_witnesses_v.push(0xa0); // empty witness set {}
        }

        let aux_data = vec![0xa0]; // {}
        let invalid_txs = vec![0x80]; // []

        // block = array(5)
        let mut block = vec![0x85];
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
    fn babbage_empty_block_decodes() {
        let cbor = make_babbage_block(0);
        let block = decode_babbage_block(&cbor).unwrap();
        assert_eq!(block.era, Era::Babbage);
        assert_eq!(block.transactions.len(), 0);
        assert_eq!(block.header.slot.0, 777777);
        assert_eq!(block.header.block_number.0, 100);
    }

    #[test]
    fn babbage_header_has_promoted_opcert() {
        let cbor = make_babbage_block(0);
        let block = decode_babbage_block(&cbor).unwrap();
        assert_eq!(block.header.operational_cert.hot_vkey, vec![0x10u8; 32]);
        assert_eq!(block.header.operational_cert.sequence_number, 0);
    }

    #[test]
    fn babbage_header_hash_blake2b256() {
        let cbor = make_babbage_block(0);
        let block = decode_babbage_block(&cbor).unwrap();
        let mut r = Reader::new(&cbor);
        r.read_array_header().unwrap();
        let header_start = r.position();
        r.skip().unwrap();
        let header_bytes = r.slice_from(header_start);
        assert_eq!(block.header.header_hash, blake2b_256(header_bytes));
    }

    #[test]
    fn babbage_tx_hash_blake2b256() {
        let cbor = make_babbage_block(1);
        let block = decode_babbage_block(&cbor).unwrap();
        let mut r = Reader::new(&cbor);
        r.read_array_header().unwrap();
        r.skip().unwrap();
        r.read_array_header().unwrap();
        let body_start = r.position();
        r.skip().unwrap();
        let body_bytes = r.slice_from(body_start);
        assert_eq!(block.transactions[0].hash, blake2b_256(body_bytes));
    }

    #[test]
    fn babbage_invalid_tx_marked() {
        let mut cbor = make_babbage_block(2);
        // Replace last byte (0x80 = empty invalid_txs) with array(1)[0]
        let pos = cbor.len() - 1;
        assert_eq!(cbor[pos], 0x80);
        cbor.pop();
        cbor.push(0x81); // array(1)
        cbor.push(0x00); // uint(0)
        let block = decode_babbage_block(&cbor).unwrap();
        assert!(!block.transactions[0].is_valid);
        assert!(block.transactions[1].is_valid);
    }

    #[test]
    fn babbage_vrf_result_stored_in_both_fields() {
        let cbor = make_babbage_block(0);
        let block = decode_babbage_block(&cbor).unwrap();
        // In Babbage, vrf_result.output holds the raw 64-byte output.
        assert_eq!(block.header.vrf_result.output, vec![0u8; 64]);
        // nonce_vrf_output = blake2b_256("N" || vrf_result.output), matching the cardano-ledger spec.
        let expected_nonce = {
            let mut tagged = b"N".to_vec();
            tagged.extend_from_slice(&[0u8; 64]);
            blake2b_256(&tagged).as_bytes().to_vec()
        };
        assert_eq!(block.header.nonce_vrf_output, expected_nonce);
        assert_eq!(
            block.header.nonce_vrf_output.len(),
            32,
            "nonce_vrf_output is 32 bytes (blake2b-256)"
        );
        // Babbage has no separate nonce VRF proof
        assert!(block.header.nonce_vrf_proof.is_empty());
    }

    #[test]
    fn babbage_reference_inputs_decoded() {
        // Build a tx body with reference_inputs (key 18)
        let tx_id = [0xbb; 32];
        let mut inp_cbor = vec![0x82]; // array(2)
        inp_cbor.extend(cbor_bytes(&tx_id));
        inp_cbor.extend(cbor_uint(0));
        let mut ref_arr = vec![0x81]; // array(1)
        ref_arr.extend(&inp_cbor);

        let mut tb = vec![0xa4]; // map(3)
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs [] (required key, #1345)
        tb.extend(cbor_uint(0));
        tb.push(0x80);
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(500_000));
        tb.extend(cbor_uint(18)); // reference_inputs key
        tb.extend(&ref_arr);

        let raw =
            KeepRaw::parse_with(&mut Reader::new(&tb), |r| decode_babbage_tx_body(r)).unwrap();
        assert_eq!(raw.value.reference_inputs.len(), 1);
        assert_eq!(
            raw.value.reference_inputs[0].transaction_id.as_bytes(),
            &tx_id
        );
    }

    // ── #31-E: Babbage unknown/out-of-era tx-body key rejection ─────────────
    // Babbage knows {0..9,11,13..18}; keys 10,12 and 19+ are NOT valid.

    /// Helper: minimal map(2) tx body {0:[], <key>:0} for unknown-key probes.
    fn babbage_body_with_extra_key(key: u64) -> Vec<u8> {
        let mut tb = vec![0xa2]; // map(2)
        tb.extend(cbor_uint(0));
        tb.push(0x80); // inputs []
        tb.extend(cbor_uint(key));
        tb.extend(cbor_uint(0)); // arbitrary value
        tb
    }

    #[test]
    fn babbage_body_key_10_rejected() {
        // Key 10 is NOT in the Babbage bodyFields domain — must be rejected.
        let tb = babbage_body_with_extra_key(10);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| decode_babbage_tx_body(r));
        assert!(
            result.is_err(),
            "Babbage tx-body key 10 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn babbage_body_key_12_rejected() {
        // Key 12 is NOT in the Babbage bodyFields domain — must be rejected.
        let tb = babbage_body_with_extra_key(12);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| decode_babbage_tx_body(r));
        assert!(
            result.is_err(),
            "Babbage tx-body key 12 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn babbage_body_key_19_rejected() {
        // Key 19 is above the Babbage bodyFields domain — must be rejected.
        let tb = babbage_body_with_extra_key(19);
        let result = KeepRaw::parse_with(&mut Reader::new(&tb), |r| decode_babbage_tx_body(r));
        assert!(
            result.is_err(),
            "Babbage tx-body key 19 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn babbage_body_key_18_accepted() {
        // Key 18 (reference_inputs) is the highest valid Babbage key.
        let tx_id = [0xbb; 32];
        let mut inp_cbor = vec![0x82]; // array(2)
        inp_cbor.extend(cbor_bytes(&tx_id));
        inp_cbor.extend(cbor_uint(0));
        let mut ref_arr = vec![0x81]; // array(1)
        ref_arr.extend(&inp_cbor);

        let mut tb = vec![0xa4]; // map(2)
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs [] (required key, #1345)
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(0)); // fee (required key, #1345)
        tb.extend(cbor_uint(0));
        tb.push(0x80); // inputs []
        tb.extend(cbor_uint(18));
        tb.extend(&ref_arr);

        let raw =
            KeepRaw::parse_with(&mut Reader::new(&tb), |r| decode_babbage_tx_body(r)).unwrap();
        assert_eq!(raw.value.reference_inputs.len(), 1);
    }

    #[test]
    fn babbage_accepts_keys_16_17_18() {
        // Cross-era discriminator: Babbage ACCEPTS keys 16/17/18 while Alonzo
        // rejects them (see era_alonzo::alonzo_rejects_babbage_keys_16_17_18).
        // 16: collateral_return (post-Alonzo map output {0:addr,1:coin}).
        let addr: Vec<u8> = {
            let mut v = vec![0x60]; // enterprise testnet header
            v.extend_from_slice(&[0u8; 28]);
            v
        };
        let mut cret = vec![0xa2]; // map(2)
        cret.extend(cbor_uint(0));
        cret.extend(cbor_bytes(&addr));
        cret.extend(cbor_uint(1));
        cret.extend(cbor_uint(1_000_000));

        // 18: reference_inputs [* tx_input]
        let mut inp = vec![0x82];
        inp.extend(cbor_bytes(&[0xbb; 32]));
        inp.extend(cbor_uint(0));
        let mut ref_arr = vec![0x81];
        ref_arr.extend(&inp);

        let mut tb = vec![0xa6]; // map(4): inputs + 16 + 17 + 18
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs [] (required key, #1345)
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(0)); // fee (required key, #1345)
        tb.extend(cbor_uint(0));
        tb.push(0x80); // inputs []
        tb.extend(cbor_uint(16));
        tb.extend(&cret);
        tb.extend(cbor_uint(17));
        tb.extend(cbor_uint(2_000_000)); // total_collateral
        tb.extend(cbor_uint(18));
        tb.extend(&ref_arr);

        let raw =
            KeepRaw::parse_with(&mut Reader::new(&tb), |r| decode_babbage_tx_body(r)).unwrap();
        assert!(raw.value.collateral_return.is_some());
        assert_eq!(raw.value.total_collateral, Some(Lovelace(2_000_000)));
        assert_eq!(raw.value.reference_inputs.len(), 1);
    }

    #[test]
    fn babbage_post_alonzo_map_output_decodes() {
        // Build a minimal post-Alonzo map output: {0: addr_bytes, 1: coin}
        // Use a testnet base address: 0x60 + 28 zero bytes for stake, 28 zero bytes for payment
        // Actually a simple enterprise address: 0x60 + 28 bytes (Shelley enterprise testnet)
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60]; // enterprise testnet header
            v.extend_from_slice(&[0u8; 28]); // payment key hash
            v
        };

        let mut out_map = vec![0xa2]; // map(2)
        out_map.extend(cbor_uint(0));
        out_map.extend(cbor_bytes(&addr_bytes));
        out_map.extend(cbor_uint(1));
        out_map.extend(cbor_uint(2_000_000)); // 2 ADA

        let mut r = Reader::new(&out_map);
        let out = read_babbage_tx_output(&mut r).unwrap();
        assert!(
            !out.is_legacy,
            "map-form output should have is_legacy=false"
        );
        assert_eq!(out.value.coin.0, 2_000_000);
    }

    #[test]
    fn babbage_legacy_array_output_decodes() {
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60]; // enterprise testnet header
            v.extend_from_slice(&[0u8; 28]);
            v
        };

        // Legacy: [addr_bytes, coin]
        let mut out_arr = vec![0x82]; // array(2)
        out_arr.extend(cbor_bytes(&addr_bytes));
        out_arr.extend(cbor_uint(3_000_000));

        let mut r = Reader::new(&out_arr);
        let out = read_babbage_tx_output(&mut r).unwrap();
        assert!(
            out.is_legacy,
            "array-form output should have is_legacy=true"
        );
        assert_eq!(out.value.coin.0, 3_000_000);
    }

    #[test]
    fn babbage_with_raw_captures_original_bytes_857() {
        // #857: pre-Conway output decode must populate `raw_cbor` with the ORIGINAL
        // wire bytes (not None, not a re-encode) so raw_cbor-dependent ledger paths
        // (Rule 5 min-UTxO size) see the exact encoding.
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60];
            v.extend_from_slice(&[0u8; 28]);
            v
        };
        let mut out_arr = vec![0x82]; // array(2)
        out_arr.extend(cbor_bytes(&addr_bytes));
        out_arr.extend(cbor_uint(3_000_000));

        let mut r = Reader::new(&out_arr);
        let out = read_babbage_tx_output_with_raw(&mut r).unwrap();
        assert_eq!(
            out.raw_cbor.as_deref(),
            Some(out_arr.as_slice()),
            "raw_cbor must hold the exact original output bytes"
        );
    }

    #[test]
    fn babbage_with_raw_preserves_noncanonical_uint_value_857() {
        // A VALID output whose coin value is encoded with a NON-MINIMAL uint
        // (0x1a 00 00 00 05 for 5, instead of the minimal 0x05) must round-trip its
        // ORIGINAL bytes through raw_cbor — proving the capture is the original span,
        // not a canonical re-encode (which would differ). This is the byte-exact
        // property the fix guarantees for downstream re-hash/size paths.
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60];
            v.extend_from_slice(&[0u8; 28]);
            v
        };
        let mut out_arr = vec![0x82]; // array(2)
        out_arr.extend(cbor_bytes(&addr_bytes));
        // Non-minimal encoding of 5 as a 4-byte uint: 0x1a 00000005.
        out_arr.extend_from_slice(&[0x1a, 0x00, 0x00, 0x00, 0x05]);

        let mut r = Reader::new(&out_arr);
        let out = read_babbage_tx_output_with_raw(&mut r).unwrap();
        assert_eq!(
            out.raw_cbor.as_deref(),
            Some(out_arr.as_slice()),
            "raw_cbor must preserve the non-minimal-uint bytes verbatim, not re-encode"
        );
        assert_eq!(out.value.coin.0, 5);
    }

    #[test]
    fn babbage_inline_datum_in_map_output() {
        // Build a map output with inline datum: {0: addr, 1: coin, 2: [1, tag(24) bytes]}
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60];
            v.extend_from_slice(&[0u8; 28]);
            v
        };

        // InlineDatum = [1, tag(24) bytes(datum_cbor)]
        // datum_cbor = uint(42) = 0x18 0x2a
        let datum_cbor = vec![0x18u8, 0x2a]; // uint(42)
        let mut inline_datum = vec![0x82]; // array(2)
        inline_datum.push(0x01); // discriminator 1 = InlineDatum
                                 // tag(24) bytes(datum_cbor)
        inline_datum.push(0xd8); // tag major=6, info=24
        inline_datum.push(0x18); // tag value = 24
        inline_datum.extend(cbor_bytes(&datum_cbor));

        let mut out_map = vec![0xa3]; // map(3)
        out_map.extend(cbor_uint(0));
        out_map.extend(cbor_bytes(&addr_bytes));
        out_map.extend(cbor_uint(1));
        out_map.extend(cbor_uint(1_000_000));
        out_map.extend(cbor_uint(2));
        out_map.extend(&inline_datum);

        let mut r = Reader::new(&out_map);
        let out = read_babbage_tx_output(&mut r).unwrap();
        match &out.datum {
            OutputDatum::InlineDatum { data, raw_cbor } => {
                assert_eq!(data, &PlutusData::Integer(num_bigint::BigInt::from(42u64)));
                assert!(raw_cbor.is_some());
            }
            other => panic!("expected InlineDatum, got {other:?}"),
        }
    }

    #[test]
    fn babbage_minimal_mode_skips_witnesses() {
        let cbor = make_babbage_block(1);
        let block = decode_babbage_block_minimal(&cbor).unwrap();
        assert!(block.transactions[0].witness_set.vkey_witnesses.is_empty());
    }

    /// Fix #744 — block-decoded Babbage tx must have raw_cbor populated so
    /// that compute_min_fee can use the correct wire size for the fee formula.
    ///
    /// Haskell: toCBORForSizeComputation (Alonzo+) = [body, wits, aux] — a
    /// 3-element array, i.e., the wire-format 4-element array minus the 1-byte
    /// is_valid bool.  We reconstruct raw_cbor as a 4-element array
    /// [0x84, body, wits, is_valid_byte, aux|0xF6] so that fee_tx_size()
    /// correctly subtracts 1 to get the Haskell fee-size.
    #[test]
    fn block_decoded_babbage_tx_has_raw_cbor() {
        let cbor = make_babbage_block(1);
        let block = decode_babbage_block(&cbor).unwrap();
        let tx = &block.transactions[0];

        // After Fix #744, raw_cbor must be Some.
        assert!(
            tx.raw_cbor.is_some(),
            "block-decoded Babbage tx must have raw_cbor populated for fee calculation"
        );

        let raw = tx.raw_cbor.as_ref().unwrap();
        // Must start with 0x84 (Alonzo+ 4-element array).
        assert_eq!(
            raw[0], 0x84,
            "Babbage tx raw_cbor must start with 0x84 (array-4)"
        );

        // The reconstructed size must match raw_body + raw_witness + 1 (is_valid) +
        // 1 (null aux) + 1 (array header) = raw_body.len() + raw_witness.len() + 3.
        let body_len = tx.raw_body_cbor.as_ref().map_or(0, |b| b.len());
        let witness_len = tx.raw_witness_cbor.as_ref().map_or(0, |b| b.len());
        // 1 (array header) + body + witness + 1 (is_valid) + 1 (null aux)
        let expected_len = 1 + body_len + witness_len + 1 + 1;
        assert_eq!(
            raw.len(),
            expected_len,
            "raw_cbor.len()={} expected={}  (body={body_len} witness={witness_len})",
            raw.len(),
            expected_len,
        );
    }

    // ── datum_option + script_ref ─────────────────────────────────────────

    #[test]
    fn datum_option_hash_form_decodes() {
        // [0, hash32]
        let mut data = vec![0x82];
        data.extend(cbor_uint(0));
        data.extend(cbor_bytes(&[0xDA; 32]));
        let mut r = Reader::new(&data);
        let d = read_datum_option(&mut r).unwrap();
        assert!(matches!(d, OutputDatum::DatumHash(_)));
    }

    #[test]
    fn datum_option_inline_form_decodes() {
        let datum_cbor = vec![0x18u8, 0x2a]; // uint(42)
        let mut data = vec![0x82];
        data.push(0x01); // disc 1
        data.push(0xd8);
        data.push(0x18); // tag(24)
        data.extend(cbor_bytes(&datum_cbor));
        let mut r = Reader::new(&data);
        let d = read_datum_option(&mut r).unwrap();
        match d {
            OutputDatum::InlineDatum { data, raw_cbor } => {
                assert_eq!(data, PlutusData::Integer(num_bigint::BigInt::from(42u64)));
                assert!(raw_cbor.is_some());
            }
            _ => panic!("expected InlineDatum"),
        }
    }

    #[test]
    fn datum_option_unknown_disc_rejected() {
        let data = [0x82, 0x05, 0x00];
        let mut r = Reader::new(&data);
        assert!(read_datum_option(&mut r).is_err());
    }

    #[test]
    fn datum_option_wrong_arity_rejected() {
        let data = [0x83, 0x00, 0x00, 0x00];
        let mut r = Reader::new(&data);
        assert!(read_datum_option(&mut r).is_err());
    }

    /// Build a tag(24)-wrapped script_ref CBOR.
    fn build_script_ref_cbor(script_type: u64, payload: &[u8]) -> Vec<u8> {
        // Build inner = [script_type, payload_bstr]
        let mut inner = vec![0x82];
        inner.extend(cbor_uint(script_type));
        inner.extend(cbor_bytes(payload));
        let mut out = vec![0xd8, 0x18];
        out.extend(cbor_bytes(&inner));
        out
    }

    #[test]
    fn script_ref_plutus_v1() {
        let cbor = build_script_ref_cbor(1, &[0xCA, 0xFE]);
        let mut r = Reader::new(&cbor);
        let sr = read_script_ref(&mut r).unwrap();
        assert!(matches!(sr, ScriptRef::PlutusV1(_)));
    }

    #[test]
    fn script_ref_plutus_v2() {
        let cbor = build_script_ref_cbor(2, &[0xDE, 0xAD]);
        let mut r = Reader::new(&cbor);
        let sr = read_script_ref(&mut r).unwrap();
        assert!(matches!(sr, ScriptRef::PlutusV2(_)));
    }

    /// Babbage's `mkPlutusScript` accepts V1 and V2 only (cardano-ledger 95b369053fd3
    /// `eras/babbage/impl/src/Cardano/Ledger/Babbage/Scripts.hs:63-69`), so a V3 or V4
    /// reference script fails to decode with `eraUnsupportedLanguage`'s text
    /// (`eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Scripts.hs:775-778`).
    #[test]
    fn script_ref_plutus_v3_and_v4_are_refused() {
        for (lang, name) in [(3, "PlutusV3"), (4, "PlutusV4")] {
            let cbor = build_script_ref_cbor(lang, &[0xBE, 0xEF]);
            let mut r = Reader::new(&cbor);
            let err = read_script_ref(&mut r).expect_err("Babbage has no V3/V4");
            assert!(
                err.to_string()
                    .contains(&format!("{name} isn't supported in the Babbage era")),
                "{err}"
            );
        }
    }

    #[test]
    fn script_ref_native_script() {
        // Inner = [0, native_script_cbor]
        // native_script = [5, slot] (InvalidHereafter)
        let mut inner = vec![0x82];
        inner.extend(cbor_uint(0));
        // inline native script (no bstr wrapper for type 0 — the function re-parses)
        let mut ns = vec![0x82];
        ns.extend(cbor_uint(5));
        ns.extend(cbor_uint(99));
        inner.extend(&ns);
        let mut out = vec![0xd8, 0x18];
        out.extend(cbor_bytes(&inner));
        let mut r = Reader::new(&out);
        let sr = read_script_ref(&mut r).unwrap();
        match sr {
            ScriptRef::NativeScript {
                script: dugite_primitives::transaction::NativeScript::InvalidHereafter(SlotNo(99)),
                raw_cbor: Some(raw),
            } => assert_eq!(raw, ns, "the script keeps its original bytes"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn script_ref_unknown_type_rejected() {
        let cbor = build_script_ref_cbor(99, &[]);
        let mut r = Reader::new(&cbor);
        assert!(read_script_ref(&mut r).is_err());
    }

    #[test]
    fn script_ref_wrong_inner_arity_rejected() {
        // tag(24) bstr containing array(3) — wrong arity
        let mut inner = vec![0x83];
        inner.extend(cbor_uint(0));
        inner.extend(cbor_uint(0));
        inner.extend(cbor_uint(0));
        let mut out = vec![0xd8, 0x18];
        out.extend(cbor_bytes(&inner));
        let mut r = Reader::new(&out);
        assert!(read_script_ref(&mut r).is_err());
    }

    // ── Babbage redeemer (separate function from Alonzo's) ────────────────

    #[test]
    fn babbage_redeemer_all_tags() {
        for (tag_u, expected) in [
            (0u64, RedeemerTag::Spend),
            (1, RedeemerTag::Mint),
            (2, RedeemerTag::Cert),
            (3, RedeemerTag::Reward),
        ] {
            let mut data = vec![0x84];
            data.extend(cbor_uint(tag_u));
            data.extend(cbor_uint(0));
            data.push(0x00);
            data.push(0x82);
            data.extend(cbor_uint(1));
            data.extend(cbor_uint(2));
            let mut r = Reader::new(&data);
            let red = read_babbage_redeemer(&mut r).unwrap();
            assert_eq!(red.tag, expected);
        }
    }

    #[test]
    fn babbage_redeemer_wrong_arity_rejected() {
        let data = [0x83, 0x00, 0x00, 0x00];
        let mut r = Reader::new(&data);
        assert!(read_babbage_redeemer(&mut r).is_err());
    }

    #[test]
    fn babbage_redeemer_unknown_tag_rejected() {
        let mut data = vec![0x84];
        data.extend(cbor_uint(99));
        data.extend(cbor_uint(0));
        data.push(0x00);
        data.push(0x82);
        data.push(0x00);
        data.push(0x00);
        let mut r = Reader::new(&data);
        assert!(read_babbage_redeemer(&mut r).is_err());
    }

    // ── Babbage witness set with plutus_v2 (key 6) + all keys ──────────────

    #[test]
    fn babbage_witness_set_plutus_v2_decoded() {
        // ws = {6: [bytes]}
        let mut ws = vec![0xa1];
        ws.extend(cbor_uint(6));
        ws.push(0x81);
        ws.extend(cbor_bytes(&[0x42, 0x42, 0x42]));
        let mut r = Reader::new(&ws);
        let result = decode_babbage_witness_set(&mut r).unwrap();
        assert_eq!(result.plutus_v2_scripts.len(), 1);
        assert_eq!(result.plutus_v2_scripts[0], vec![0x42; 3]);
    }

    #[test]
    fn babbage_witness_set_unknown_key_rejected() {
        // Haskell cardano-ledger SparseKeyed (txWitnessField n = invalidField n)
        // hard-fails an unknown witness-set map key. dugite must reject too.
        let mut ws = vec![0xa1];
        ws.extend(cbor_uint(99));
        ws.extend(cbor_uint(0));
        let mut r = Reader::new(&ws);
        let result = decode_babbage_witness_set(&mut r);
        assert!(
            matches!(result, Err(SerializationError::CborDecode(_))),
            "unknown witness-set key must be rejected, got {result:?}"
        );
    }

    // ── Babbage standalone tx ─────────────────────────────────────────────

    #[test]
    fn babbage_standalone_tx_decodes() {
        let mut tx = vec![0x84];
        // body
        tx.push(0xa3);
        tx.extend(cbor_uint(0));
        tx.push(0x80);
        tx.extend(cbor_uint(1));
        tx.push(0x80);
        tx.extend(cbor_uint(2));
        tx.extend(cbor_uint(700_000));
        // ws
        tx.push(0xa0);
        // is_valid
        tx.push(0xf5);
        // aux
        tx.push(0xf6);
        let decoded = decode_babbage_tx_standalone(&tx).unwrap();
        assert_eq!(decoded.era, Era::Babbage);
        assert_eq!(decoded.body.fee.0, 700_000);
        assert!(decoded.is_valid);
    }

    #[test]
    fn babbage_standalone_tx_invalid_marker() {
        let mut tx = vec![0x84];
        tx.push(0xa3);
        tx.extend(cbor_uint(0));
        tx.push(0x80);
        tx.extend(cbor_uint(1));
        tx.push(0x80);
        tx.extend(cbor_uint(2));
        tx.extend(cbor_uint(0));
        tx.push(0xa0);
        tx.push(0xf4); // is_valid = false
        tx.push(0xf6);
        let decoded = decode_babbage_tx_standalone(&tx).unwrap();
        assert!(!decoded.is_valid);
    }

    #[test]
    fn babbage_standalone_tx_rejects_wrong_arity() {
        // Haskell `AlonzoTx` is a 3- or 4-element record (the `isValid` flag is optional);
        // any other count fails `matchSize`.
        for cbor in [
            &[0x82, 0xa0, 0xa0][..],
            &[0x85, 0xa0, 0xa0, 0xf5, 0xf6, 0xf6][..],
        ] {
            assert!(decode_babbage_tx_standalone(cbor).is_err());
        }
    }

    #[test]
    fn babbage_standalone_tx_rejects_indefinite() {
        assert!(decode_babbage_tx_standalone(&[0x9f, 0xff]).is_err());
    }

    // ── Babbage mint map (i64 quantities) ─────────────────────────────────

    #[test]
    fn babbage_mint_map_negative_quantities() {
        // {policy => {asset => i64}}
        let mut mint = vec![0xa1];
        mint.extend(cbor_bytes(&[0xAA; 28])); // policy
        mint.push(0xa1);
        mint.extend(cbor_bytes(b"BURN"));
        mint.push(0x29); // -10 (major 1, val 9)
        let mut r = Reader::new(&mint);
        let result = read_babbage_mint_map(&mut r).unwrap();
        assert_eq!(result.len(), 1);
        let (_pol, assets) = result.iter().next().unwrap();
        let &qty = assets.values().next().unwrap();
        assert_eq!(qty, -10);
    }

    /// Fix #745 — Babbage mint decoder must prune zero-quantity assets.
    ///
    /// Haskell `decodeMultiAsset` (pre-v9) uses `decodeWithPrunning` =
    /// `pruneZeroMultiAsset . MultiAsset <$> ...` which filters out entries
    /// where `amount == 0`.  The Alonzo `read_mint_map` already does this
    /// (`v.retain(|_, amount| *amount != 0); if !v.is_empty() { ... }`).
    /// Babbage's `read_babbage_mint_map` was missing the same prune logic.
    ///
    /// Effect without fix: inflated txInfoMint → phase-2 budget exhaustion
    /// (confirmed 2 mainnet occurrences).  Worst case: wrong redeemer index
    /// mapping → CollectError → block fatal.
    #[test]
    fn babbage_mint_map_zero_quantity_pruned() {
        // {policy(0x11) -> {"" -> 0}}
        let mut mint = vec![0xa1u8];
        mint.push(0x58);
        mint.push(0x1c);
        mint.extend([0x11u8; 28]); // policy
        mint.push(0xa1); // inner map(1)
        mint.push(0x40); // asset name ""
        mint.push(0x00); // quantity = 0
        let mut r = Reader::new(&mint);
        let result = read_babbage_mint_map(&mut r).expect("decode");
        assert!(
            result.is_empty(),
            "zero-quantity Babbage mint entry must be pruned, got {result:?}"
        );
    }

    /// Fix #745 — partial prune: only the non-zero asset survives.
    #[test]
    fn babbage_mint_map_partial_zero_pruned() {
        // {policy(0x11) -> {"A" -> 5, "B" -> 0}}
        let mut mint = vec![0xa1u8];
        mint.push(0x58);
        mint.push(0x1c);
        mint.extend([0x11u8; 28]); // policy
        mint.push(0xa2); // inner map(2)
        mint.push(0x41);
        mint.push(b'A'); // asset name "A"
        mint.push(0x05); // quantity = 5
        mint.push(0x41);
        mint.push(b'B'); // asset name "B"
        mint.push(0x00); // quantity = 0  ← must be pruned
        let mut r = Reader::new(&mint);
        let result = read_babbage_mint_map(&mut r).expect("decode");
        assert_eq!(
            result.len(),
            1,
            "policy with mixed zero/nonzero assets survives"
        );
        let (_pol, assets) = result.iter().next().unwrap();
        assert_eq!(assets.len(), 1, "only non-zero asset survives");
        let &qty = assets.values().next().unwrap();
        assert_eq!(qty, 5i64);
    }

    /// Fix #745 — entire policy dropped when all assets are zero.
    #[test]
    fn babbage_mint_map_all_zero_policy_dropped() {
        // {policy1 -> {"A" -> 1}, policy2 -> {"X" -> 0}}
        let mut mint = vec![0xa2u8]; // map(2)
                                     // policy1 with nonzero asset
        mint.push(0x58);
        mint.push(0x1c);
        mint.extend([0x11u8; 28]);
        mint.push(0xa1); // inner map(1)
        mint.push(0x41);
        mint.push(b'A');
        mint.push(0x01); // qty = 1
                         // policy2 with zero asset → should be dropped
        mint.push(0x58);
        mint.push(0x1c);
        mint.extend([0x22u8; 28]);
        mint.push(0xa1); // inner map(1)
        mint.push(0x41);
        mint.push(b'X');
        mint.push(0x00); // qty = 0
        let mut r = Reader::new(&mint);
        let result = read_babbage_mint_map(&mut r).expect("decode");
        assert_eq!(
            result.len(),
            1,
            "policy with all-zero assets must be dropped"
        );
        let (pol, _) = result.iter().next().unwrap();
        assert_eq!(pol.as_bytes(), &[0x11u8; 28]);
    }

    // ── post-Alonzo map output with script_ref ────────────────────────────

    #[test]
    fn babbage_map_output_with_script_ref() {
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60];
            v.extend_from_slice(&[0u8; 28]);
            v
        };
        // {0: addr, 1: coin, 3: script_ref}
        let mut out = vec![0xa3];
        out.extend(cbor_uint(0));
        out.extend(cbor_bytes(&addr_bytes));
        out.extend(cbor_uint(1));
        out.extend(cbor_uint(1_000_000));
        out.extend(cbor_uint(3));
        out.extend(build_script_ref_cbor(2, &[0xAB])); // PlutusV2

        let mut r = Reader::new(&out);
        let decoded = read_babbage_tx_output(&mut r).unwrap();
        assert!(decoded.script_ref.is_some());
        assert!(matches!(
            decoded.script_ref.unwrap(),
            ScriptRef::PlutusV2(_)
        ));
    }

    /// Issue #1013's sweep finding: `post_alonzo_transaction_output` is
    /// SparseKeyed 0-3 in Haskell (`invalidField` catch-all, same shape as
    /// `ProtocolParamUpdate` — oracle-verified, see the `read_babbage_map_output`
    /// doc comment), so an unrecognized key must hard-reject. This is
    /// reachable by every post-Alonzo transaction output, not just
    /// governance transactions.
    #[test]
    fn babbage_map_output_unknown_key_rejected() {
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60];
            v.extend_from_slice(&[0u8; 28]);
            v
        };
        // {0: addr, 4: 0} — key 4 does not exist in BabbageTxOut.
        let mut out = vec![0xa2];
        out.extend(cbor_uint(0));
        out.extend(cbor_bytes(&addr_bytes));
        out.extend(cbor_uint(4));
        out.extend(cbor_uint(0));

        let mut r = Reader::new(&out);
        let result = read_babbage_tx_output(&mut r);
        assert!(
            matches!(result, Err(SerializationError::CborDecode(_))),
            "unknown babbage map-output key 4 must be rejected, got {result:?}"
        );
    }

    /// The `for_each_field_entry` migration (issue #1013 — replacing the
    /// hand-rolled definite/indefinite loop this function used to carry)
    /// picks up duplicate-key rejection for free; pin it so a future
    /// refactor cannot silently drop it.
    #[test]
    fn babbage_map_output_duplicate_key_rejected() {
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60];
            v.extend_from_slice(&[0u8; 28]);
            v
        };
        // {0: addr, 1: 5, 1: 7} — key 1 (value) twice.
        let mut out = vec![0xa3];
        out.extend(cbor_uint(0));
        out.extend(cbor_bytes(&addr_bytes));
        out.extend(cbor_uint(1));
        out.extend(cbor_uint(5));
        out.extend(cbor_uint(1));
        out.extend(cbor_uint(7));

        let mut r = Reader::new(&out);
        let result = read_babbage_tx_output(&mut r);
        assert!(
            matches!(result, Err(SerializationError::CborDecode(_))),
            "duplicate babbage map-output key 1 must be rejected, got {result:?}"
        );
    }

    #[test]
    fn babbage_legacy_output_with_datum_hash() {
        // Legacy 3-element output: [addr, coin, datum_hash32]
        let addr_bytes: Vec<u8> = {
            let mut v = vec![0x60];
            v.extend_from_slice(&[0u8; 28]);
            v
        };
        let mut out = vec![0x83]; // array(3)
        out.extend(cbor_bytes(&addr_bytes));
        out.extend(cbor_uint(5_000_000));
        out.extend(cbor_bytes(&[0x55; 32]));
        let mut r = Reader::new(&out);
        let decoded = read_babbage_legacy_output(&mut r).unwrap();
        assert!(matches!(decoded.datum, OutputDatum::DatumHash(_)));
        assert!(decoded.is_legacy);
    }

    // ── #1023: Babbage is the era immediately before Conway and shares its
    //    certificate decoder with Allegra/Mary/Alonzo via
    //    `era_alonzo::read_alonzo_cert_inner` (see the key-4 arm of
    //    `decode_babbage_tx_body` above) — this is the sharpest edge case
    //    for the era boundary, since a Babbage->Conway hard-fork replay
    //    crosses it directly. Full tx-body-level (not just isolated
    //    cert-reader) proof that MIR/GenesisKeyDelegation still decode here,
    //    unchanged by the Conway-only fix.

    #[test]
    fn babbage_tx_body_with_genesis_key_delegation_cert_still_decodes() {
        let mut cert = vec![0x84]; // array(4)
        cert.extend(cbor_uint(5));
        cert.extend(cbor_bytes(&[0x01; 28]));
        cert.extend(cbor_bytes(&[0x02; 28]));
        cert.extend(cbor_bytes(&[0x03; 32]));
        let mut certs_arr = vec![0x81]; // array(1)
        certs_arr.extend(&cert);

        let mut tb = vec![0xa4]; // map(2): inputs + certificates
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs [] (required key, #1345)
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(0)); // fee (required key, #1345)
        tb.extend(cbor_uint(0));
        tb.push(0x80); // inputs []
        tb.extend(cbor_uint(4));
        tb.extend(&certs_arr);

        let raw = KeepRaw::parse_with(&mut Reader::new(&tb), |r| decode_babbage_tx_body(r))
            .expect("Babbage tx body with GenesisKeyDelegation cert must still decode");
        assert_eq!(raw.value.certificates.len(), 1);
        assert!(matches!(
            raw.value.certificates[0],
            dugite_primitives::transaction::Certificate::GenesisKeyDelegation { .. }
        ));
    }

    #[test]
    fn babbage_tx_body_with_mir_cert_still_decodes() {
        let mut mir_cert = vec![0x82]; // outer array(2)
        mir_cert.extend(cbor_uint(6));
        let mut mir = vec![0x82];
        mir.extend(cbor_uint(0)); // source = Reserves
        mir.extend(cbor_uint(9999));
        mir_cert.extend(&mir);
        let mut certs_arr = vec![0x81];
        certs_arr.extend(&mir_cert);

        let mut tb = vec![0xa4];
        tb.extend(cbor_uint(1));
        tb.push(0x80); // outputs [] (required key, #1345)
        tb.extend(cbor_uint(2));
        tb.extend(cbor_uint(0)); // fee (required key, #1345)
        tb.extend(cbor_uint(0));
        tb.push(0x80);
        tb.extend(cbor_uint(4));
        tb.extend(&certs_arr);

        let raw = KeepRaw::parse_with(&mut Reader::new(&tb), |r| decode_babbage_tx_body(r))
            .expect("Babbage tx body with MIR cert must still decode");
        assert_eq!(raw.value.certificates.len(), 1);
        assert!(matches!(
            raw.value.certificates[0],
            dugite_primitives::transaction::Certificate::MoveInstantaneousRewards { .. }
        ));
    }
}

/// Required tx-body keys 0/1/2 (#1345). Babbage.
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

    fn decode(bytes: &[u8]) -> Result<TransactionBody, SerializationError> {
        decode_babbage_tx_body(&mut Reader::new(bytes))
    }

    #[test]
    fn every_required_key_present_is_accepted() {
        let keys: &[u64] = &[0, 1, 2];
        decode(&body(keys)).expect("all required keys present");
    }

    #[test]
    fn each_missing_required_key_is_refused() {
        for (missing, name) in [(0u64, "inputs"), (1, "outputs"), (2, "fee")] {
            let keys: Vec<u64> = [0u64, 1, 2].into_iter().filter(|k| *k != missing).collect();
            let err = decode(&body(&keys))
                .expect_err("a body without a required key must be refused")
                .to_string();
            assert!(
                err.contains(&format!("field {name} with key {missing}, not decoded.")),
                "unexpected error for missing key {missing}: {err}"
            );
        }
    }

    #[test]
    fn all_missing_keys_are_reported_together() {
        let keys: &[u64] = &[];
        let err = decode(&body(keys)).expect_err("empty body").to_string();
        assert!(
                err.contains(
                    "field inputs with key 0, and field outputs with key 1, and field fee with key 2, not decoded."
                ),
                "unexpected error: {err}"
            );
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

    const ERAS: [Era; 1] = [Era::Babbage];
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
        let _ = era;
        decode_babbage_tx_body(&mut Reader::new(bytes))
    }

    fn expected(key: u8, era: Era) -> String {
        let _ = era;
        format!("Duplicate key: {key} while decoding type BabbageTxBodyRaw")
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
