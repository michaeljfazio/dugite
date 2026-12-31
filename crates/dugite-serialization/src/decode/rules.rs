//! Rule-level decoders: one entry point per rule of the Cardano CDDL, taking the bytes of ONE
//! item and returning the typed value.
//!
//! These exist for the node-diversity `cbor-decoding` conformance harness
//! (`tests/conformance`), which feeds the dataset's samples to a decoder per CDDL rule.  Every
//! function is a thin call into the decoder the production paths already use for that item
//! (the block, transaction and witness decoders call the same `read_*` functions), plus the
//! "whole input consumed" check that a standalone decode needs and an embedded one gets from the
//! enclosing structure.  The production decoders are unchanged.  Most wrappers add the whole-input
//! check; `native_script`, `plutus_data`, `block`, `header` and `transaction` call the production
//! entry point for the item as it is and add nothing, so whatever that entry point does with
//! trailing bytes is what is measured.  A rule dugite has no decoder for at that granularity gets
//! no wrapper (the harness reports it as a failure).
//!
//! Visibility: the `read_*` functions these call were private to their era module and are now
//! `pub(crate)`.  This module is the only new public surface, behind the `conformance-rules`
//! feature and hidden from the documentation; it exposes no crate-private type.

use std::collections::BTreeMap;

use super::era_dijkstra as dijkstra;
use super::era_shelley::DecodeMode;
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::transaction::{
    AccountBalanceInterval, Anchor, AuxiliaryData, Certificate, Constitution, CostModels, DRep,
    ExUnitPrices, ExUnits, GovAction, GovActionId, NativeScript, OutputDatum, PlutusData,
    PoolMetadata, ProposalProcedure, ProtocolParamUpdate, Rational, Redeemer, Relay, ScriptRef,
    SubTransaction, Transaction, TransactionBody, TransactionInput, TransactionMetadatum,
    TransactionOutput, TransactionWitnessSet, Vote, Voter, VotingProcedure,
};
use dugite_primitives::value::{AssetName, Lovelace, Value};

use super::dijkstra_tx;
use super::era_conway as conway;
use super::helpers;
use super::reader::Reader;
use crate::error::SerializationError;

type Res<T> = Result<T, SerializationError>;

/// A Dijkstra transaction in the form of a block, `[body, witness_set, auxiliary_data / nil,
/// is_valid]`, and nothing after it.
pub fn dijkstra_transaction_in_block(cbor: &[u8]) -> Res<Transaction> {
    dijkstra::decode_endorsed_transaction(cbor)
}

std::thread_local! {
    /// The era a rule-level decode is made under (see [`with_era`]).
    static RULE_ERA: std::cell::Cell<Option<Era>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with every rule-level decoder that takes no `era` argument reading at `era`'s Haskell
/// decoder version, exactly as the production block and transaction decoders do for that era
/// (`Reader::for_era`).  Several Haskell decoders change with the decoder version (the `RecD`
/// records and the `Tuple` instance change at 12), so a bare
/// `ex_units` decoded for a Dijkstra sample must read at version 12, not at Conway's version.
/// Without this scope a decoder reads at the Conway version, as before.
pub fn with_era<R>(era: Era, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Era>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RULE_ERA.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(RULE_ERA.with(|c| c.replace(Some(era))));
    f()
}

fn rule_reader(bytes: &[u8]) -> Reader<'_> {
    match RULE_ERA.with(std::cell::Cell::get) {
        Some(era) => Reader::for_era(bytes, era),
        None => Reader::new(bytes),
    }
}

/// Run `f` on a reader over `bytes` and require that it consumes every byte.
fn whole<T>(bytes: &[u8], f: impl FnOnce(&mut Reader<'_>) -> Res<T>) -> Res<T> {
    let mut r = rule_reader(bytes);
    let value = f(&mut r)?;
    if r.position() != bytes.len() {
        return Err(SerializationError::CborDecode(format!(
            "{} trailing bytes after the item",
            bytes.len() - r.position()
        )));
    }
    Ok(value)
}

// ── primitives ──────────────────────────────────────────────────────────────────────────────

pub fn uint(bytes: &[u8]) -> Res<u64> {
    whole(bytes, |r| r.read_uint())
}

pub fn lovelace(bytes: &[u8]) -> Res<Lovelace> {
    whole(bytes, helpers::read_lovelace)
}

/// The transaction body's `network_id` (key 15): `Network`'s `DecCBOR` is `decodeWord8` then
/// `word8ToNetwork`, which fails for anything but 0 and 1 (the production body reader).
pub fn network_id(bytes: &[u8]) -> Res<Option<u8>> {
    whole(bytes, |r| helpers::read_network_id(r).map(Some))
}

pub fn hash28(bytes: &[u8]) -> Res<Hash28> {
    whole(bytes, helpers::read_hash28)
}

pub fn hash32(bytes: &[u8]) -> Res<Hash32> {
    whole(bytes, helpers::read_hash32)
}

/// `vkey = bytes .size 32`: the witness `VKey`, `decodeFixedSized` (an Ed25519 key, 32 bytes).
pub fn vkey(bytes: &[u8]) -> Res<Vec<u8>> {
    whole(bytes, |r| {
        r.read_bytes_exact(Reader::WITNESS_VKEY_SIZE, "vkey")
    })
}

/// `vrf_vkey = bytes .size 32`: `VerKeyVRF`, `decodeFixedSized`.
pub fn vrf_vkey(bytes: &[u8]) -> Res<Vec<u8>> {
    whole(bytes, |r| {
        r.read_bytes_exact(super::header_fields::VRF_VKEY_SIZE, "vrf_vkey")
    })
}

/// `kes_vkey = bytes .size 32`: `VerKeyKES`, `decodeFixedSized`.
pub fn kes_vkey(bytes: &[u8]) -> Res<Vec<u8>> {
    whole(bytes, |r| {
        r.read_bytes_exact(super::header_fields::KES_VKEY_SIZE, "kes_vkey")
    })
}

/// `signature = bytes .size 64`: `SignedDSIGN`, `decodeFixedSized`.
pub fn signature(bytes: &[u8]) -> Res<Vec<u8>> {
    whole(bytes, |r| {
        r.read_bytes_exact(Reader::WITNESS_SIGNATURE_SIZE, "signature")
    })
}

/// `major_protocol_version`: `decodeVersion = decodeWord32 >>= mkVersion32`, at most 13.
pub fn major_protocol_version(bytes: &[u8]) -> Res<u64> {
    whole(bytes, super::header_fields::read_protocol_major)
}

pub fn rational(bytes: &[u8]) -> Res<Rational> {
    whole(bytes, |r| r.read_rational())
}

/// `unit_interval`: a `UnitInterval`, `[0, 1]`, read as every unit-interval field of the block and
/// transaction decoders reads it.
pub fn unit_interval(bytes: &[u8]) -> Res<Rational> {
    whole(bytes, |r| r.read_unit_interval())
}

/// `nonnegative_interval`: a `NonNegativeInterval`, `[0, maxBound]`.
pub fn nonnegative_interval(bytes: &[u8]) -> Res<Rational> {
    whole(bytes, |r| r.read_non_negative_interval())
}

pub fn vote(bytes: &[u8]) -> Res<Vote> {
    whole(bytes, conway::read_vote)
}

pub fn ex_units(bytes: &[u8]) -> Res<ExUnits> {
    whole(bytes, conway::read_ex_units)
}

pub fn ex_unit_prices(bytes: &[u8]) -> Res<ExUnitPrices> {
    whole(bytes, conway::read_ex_unit_prices)
}

pub fn protocol_version(bytes: &[u8]) -> Res<ProtocolVersion> {
    whole(bytes, conway::read_protocol_version)
}

pub fn operational_cert(bytes: &[u8]) -> Res<OperationalCert> {
    whole(bytes, conway::read_operational_cert)
}

// ── blocks, headers, transactions ───────────────────────────────────────────────────────────

/// A block as `[header, tx_bodies, tx_witness_sets, aux_data, invalid_txs]` (no era envelope).
pub fn block(bytes: &[u8], era: Era) -> Res<Block> {
    match era {
        Era::Dijkstra => dijkstra::decode_dijkstra_block(bytes, DecodeMode::Full),
        _ => conway::decode_conway_block(bytes),
    }
}

/// A block header `[header_body, kes_signature]`.
pub fn block_header(bytes: &[u8], era: Era) -> Res<BlockHeader> {
    match era {
        Era::Dijkstra => dijkstra::decode_dijkstra_block_header(bytes),
        _ => conway::decode_conway_block_header(bytes),
    }
}

pub fn transaction(bytes: &[u8], era: Era) -> Res<Transaction> {
    match era {
        Era::Dijkstra => dijkstra_tx::decode_dijkstra_tx_standalone(bytes),
        _ => conway::decode_conway_tx_standalone(bytes),
    }
}

pub fn transaction_body(bytes: &[u8], era: Era) -> Res<TransactionBody> {
    match era {
        Era::Dijkstra => whole(bytes, dijkstra_tx::decode_dijkstra_tx_body),
        _ => whole(bytes, conway::decode_conway_tx_body),
    }
}

pub fn sub_transaction_body(bytes: &[u8]) -> Res<SubTransaction> {
    whole(bytes, dijkstra_tx::decode_sub_tx_body)
}

pub fn transaction_witness_set(bytes: &[u8], era: Era) -> Res<TransactionWitnessSet> {
    whole(bytes, |r| conway::decode_conway_witness_set(r, era))
}

pub fn transaction_input(bytes: &[u8]) -> Res<TransactionInput> {
    whole(bytes, conway::read_tx_input)
}

/// The Babbage-and-later output decoder (array or map form), which the ledger reads every
/// output with.
pub fn transaction_output(bytes: &[u8]) -> Res<TransactionOutput> {
    whole(bytes, |r| conway::read_babbage_tx_output(r, Era::Conway))
}

/// The array (pre-Babbage) form of an output.
pub fn legacy_transaction_output(bytes: &[u8]) -> Res<TransactionOutput> {
    whole(bytes, conway::read_legacy_tx_output)
}

pub fn value(bytes: &[u8]) -> Res<Value> {
    whole(bytes, conway::read_value)
}

/// The mint of a transaction body: the multi-asset map, which the body refuses when it is
/// supplied empty (`fieldGuarded`, `Conway/TxBody.hs:215-220`). The dataset records the rule's
/// empty sample as refused through its parent, which a decoder for the rule must also do.
pub fn mint(bytes: &[u8]) -> Res<BTreeMap<Hash28, BTreeMap<AssetName, i64>>> {
    whole(bytes, |r| {
        let m = conway::read_mint_map(r)?;
        helpers::require_non_empty(m.is_empty(), "Mint")?;
        Ok(m)
    })
}

pub fn multiasset(bytes: &[u8]) -> Res<BTreeMap<Hash28, BTreeMap<AssetName, u64>>> {
    whole(bytes, conway::read_multiasset_map_u64)
}

/// Withdrawals as the body reads them: refused when supplied empty (`Conway/TxBody.hs:205-210`).
pub fn withdrawals(bytes: &[u8]) -> Res<BTreeMap<Vec<u8>, Lovelace>> {
    whole(bytes, |r| {
        let m = conway::read_withdrawals(r)?;
        helpers::require_non_empty(m.is_empty(), "Withdrawals")?;
        Ok(m)
    })
}

pub fn datum_option(bytes: &[u8]) -> Res<OutputDatum> {
    whole(bytes, conway::read_datum_option)
}

/// `script_ref = #6.24(bytes .cbor script)`.
pub fn script_ref(bytes: &[u8]) -> Res<ScriptRef> {
    let era = RULE_ERA.with(std::cell::Cell::get).unwrap_or(Era::Conway);
    whole(bytes, |r| conway::read_script_ref(r, era))
}

/// A `script` (`[script_type, script]`).  The production decoder reads it inside the
/// `#6.24(bytes .cbor script)` wrapper of a script reference, so the item is wrapped the same
/// way and read by that decoder.
pub fn script(bytes: &[u8]) -> Res<ScriptRef> {
    let mut wrapped = vec![0xd8, 0x18];
    wrapped.extend(crate::cbor::encode_bytes(bytes));
    script_ref(&wrapped)
}

/// `address`: a byte string holding the binary address.
pub fn address(bytes: &[u8]) -> Res<dugite_primitives::address::Address> {
    whole(bytes, |r| {
        let raw = r.read_bytes_vec()?;
        r.decode_address(&raw)
            .map_err(|e| SerializationError::CborDecode(format!("address: {e}")))
    })
}

// ── certificates and governance ─────────────────────────────────────────────────────────────

pub fn certificate(bytes: &[u8]) -> Res<Certificate> {
    whole(bytes, conway::read_conway_certificate)
}

/// An ordered set of certificates, as the transaction body reads them.
pub fn certificates(bytes: &[u8]) -> Res<Vec<Certificate>> {
    whole(bytes, |r| {
        let v = r.read_set_strict(|r| conway::read_conway_certificate(r))?;
        helpers::require_non_empty(v.is_empty(), "Certificates")?;
        Ok(v)
    })
}

pub fn credential(bytes: &[u8]) -> Res<Credential> {
    whole(bytes, conway::read_stake_credential)
}

pub fn drep(bytes: &[u8]) -> Res<DRep> {
    whole(bytes, conway::read_drep)
}

pub fn anchor(bytes: &[u8]) -> Res<Anchor> {
    whole(bytes, conway::read_anchor)
}

pub fn gov_action_id(bytes: &[u8]) -> Res<GovActionId> {
    whole(bytes, conway::read_gov_action_id)
}

pub fn voter(bytes: &[u8]) -> Res<Voter> {
    whole(bytes, conway::read_voter)
}

pub fn voting_procedure(bytes: &[u8]) -> Res<VotingProcedure> {
    whole(bytes, conway::read_voting_procedure)
}

pub fn voting_procedures(
    bytes: &[u8],
) -> Res<BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>>> {
    whole(bytes, |r| {
        let m = conway::read_voting_procedures(r)?;
        helpers::require_non_empty(m.is_empty(), "VotingProcedures")?;
        Ok(m)
    })
}

pub fn proposal_procedure(bytes: &[u8], era: Era) -> Res<ProposalProcedure> {
    whole(bytes, |r| conway::read_proposal_procedure(r, era))
}

pub fn proposal_procedures(bytes: &[u8], era: Era) -> Res<Vec<ProposalProcedure>> {
    whole(bytes, |r| {
        let v = r.read_set_strict(|r| conway::read_proposal_procedure(r, era))?;
        helpers::require_non_empty(v.is_empty(), "ProposalProcedures")?;
        Ok(v)
    })
}

pub fn gov_action(bytes: &[u8], era: Era) -> Res<GovAction> {
    whole(bytes, |r| conway::read_gov_action(r, era))
}

pub fn constitution(bytes: &[u8]) -> Res<Constitution> {
    whole(bytes, conway::read_constitution)
}

pub fn protocol_param_update(bytes: &[u8], era: Era) -> Res<ProtocolParamUpdate> {
    whole(bytes, |r| conway::read_protocol_param_update(r, era))
}

pub fn cost_models(bytes: &[u8]) -> Res<CostModels> {
    whole(bytes, conway::read_cost_models)
}

pub fn account_balance_interval(bytes: &[u8]) -> Res<AccountBalanceInterval> {
    whole(bytes, dijkstra_tx::decode_account_balance_interval)
}

pub fn account_balance_intervals(bytes: &[u8]) -> Res<Vec<(Vec<u8>, AccountBalanceInterval)>> {
    whole(bytes, |r| {
        let v = dijkstra_tx::decode_account_balance_intervals(r)?;
        helpers::require_non_empty(v.is_empty(), "AccountBalanceIntervals")?;
        Ok(v)
    })
}

// ── scripts, data, redeemers, auxiliary data ────────────────────────────────────────────────

pub fn native_script(bytes: &[u8]) -> Res<NativeScript> {
    let era = RULE_ERA.with(std::cell::Cell::get).unwrap_or(Era::Conway);
    conway::decode_native_script_cbor_for_era(bytes, era)
}

pub fn plutus_data(bytes: &[u8]) -> Res<PlutusData> {
    conway::decode_plutus_data_cbor(bytes)
}

/// One `[tag, index, data, ex_units]` redeemer, read as the Conway witness set reads it: as the
/// only element of the array form of `redeemers` (`read_redeemers_raw`, which uses
/// `read_redeemer_tag`).  The item is wrapped in a one-element array for that reader.
pub fn redeemer(bytes: &[u8]) -> Res<Redeemer> {
    let mut wrapped = vec![0x81];
    wrapped.extend_from_slice(bytes);
    let mut all = whole(&wrapped, |r| conway::read_redeemers(r, Era::Conway))?;
    match (all.pop(), all.is_empty()) {
        (Some(one), true) => Ok(one),
        _ => Err(SerializationError::CborDecode(
            "redeemer: not exactly one redeemer".into(),
        )),
    }
}

/// The `redeemers` witness term, in either wire form the era accepts.
pub fn redeemers(bytes: &[u8], era: Era) -> Res<Vec<Redeemer>> {
    whole(bytes, |r| conway::read_redeemers(r, era))
}

/// `data = #6.24(bytes .cbor plutus_data)`, read exactly as the inline-datum arm of the datum
/// option reads it: the embedded bytes are decoded with the plutus-data reader and NOT checked to
/// be fully consumed (the production arm does not check either).
pub fn data(bytes: &[u8]) -> Res<PlutusData> {
    whole(bytes, |r| {
        let inner = r.read_embedded_cbor_bytes()?.to_vec();
        let mut inner_r = rule_reader(&inner);
        let data = conway::read_plutus_data(&mut inner_r)?;
        // `decodeCIC` runs `decodeFullAnnotator`: the nested item is exactly one value.
        inner_r.expect_end("data")?;
        Ok(data)
    })
}

pub fn auxiliary_data(bytes: &[u8], era: Era) -> Res<AuxiliaryData> {
    whole(bytes, |r| conway::decode_auxiliary_data(r, era))
}

pub fn metadatum(bytes: &[u8]) -> Res<TransactionMetadatum> {
    whole(bytes, helpers::read_metadatum)
}

pub fn metadata(bytes: &[u8]) -> Res<BTreeMap<u64, TransactionMetadatum>> {
    whole(bytes, helpers::read_metadata_map)
}

// ── pool parameters ─────────────────────────────────────────────────────────────────────────

pub fn relay(bytes: &[u8]) -> Res<Relay> {
    whole(bytes, super::era_shelley::read_relay)
}

/// `pool_metadata = [url, hash]`.  The production reader also accepts null (the pool
/// parameters' optional metadata); the rule does not, so null is refused here.
pub fn pool_metadata(bytes: &[u8]) -> Res<PoolMetadata> {
    whole(bytes, super::era_shelley::read_pool_metadata)?.ok_or_else(|| {
        SerializationError::CborDecode("pool_metadata: null where pool_metadata is required".into())
    })
}
