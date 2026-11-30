//! Phase-1 script well-formedness is `deserialiseScript ll pv`, not just "does
//! the flat program decode".
//!
//! cardano-ledger `95b369053fd3`:
//! * `eras/babbage/impl/src/Cardano/Ledger/Babbage/Rules/Utxow.hs`
//!   L280-290, `validateScriptsWellFormedTxOuts`: every witness script and every
//!   reference script on an output PRODUCED by the tx (outputs plus collateral
//!   return) goes through `isValidScript .. (pp ^. ppProtocolVersionL)`.
//! * `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/TxAuxData.hs` L494-515,
//!   `isValidScript`: a Plutus script is valid when `isValidPlutusScript pv`.
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Plutus/Language.hs` L237-238:
//!   `isValidPlutus v = isValidPlutusRunnable . decodePlutusRunnable v`, and
//!   L526-527 / L546-547 / L566-567 / L587-588 route that to
//!   `PVn.deserialiseScript (toMajorProtocolVersion pv) bs`.
//!
//! plutus `1.71.0.0` (cardano-node 11.2.x),
//! `plutus-ledger-api/src/PlutusLedgerApi/Common/SerialisedScript.hs`
//! L195-239 `scriptCBORDecoder` (`checkConstant`, `checkBuiltin`,
//! `checkConstr`) and L244-274 `deserialiseScript` ("Called inside phase-1
//! validation"; `RemainderError` for V3 and later).
//!
//! `deserialiseScript` does NOT check the declared program version: that is
//! `mkTermToEvaluate`, phase 2. Mainnet holds PlutusV2 reference scripts that
//! declare 1.1.0, created at PV10 where 1.1.0 is unavailable for V2; Haskell
//! accepted them, so a V2 1.1.0 reference script must be well-formed at PV10.
//!
//! Every case is driven through BOTH production paths: the mempool entry
//! (`validate_transaction_with_context`) and `apply_block(ValidateAll)` with a
//! single-transaction block. Transactions are built as wire CBOR and decoded by
//! the production decoder.

use std::rc::Rc;

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
use dugite_primitives::address::{Address, ByronAddress, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, PlutusData, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::Value;
use dugite_serialization::{compute_script_data_hash, decode_transaction};
use dugite_uplc::term::{BuiltinId, Constant, Term, TypeTag};
use dugite_uplc::Program;
use minicbor::Encoder;

const BABBAGE_ERA_ID: u16 = 5;
const CONWAY_ERA_ID: u16 = 6;
// Big enough for the real on-chain scripts (up to ~25 KB): minUTxO of an output
// carrying one is ~100 ADA and the fee scales with the tx size.
const FEE: u64 = 5_000_000;
const INPUT_VALUE: u64 = 500_000_000;
const BYRON_INPUT_ID: [u8; 32] = [0x38; 32];
const SCRIPT_INPUT_ID: [u8; 32] = [0x39; 32];
const COLLATERAL_ID: [u8; 32] = [0xC0; 32];

// ---------------------------------------------------------------------------
// Scripts
// ---------------------------------------------------------------------------

fn cbor_of(version: (u64, u64, u64), term: Term) -> Vec<u8> {
    Program {
        version: Program::version_triple(version.0, version.1, version.2),
        term,
    }
    .to_cbor()
    .expect("encode script")
}

/// `(lam _ (lam _ (lam _ <body>)))`: a validator shape that ignores its three
/// arguments.
fn validator(body: Term) -> Term {
    Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(body))))))
}

/// `[(lam _ ()) builtin]`: a body that mentions `builtin` without calling it,
/// so the script still evaluates, but the decoder's `checkBuiltin` sees it.
fn mentions_builtin(b: BuiltinId) -> Term {
    Term::App(
        Rc::new(Term::Lam(Rc::new(Term::Const(Constant::Unit)))),
        Rc::new(Term::Builtin(b)),
    )
}

fn unit_body() -> Term {
    Term::Const(Constant::Unit)
}

/// A constant whose TYPE tree has size 33: `list (list^15 integer)`.
fn constant_of_type_size_33() -> Term {
    let mut elem = TypeTag::Integer;
    for _ in 0..15 {
        elem = TypeTag::List(Box::new(elem));
    }
    Term::Const(Constant::ProtoList {
        elem_type: elem,
        elements: vec![],
    })
}

fn constr_with_fields(n: usize) -> Term {
    Term::Constr {
        tag: 0,
        args: (0..n)
            .map(|_| Rc::new(Term::Const(Constant::Unit)))
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Transaction builders
// ---------------------------------------------------------------------------

fn byron_out(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        // Payload with no extractable root: no bootstrap witness is required.
        address: Address::Byron(ByronAddress {
            payload: vec![0x82, 0x00, 0x01],
        }),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn txin(id: [u8; 32]) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes(id),
        index: 0,
    }
}

fn params_at(pv: u64) -> ProtocolParameters {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    params.cost_models.plutus_v2 = Some(vec![100; 175]);
    params.max_tx_size = 1_000_000;
    params
}

fn era_id_for(pv: u64) -> u16 {
    if pv >= 9 {
        CONWAY_ERA_ID
    } else {
        BABBAGE_ERA_ID
    }
}

fn era_for(pv: u64) -> Era {
    if pv >= 9 {
        Era::Conway
    } else {
        Era::Babbage
    }
}

fn tx_in_cbor(enc: &mut Encoder<&mut Vec<u8>>, id: &[u8; 32]) {
    enc.array(2).unwrap();
    enc.bytes(id).unwrap();
    enc.u8(0).unwrap();
}

/// `script_ref = #6.24(bytes .cbor [lang, bytes])`.
fn script_ref_cbor(lang: u8, script: &[u8]) -> Vec<u8> {
    let mut inner = Vec::new();
    let mut e = Encoder::new(&mut inner);
    e.array(2).unwrap();
    e.u8(lang).unwrap();
    e.bytes(script).unwrap();
    inner
}

/// A tx that spends one Byron UTxO (no witness needed) and produces ONE output
/// carrying `ref_script = (lang, bytes)`. No script runs, so only phase 1
/// speaks. `salt` makes each tx's hash distinct.
fn build_ref_script_tx_cbor(ref_script: (u8, &[u8]), salt: u64) -> Vec<u8> {
    let fee = FEE + salt;
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    enc.map(3).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    tx_in_cbor(&mut enc, &BYRON_INPUT_ID);
    enc.u8(1).unwrap();
    enc.array(1).unwrap();
    enc.map(3).unwrap();
    enc.u8(0).unwrap();
    let mut recipient = vec![0x61u8];
    recipient.extend_from_slice(&[0xBB; 28]);
    enc.bytes(&recipient).unwrap();
    enc.u8(1).unwrap();
    enc.u64(INPUT_VALUE - fee).unwrap();
    enc.u8(3).unwrap();
    enc.tag(minicbor::data::Tag::new(24)).unwrap();
    enc.bytes(&script_ref_cbor(ref_script.0, ref_script.1))
        .unwrap();
    enc.u8(2).unwrap();
    enc.u64(fee).unwrap();
    enc.map(0).unwrap();
    enc.bool(true).unwrap();
    enc.null().unwrap();
    buf
}

fn ref_script_ledger(pv: u64) -> (LedgerState, UtxoSet) {
    let params = params_at(pv);
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let mut utxo_set = UtxoSet::new();
    let (input, output) = (txin(BYRON_INPUT_ID), byron_out(INPUT_VALUE));
    ledger.utxo.utxo_set.insert(input.clone(), output.clone());
    utxo_set.insert(input, output);
    (ledger, utxo_set)
}

fn block_of(tx: Transaction, era: Era, pv: u64) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([1u8; 32]),
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            prev_nonce: None,
            block_number: BlockNo(1),
            slot: SlotNo(1),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion {
                major: pv,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era,
        raw_cbor: None,
        byron: None,
    }
}

/// Mempool path: every error `validate_transaction_with_context` gives.
fn mempool_errors(ledger: &LedgerState, utxo: &UtxoSet, tx: &Transaction) -> Vec<ValidationError> {
    let size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
    validate_transaction_with_context(
        tx,
        utxo,
        &ledger.epochs.protocol_params,
        /* current_slot */ 100,
        size,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
}

fn is_malformed(e: &ValidationError) -> bool {
    matches!(
        e,
        ValidationError::MalformedScriptWitnesses { .. }
            | ValidationError::MalformedReferenceScripts { .. }
    )
}

/// Block path: a single-transaction block under `ValidateAll`.
fn apply_single_tx_block(mut ledger: LedgerState, tx: Transaction, pv: u64) -> Result<(), String> {
    let era = era_for(pv);
    ledger
        .apply_block(&block_of(tx, era, pv), BlockValidationMode::ValidateAll)
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Reference-script cases (output reference scripts)
// ---------------------------------------------------------------------------

/// One reference script on a produced output, at a protocol version, and the
/// verdict Haskell gives it.
struct Case {
    name: &'static str,
    lang: u8,
    pv: u64,
    script: Vec<u8>,
    well_formed: bool,
}

/// Run a case through the mempool and `apply_block(ValidateAll)`.
fn check_ref_script_case(case: &Case, salt: u64) {
    let cbor = build_ref_script_tx_cbor((case.lang, &case.script), salt);
    let tx = decode_transaction(era_id_for(case.pv), &cbor).expect("decode");
    assert!(
        tx.body.outputs[0].script_ref.is_some(),
        "{}: the fixture must carry the reference script through the production decoder",
        case.name
    );

    // Mempool.
    let (ledger, utxo) = ref_script_ledger(case.pv);
    let errors = mempool_errors(&ledger, &utxo, &tx);
    let malformed: Vec<_> = errors.iter().filter(|e| is_malformed(e)).collect();
    if case.well_formed {
        assert!(
            errors.is_empty(),
            "{}: Haskell accepts this script at PV{}; mempool errors {errors:?}",
            case.name,
            case.pv
        );
    } else {
        assert!(
            malformed
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedReferenceScripts { .. })),
            "{}: Haskell's deserialiseScript refuses this script at PV{}, so the mempool must \
             report MalformedReferenceScripts; got {errors:?}",
            case.name,
            case.pv
        );
    }

    // Block apply.
    let (ledger, _utxo) = ref_script_ledger(case.pv);
    let result = apply_single_tx_block(ledger, tx, case.pv);
    if case.well_formed {
        assert!(
            result.is_ok(),
            "{}: apply_block(ValidateAll) must accept at PV{}; got {result:?}",
            case.name,
            case.pv
        );
    } else {
        let err = result.expect_err(&format!(
            "{}: apply_block(ValidateAll) must reject the block at PV{}",
            case.name, case.pv
        ));
        assert!(
            err.contains("MalformedReferenceScripts") || err.contains("Malformed"),
            "{}: the block must be refused for the malformed reference script; got {err}",
            case.name
        );
    }
}

fn run_cases(cases: Vec<Case>, salt_base: u64) {
    for (i, case) in cases.iter().enumerate() {
        check_ref_script_case(case, salt_base + i as u64);
    }
}

/// A builtin that is not yet available for the ledger language at the protocol
/// version is refused (`checkBuiltin`), and the same script is accepted at the
/// first protocol version that has it. Each pair crosses the boundary in the
/// `BuiltinId::is_available_in` table, on both sides, for every language.
#[test]
fn builtin_unavailable_at_pv_is_malformed_and_available_at_pv_is_accepted() {
    let ecdsa = cbor_of(
        (1, 0, 0),
        validator(mentions_builtin(BuiltinId::VerifyEcdsaSecp256k1Signature)),
    );
    let ripemd = cbor_of(
        (1, 0, 0),
        validator(mentions_builtin(BuiltinId::Ripemd_160)),
    );
    let serialise = cbor_of(
        (1, 0, 0),
        validator(mentions_builtin(BuiltinId::SerialiseData)),
    );
    run_cases(
        vec![
            // V2 gains ecdsa at PV8.
            Case {
                name: "V2 ecdsa at PV7",
                lang: 2,
                pv: 7,
                script: ecdsa.clone(),
                well_formed: false,
            },
            Case {
                name: "V2 ecdsa at PV8",
                lang: 2,
                pv: 8,
                script: ecdsa,
                well_formed: true,
            },
            // V2 gains ripemd_160 at PV11.
            Case {
                name: "V2 ripemd at PV10",
                lang: 2,
                pv: 10,
                script: ripemd.clone(),
                well_formed: false,
            },
            Case {
                name: "V2 ripemd at PV11",
                lang: 2,
                pv: 11,
                script: ripemd.clone(),
                well_formed: true,
            },
            // V3 gains ripemd_160 at PV10.
            Case {
                name: "V3 ripemd at PV9",
                lang: 3,
                pv: 9,
                script: ripemd.clone(),
                well_formed: false,
            },
            Case {
                name: "V3 ripemd at PV10",
                lang: 3,
                pv: 10,
                script: ripemd,
                well_formed: true,
            },
            // V1 gains serialiseData only at PV11 (V2 has it from PV7).
            Case {
                name: "V1 serialiseData at PV10",
                lang: 1,
                pv: 10,
                script: serialise.clone(),
                well_formed: false,
            },
            Case {
                name: "V1 serialiseData at PV11",
                lang: 1,
                pv: 11,
                script: serialise.clone(),
                well_formed: true,
            },
            Case {
                name: "V2 serialiseData at PV9 (control: V2 has it since PV7)",
                lang: 2,
                pv: 9,
                script: serialise,
                well_formed: true,
            },
        ],
        100,
    );
}

/// `mbHeader`: from PV11 a constant whose type tree exceeds 32 is refused;
/// before PV11 it is unbounded. `mbConstr`: from PV11 a `constr` with more than
/// 1024 fields is refused.
#[test]
fn pv11_size_bounds_apply_from_pv11_only() {
    let big_constant = cbor_of((1, 0, 0), validator(constant_of_type_size_33()));
    let wide_constr = cbor_of((1, 1, 0), validator(constr_with_fields(1025)));
    let max_constr = cbor_of((1, 1, 0), validator(constr_with_fields(1024)));
    run_cases(
        vec![
            Case {
                name: "V3 constant of type size 33 at PV10",
                lang: 3,
                pv: 10,
                script: big_constant.clone(),
                well_formed: true,
            },
            Case {
                name: "V3 constant of type size 33 at PV11",
                lang: 3,
                pv: 11,
                script: big_constant,
                well_formed: false,
            },
            Case {
                name: "V3 constr with 1025 fields at PV10",
                lang: 3,
                pv: 10,
                script: wide_constr.clone(),
                well_formed: true,
            },
            Case {
                name: "V3 constr with 1025 fields at PV11",
                lang: 3,
                pv: 11,
                script: wide_constr,
                well_formed: false,
            },
            Case {
                name: "V3 constr with 1024 fields at PV11 (control: the bound is inclusive)",
                lang: 3,
                pv: 11,
                script: max_constr,
                well_formed: true,
            },
        ],
        200,
    );
}

/// `decodeTerm`: `constr` and `case` need a program version of at least 1.1.0.
/// That is part of the flat decoder, so a 1.0.0 program using `constr` is
/// malformed at every protocol version.
#[test]
fn constr_in_a_1_0_0_program_is_malformed() {
    let constr_100 = cbor_of((1, 0, 0), validator(constr_with_fields(0)));
    let constr_110 = cbor_of((1, 1, 0), validator(constr_with_fields(0)));
    run_cases(
        vec![
            Case {
                name: "V3 constr in 1.0.0 at PV10",
                lang: 3,
                pv: 10,
                script: constr_100.clone(),
                well_formed: false,
            },
            Case {
                name: "V2 constr in 1.0.0 at PV8",
                lang: 2,
                pv: 8,
                script: constr_100,
                well_formed: false,
            },
            Case {
                name: "V3 constr in 1.1.0 at PV10 (control)",
                lang: 3,
                pv: 10,
                script: constr_110,
                well_formed: true,
            },
        ],
        300,
    );
}

/// `RemainderError`: V3 and later refuse bytes after the CBOR bytestring that
/// wraps the flat program; V1 and V2 do not.
#[test]
fn trailing_bytes_after_the_script_are_refused_for_v3_only() {
    let mut script = cbor_of((1, 0, 0), validator(unit_body()));
    let control = script.clone();
    script.extend_from_slice(&[0x00, 0x00]);
    run_cases(
        vec![
            Case {
                name: "V3 with trailing bytes at PV10",
                lang: 3,
                pv: 10,
                script: script.clone(),
                well_formed: false,
            },
            Case {
                name: "V2 with the same trailing bytes at PV8",
                lang: 2,
                pv: 8,
                script,
                well_formed: true,
            },
            Case {
                name: "V3 without trailing bytes at PV10 (control)",
                lang: 3,
                pv: 10,
                script: control,
                well_formed: true,
            },
        ],
        400,
    );
}

/// The program version is NOT a phase-1 check. Mainnet holds PlutusV2 reference
/// scripts declaring 1.1.0 created at PV10 (epochs 580 and 586, no redeemers);
/// Haskell accepted them, because `deserialiseScript` never reads the version.
/// Refusing them here would stall dugite at those blocks.
#[test]
fn program_version_is_not_a_phase_1_check() {
    // A V2 script declaring 1.1.0 and using `constr`: well-formed (1.1.0 gates
    // `constr`), though 1.1.0 is unavailable for V2 until PV11.
    let v2_110 = cbor_of((1, 1, 0), validator(constr_with_fields(1)));
    let v3_300 = cbor_of((3, 0, 0), validator(unit_body()));
    let v1_201 = cbor_of((2, 0, 1), validator(unit_body()));
    run_cases(
        vec![
            Case {
                name: "V2 declaring 1.1.0 at PV10 (the mainnet shape)",
                lang: 2,
                pv: 10,
                script: v2_110.clone(),
                well_formed: true,
            },
            Case {
                name: "V2 declaring 1.1.0 at PV8",
                lang: 2,
                pv: 8,
                script: v2_110,
                well_formed: true,
            },
            Case {
                name: "V3 declaring 3.0.0 at PV10",
                lang: 3,
                pv: 10,
                script: v3_300,
                well_formed: true,
            },
            Case {
                name: "V2 declaring 2.0.1 at PV9",
                lang: 2,
                pv: 9,
                script: v1_201,
                well_formed: true,
            },
        ],
        500,
    );
}

// ---------------------------------------------------------------------------
// Witness-script case (the script is run, so phase 2 speaks too)
// ---------------------------------------------------------------------------

mod witness {
    use super::*;

    fn script_hash(script: &[u8]) -> Hash28 {
        let mut tagged = vec![0x02u8];
        tagged.extend_from_slice(script);
        blake2b_224(&tagged)
    }

    fn script_out(hash: Hash28) -> TransactionOutput {
        TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::Script(hash),
            }),
            value: Value::lovelace(INPUT_VALUE),
            datum: OutputDatum::InlineDatum {
                data: PlutusData::Constr(0, vec![]),
                raw_cbor: None,
            },
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    fn ledger_at(pv: u64, script: &[u8]) -> (LedgerState, UtxoSet) {
        let params = params_at(pv);
        let mut ledger = LedgerState::new(params.clone());
        ledger.epochs.protocol_params = params;
        ledger.epoch_length = 100;
        let mut utxo_set = UtxoSet::new();
        for (input, output) in [
            (txin(SCRIPT_INPUT_ID), script_out(script_hash(script))),
            (txin(COLLATERAL_ID), byron_out(5_000_000)),
        ] {
            ledger.utxo.utxo_set.insert(input.clone(), output.clone());
            utxo_set.insert(input, output);
        }
        (ledger, utxo_set)
    }

    /// A tx that spends the script-locked input with a PlutusV2 witness script.
    fn build_tx_cbor(pv: u64, script: &[u8], salt: u64) -> Vec<u8> {
        let fee = 300_000 + salt;
        let params = params_at(pv);
        let redeemer_ex = (100_000u64, 10_000_000u64);
        let mut redeemers = Vec::new();
        {
            let mut e = Encoder::new(&mut redeemers);
            e.array(1).unwrap();
            e.array(4).unwrap();
            e.u8(0).unwrap();
            e.u8(0).unwrap();
            e.tag(minicbor::data::Tag::new(121)).unwrap();
            e.array(0).unwrap();
            e.array(2).unwrap();
            e.u64(redeemer_ex.0).unwrap();
            e.u64(redeemer_ex.1).unwrap();
        }
        let redeemer = dugite_primitives::transaction::Redeemer {
            tag: dugite_primitives::transaction::RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Constr(0, vec![]),
            ex_units: dugite_primitives::transaction::ExUnits {
                mem: redeemer_ex.0,
                steps: redeemer_ex.1,
            },
        };
        let sdh = compute_script_data_hash(
            &[redeemer],
            &[],
            &params.cost_models,
            false,
            true,
            false,
            Some(&redeemers),
            None,
            false,
        );

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(4).unwrap();
        enc.map(5).unwrap();
        enc.u8(0).unwrap();
        enc.array(1).unwrap();
        tx_in_cbor(&mut enc, &SCRIPT_INPUT_ID);
        enc.u8(1).unwrap();
        enc.array(1).unwrap();
        enc.map(2).unwrap();
        enc.u8(0).unwrap();
        let mut recipient = vec![0x61u8];
        recipient.extend_from_slice(&[0xBB; 28]);
        enc.bytes(&recipient).unwrap();
        enc.u8(1).unwrap();
        enc.u64(INPUT_VALUE - fee).unwrap();
        enc.u8(2).unwrap();
        enc.u64(fee).unwrap();
        enc.u8(11).unwrap();
        enc.bytes(sdh.as_bytes()).unwrap();
        enc.u8(13).unwrap();
        enc.array(1).unwrap();
        tx_in_cbor(&mut enc, &COLLATERAL_ID);
        enc.map(2).unwrap();
        enc.u8(5).unwrap();
        enc.writer_mut().extend_from_slice(&redeemers);
        enc.u8(6).unwrap();
        enc.array(1).unwrap();
        enc.bytes(script).unwrap();
        enc.bool(true).unwrap();
        enc.null().unwrap();
        buf
    }

    fn check(name: &str, pv: u64, script: &[u8], well_formed: bool, salt: u64) {
        let cbor = build_tx_cbor(pv, script, salt);
        let tx = decode_transaction(era_id_for(pv), &cbor).expect("decode");
        assert_eq!(tx.witness_set.plutus_v2_scripts.len(), 1, "{name}");

        let (ledger, utxo) = ledger_at(pv, script);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        if well_formed {
            assert!(
                errors.is_empty(),
                "{name}: Haskell accepts this witness script at PV{pv}; mempool errors {errors:?}"
            );
        } else {
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MalformedScriptWitnesses { .. })),
                "{name}: Haskell refuses this witness script at PV{pv} in phase 1; got {errors:?}"
            );
        }

        let (ledger, _utxo) = ledger_at(pv, script);
        let result = apply_single_tx_block(ledger, tx, pv);
        if well_formed {
            assert!(
                result.is_ok(),
                "{name}: apply_block(ValidateAll) must accept at PV{pv}; got {result:?}"
            );
        } else {
            let err = result.expect_err(&format!("{name}: the block must be rejected at PV{pv}"));
            assert!(
                err.contains("MalformedScriptWitnesses") || err.contains("Malformed"),
                "{name}: the block must be refused as a phase-1 malformed witness script; \
                 got {err}"
            );
        }
    }

    #[test]
    fn v2_witness_script_with_a_builtin_not_yet_available() {
        let script = cbor_of(
            (1, 0, 0),
            validator(mentions_builtin(BuiltinId::VerifyEcdsaSecp256k1Signature)),
        );
        // V2 gains `verifyEcdsaSecp256k1Signature` at PV8.
        check("V2 ecdsa witness at PV7", 7, &script, false, 1);
        check("V2 ecdsa witness at PV8", 8, &script, true, 2);
    }
}

// ---------------------------------------------------------------------------
// Controls with real on-chain scripts
// ---------------------------------------------------------------------------

mod real_scripts {
    use super::*;
    use dugite_primitives::transaction::ScriptRef;

    const LEDGER_FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    const UPLC_FIXTURES: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dugite-uplc/tests/fixtures/phase2_onchain"
    );

    /// Reference scripts placed on an output, at `pv`, through both paths. A
    /// real script that Haskell accepted must stay well-formed.
    fn assert_real_ref_script_accepted(name: &str, lang: u8, script: &[u8], pv: u64, salt: u64) {
        check_ref_script_case(
            &Case {
                name: Box::leak(name.to_string().into_boxed_str()),
                lang,
                pv,
                script: script.to_vec(),
                well_formed: true,
            },
            salt,
        );
    }

    /// The seven real PlutusV2 reference scripts of preprod Conway tx
    /// `44c3ef4e..` (Koios `utxo_info`, hash-checked against the credential).
    #[test]
    fn real_preprod_v2_reference_scripts_are_well_formed() {
        let text = std::fs::read_to_string(format!(
            "{LEDGER_FIXTURES}/redeemer_order/tx_44c3ef4e.utxos.json"
        ))
        .expect("fixture");
        let rows: serde_json::Value = serde_json::from_str(&text).expect("json");
        let mut seen = 0;
        for row in rows.as_array().unwrap() {
            let rs = &row["reference_script"];
            if rs.is_null() {
                continue;
            }
            let bytes = hex::decode(rs["bytes"].as_str().unwrap()).unwrap();
            assert_eq!(
                dugite_primitives::hash::blake2b_224_tagged(2, &bytes).to_hex(),
                rs["hash"].as_str().unwrap(),
                "the fixture script must hash to the on-chain credential"
            );
            for pv in [9, 10] {
                assert_real_ref_script_accepted(
                    "real preprod V2 reference script",
                    2,
                    &bytes,
                    pv,
                    1000 + seen * 10 + pv,
                );
            }
            seen += 1;
        }
        assert_eq!(seen, 7, "the fixture holds seven reference scripts");
    }

    /// The real PlutusV2 reference script of preview Babbage tx `4c4afd46..`.
    #[test]
    fn real_preview_v2_reference_script_is_well_formed() {
        let text = std::fs::read_to_string(format!(
            "{LEDGER_FIXTURES}/pre_pv9_duplicate_inputs/ref_script_a094991e_plutus_v2.hex"
        ))
        .expect("fixture");
        let bytes = hex::decode(text.trim()).unwrap();
        assert_real_ref_script_accepted("real preview V2 reference script", 2, &bytes, 8, 2000);
    }

    /// Real on-chain Plutus scripts from the phase-2 fixtures (witness scripts of
    /// the transactions and reference scripts of the UTxOs they resolve), put on
    /// an output reference script at the PV they were accepted at. V1 and V2
    /// scripts are checked at PV10 and PV7 upward; the V3 one at its own PV9.
    #[test]
    fn real_onchain_phase2_fixture_scripts_are_well_formed() {
        let mut checked = 0u64;
        for name in ["tx0", "tx1", "tx6", "tx_v3_spend_71579b77"] {
            let text =
                std::fs::read_to_string(format!("{UPLC_FIXTURES}/{name}.json")).expect("fixture");
            let d: serde_json::Value = serde_json::from_str(&text).expect("json");
            let tx_cbor = hex::decode(d["tx_cbor"].as_str().unwrap()).unwrap();
            let tx = decode_transaction(CONWAY_ERA_ID, &tx_cbor).expect("decode real tx");
            let own_pv = d["protocol_major"].as_u64();

            let mut scripts: Vec<(u8, Vec<u8>)> = Vec::new();
            for s in &tx.witness_set.plutus_v1_scripts {
                scripts.push((1, s.clone()));
            }
            for s in &tx.witness_set.plutus_v2_scripts {
                scripts.push((2, s.clone()));
            }
            for s in &tx.witness_set.plutus_v3_scripts {
                scripts.push((3, s.clone()));
            }
            for pair in d["utxo_pairs"].as_array().unwrap() {
                let out_cbor = hex::decode(pair["output"].as_str().unwrap()).unwrap();
                let Ok(out) =
                    dugite_serialization::decode_transaction_output(CONWAY_ERA_ID, &out_cbor)
                else {
                    continue;
                };
                match out.script_ref {
                    Some(ScriptRef::PlutusV1(b)) => scripts.push((1, b)),
                    Some(ScriptRef::PlutusV2(b)) => scripts.push((2, b)),
                    Some(ScriptRef::PlutusV3(b)) => scripts.push((3, b)),
                    _ => {}
                }
            }
            for (lang, script) in scripts {
                let mut pvs = vec![10u64];
                if let Some(p) = own_pv {
                    pvs.push(p.max(if lang == 3 { 9 } else { 7 }));
                }
                for pv in pvs {
                    if lang == 3 && pv < 9 {
                        continue;
                    }
                    assert_real_ref_script_accepted(
                        &format!("real on-chain V{lang} script from {name}"),
                        lang,
                        &script,
                        pv,
                        3000 + checked,
                    );
                    checked += 1;
                }
            }
        }
        assert!(
            checked >= 6,
            "the fixtures must supply real scripts; only {checked} checked"
        );
    }

    /// The real preprod Conway tx `341ff9ca..` carries a PlutusV3 witness script
    /// (a DRep voter). Haskell accepted it, so phase 1 must not report it
    /// malformed.
    #[test]
    fn real_preprod_v3_witness_script_is_well_formed() {
        let text =
            std::fs::read_to_string(format!("{LEDGER_FIXTURES}/redeemer_order/tx_341ff9ca.hex"))
                .expect("fixture");
        let bytes = hex::decode(text.trim()).unwrap();
        let mut tx = decode_transaction(CONWAY_ERA_ID, &bytes).expect("decode");
        tx.raw_cbor = Some(bytes);
        assert_eq!(
            tx.witness_set.plutus_v3_scripts.len(),
            1,
            "fixture carries one PlutusV3 witness script"
        );
        let params = params_at(10);
        let size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
        let errors = validate_transaction_with_context(
            &tx,
            &UtxoSet::new(),
            &params,
            100,
            size,
            None,
            Default::default(),
        )
        .err()
        .unwrap_or_default();
        assert!(
            !errors.iter().any(is_malformed),
            "Haskell accepted this tx; got {errors:?}"
        );
    }
}
