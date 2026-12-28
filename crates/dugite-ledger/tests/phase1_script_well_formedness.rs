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
//! The same rule holds for the scripts in the auxiliary data, from Alonzo on
//! (`validateAlonzoTxAuxData`, `Alonzo/TxAuxData.hs` L363-373 of cardano-ledger 11.2.4).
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
use dugite_primitives::address::{Address, EnterpriseAddress};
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

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const ALONZO_ERA_ID: u16 = 4;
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
        elem = TypeTag::List(Rc::new(elem));
    }
    Term::Const(Constant::ProtoList {
        elem_type: elem,
        elements: vec![].into(),
    })
}

/// A constant whose TYPE has exactly `atoms` universe-tag atoms
/// (`defaultUniSize`): `list^k integer`, which is `2k + 1` atoms, so `atoms`
/// must be odd (every `DefaultUni` application tree here has an odd size).
fn constant_of_type_atoms(atoms: usize) -> Term {
    assert!(atoms % 2 == 1, "list^k integer has an odd atom count");
    let mut elem = TypeTag::Integer;
    for _ in 0..(atoms - 1) / 2 - 1 {
        elem = TypeTag::List(Rc::new(elem));
    }
    Term::Const(Constant::ProtoList {
        elem_type: elem,
        elements: vec![].into(),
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
        // A real Byron address: the tx must carry `byron_fixture::witness`.
        address: byron_fixture::address(),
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
    params.cost_models.plutus_v3 = Some(vec![100; 251]);
    params.max_tx_size = 1_000_000;
    params
}

fn era_id_for(pv: u64) -> u16 {
    if pv >= 9 {
        CONWAY_ERA_ID
    } else if pv >= 7 {
        BABBAGE_ERA_ID
    } else {
        ALONZO_ERA_ID
    }
}

fn era_for(pv: u64) -> Era {
    if pv >= 9 {
        Era::Conway
    } else if pv >= 7 {
        Era::Babbage
    } else {
        Era::Alonzo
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

/// Where the script sits in the tx.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    /// On the (only) normal output.
    Output,
    /// On the collateral-return output. Haskell's `txOuts` for the well-formed
    /// check is `normalOuts <> collateralReturn`.
    CollateralReturn,
    /// In the auxiliary data, which every era from Alonzo on asks the same of
    /// (`validateAlonzoTxAuxData`).
    AuxiliaryData,
}

impl Place {
    /// The failure of a malformed script there.
    fn failure(self) -> &'static str {
        match self {
            Place::Output | Place::CollateralReturn => "MalformedReferenceScripts",
            Place::AuxiliaryData => "InvalidMetadata",
        }
    }

    fn is_failure(self, error: &ValidationError) -> bool {
        match error {
            ValidationError::MalformedReferenceScripts { .. } => self != Place::AuxiliaryData,
            ValidationError::InvalidMetadata {
                malformed_scripts, ..
            } => self == Place::AuxiliaryData && !malformed_scripts.is_empty(),
            _ => false,
        }
    }
}

/// `#6.259({ <1 + language> => [script] })`.
fn aux_data_cbor(lang: u8, scripts: &[&[u8]]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.tag(minicbor::data::Tag::new(259)).unwrap();
    enc.map(1).unwrap();
    enc.u8(1 + lang).unwrap();
    enc.array(scripts.len() as u64).unwrap();
    for script in scripts {
        enc.bytes(script).unwrap();
    }
    buf
}

const REF_INPUT_ID: [u8; 32] = [0x3A; 32];

/// A tx that spends one Byron UTxO (witnessed by the fixture key) and carries
/// `ref_script = (lang, bytes)` on the output named by `place`. With
/// `ref_input`, it also lists `REF_INPUT_ID` as a REFERENCE input. No script
/// runs, so only phase 1 speaks. `salt` makes each tx's hash distinct.
fn build_ref_script_tx_cbor(
    ref_script: Option<(u8, &[u8])>,
    place: Place,
    ref_input: bool,
    salt: u64,
) -> Vec<u8> {
    let fee = FEE + salt;
    let with_collateral_return = place == Place::CollateralReturn;
    let mut recipient = vec![0x61u8];
    recipient.extend_from_slice(&[0xBB; 28]);
    let write_out = |enc: &mut Encoder<&mut Vec<u8>>, value: u64, with_script: bool| {
        let carries = with_script && ref_script.is_some();
        if !carries {
            // The form of Alonzo, which every later era reads too.
            enc.array(2).unwrap();
            enc.bytes(&recipient).unwrap();
            enc.u64(value).unwrap();
        } else {
            let (lang, script) = ref_script.unwrap();
            enc.map(3).unwrap();
            enc.u8(0).unwrap();
            enc.bytes(&recipient).unwrap();
            enc.u8(1).unwrap();
            enc.u64(value).unwrap();
            enc.u8(3).unwrap();
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(&script_ref_cbor(lang, script)).unwrap();
        }
    };

    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    let aux_data = ref_script
        .filter(|_| place == Place::AuxiliaryData)
        .map(|(lang, script)| aux_data_cbor(lang, &[script]));
    let fields = 3
        + u64::from(ref_input)
        + 2 * u64::from(with_collateral_return)
        + u64::from(aux_data.is_some());
    enc.map(fields).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    tx_in_cbor(&mut enc, &BYRON_INPUT_ID);
    enc.u8(1).unwrap();
    enc.array(1).unwrap();
    write_out(&mut enc, INPUT_VALUE - fee, place == Place::Output);
    enc.u8(2).unwrap();
    enc.u64(fee).unwrap();
    if let Some(aux_data) = &aux_data {
        enc.u8(7).unwrap();
        enc.bytes(dugite_primitives::hash::blake2b_256(aux_data).as_bytes())
            .unwrap();
    }
    if with_collateral_return {
        enc.u8(13).unwrap();
        enc.array(1).unwrap();
        tx_in_cbor(&mut enc, &COLLATERAL_ID);
        enc.u8(16).unwrap();
        write_out(&mut enc, INPUT_VALUE - 1, true);
    }
    if ref_input {
        enc.u8(18).unwrap();
        enc.array(1).unwrap();
        tx_in_cbor(&mut enc, &REF_INPUT_ID);
    }
    enc.map(0).unwrap();
    enc.bool(true).unwrap();
    match aux_data {
        Some(aux_data) => buf.extend(aux_data),
        None => {
            enc.null().unwrap();
        }
    }
    buf
}

fn ref_script_ledger(pv: u64) -> (LedgerState, UtxoSet) {
    ref_script_ledger_with(pv, None)
}

/// The ledger plus a standalone `UtxoSet` seeded with the Byron input, a Byron
/// collateral input, and (when given) a UTxO at `REF_INPUT_ID` carrying
/// `ref_input_script`.
fn ref_script_ledger_with(
    pv: u64,
    ref_input_script: Option<dugite_primitives::transaction::ScriptRef>,
) -> (LedgerState, UtxoSet) {
    let params = params_at(pv);
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let mut utxo_set = UtxoSet::new();
    let mut entries = vec![
        (txin(BYRON_INPUT_ID), byron_out(INPUT_VALUE)),
        (txin(COLLATERAL_ID), byron_out(INPUT_VALUE)),
    ];
    if let Some(script_ref) = ref_input_script {
        let mut out = byron_out(INPUT_VALUE);
        out.script_ref = Some(script_ref);
        entries.push((txin(REF_INPUT_ID), out));
    }
    for (input, output) in entries {
        ledger.utxo.utxo_set.insert(input.clone(), output.clone());
        utxo_set.insert(input, output);
    }
    (ledger, utxo_set)
}

/// Decode a tx built by this file's builders and attach the vkey witness that
/// covers the fixture Byron address its inputs (and collateral) sit at.
fn decode_spending_byron(era_id: u16, cbor: &[u8]) -> Transaction {
    let mut tx = decode_transaction(era_id, cbor).expect("decode");
    tx.witness_set
        .vkey_witnesses
        .push(byron_fixture::witness(&tx.hash));
    tx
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
            leios: None,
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
        dijkstra: None,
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

/// Run a case through the mempool and `apply_block(ValidateAll)` and return
/// EVERY failed expectation. The two paths are checked independently (no
/// early return), so a regression on one path is reported even when the other
/// path also fails.
fn ref_case_failures(case: &Case, place: Place, salt: u64) -> Vec<String> {
    let mut failures = Vec::new();
    let cbor = build_ref_script_tx_cbor(Some((case.lang, &case.script)), place, false, salt);
    let tx = decode_spending_byron(era_id_for(case.pv), &cbor);
    let carried = match place {
        Place::Output => tx.body.outputs[0].script_ref.is_some(),
        Place::CollateralReturn => tx
            .body
            .collateral_return
            .as_ref()
            .is_some_and(|o| o.script_ref.is_some()),
        Place::AuxiliaryData => tx.auxiliary_data.as_ref().is_some_and(|aux| {
            let of_language = match case.lang {
                1 => &aux.plutus_v1_scripts,
                2 => &aux.plutus_v2_scripts,
                _ => &aux.plutus_v3_scripts,
            };
            *of_language == [case.script.clone()]
        }),
    };
    assert!(
        carried,
        "{}: the fixture must carry the script through the production decoder",
        case.name
    );

    // Mempool.
    let (ledger, utxo) = ref_script_ledger(case.pv);
    let errors = mempool_errors(&ledger, &utxo, &tx);
    if case.well_formed {
        if !errors.is_empty() {
            failures.push(format!(
                "[mempool] {}: Haskell accepts this script at PV{}; got {errors:?}",
                case.name, case.pv
            ));
        }
    } else if !errors.iter().any(|e| place.is_failure(e)) {
        failures.push(format!(
            "[mempool] {}: Haskell's deserialiseScript refuses this script at PV{}, so the \
             mempool must report {}; got {errors:?}",
            case.name,
            case.pv,
            place.failure()
        ));
    }

    // Block apply.
    let (ledger, _utxo) = ref_script_ledger(case.pv);
    let result = apply_single_tx_block(ledger, tx, case.pv);
    match (case.well_formed, result) {
        (true, Ok(())) => {}
        (true, Err(e)) => failures.push(format!(
            "[block] {}: apply_block(ValidateAll) must accept at PV{}; got Err({e})",
            case.name, case.pv
        )),
        (false, Ok(())) => failures.push(format!(
            "[block] {}: apply_block(ValidateAll) must reject the block at PV{}",
            case.name, case.pv
        )),
        (false, Err(e)) => {
            if !e.contains(place.failure()) {
                failures.push(format!(
                    "[block] {}: the block must be refused with {}; got {e}",
                    case.name,
                    place.failure()
                ));
            }
        }
    }
    failures
}

fn check_ref_script_case(case: &Case, salt: u64) {
    let mut failures = ref_case_failures(case, Place::Output, salt);
    failures.extend(ref_case_failures(case, Place::AuxiliaryData, salt));
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn run_cases(cases: Vec<Case>, salt_base: u64) {
    let mut failures = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        for place in [Place::Output, Place::AuxiliaryData] {
            failures.extend(ref_case_failures(case, place, salt_base + i as u64));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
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

/// The builtins of protocol version 12 (plutus 1.73.0.0, `Versions.hs`
/// `batch7`) are malformed at 11 and well-formed at 12 in every language, on an
/// output and in auxiliary data, where nothing runs. Program version 1.2.0 is
/// not looked at here at either version.
#[test]
fn the_builtins_of_version_12_are_well_formed_from_version_12() {
    let mut cases = Vec::new();
    for tag in 101..=105 {
        let id = BuiltinId::from_u8(tag).expect("builtin");
        let script = cbor_of((1, 0, 0), validator(mentions_builtin(id)));
        for (lang, pv) in [(1, 11), (2, 11), (3, 11), (1, 12), (2, 12), (3, 12)] {
            cases.push(Case {
                name: Box::leak(format!("V{lang} {} at PV{pv}", id.name()).into_boxed_str()),
                lang,
                pv,
                script: script.clone(),
                well_formed: pv >= 12,
            });
        }
    }
    let version_1_2_0 = cbor_of((1, 2, 0), validator(constr_with_fields(0)));
    for (lang, pv) in [(1, 11), (2, 11), (3, 11), (1, 12), (2, 12), (3, 12)] {
        cases.push(Case {
            name: Box::leak(format!("V{lang} program 1.2.0 at PV{pv}").into_boxed_str()),
            lang,
            pv,
            script: version_1_2_0.clone(),
            well_formed: true,
        });
    }
    run_cases(cases, 700);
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

/// `checkConstant` has no bound below PV11 (`maxBoundsByPV` is `maxBound`
/// there), so a constant whose type has any number of atoms is well-formed at
/// PV10 for every language. A fixed decoder cap of 64 atoms used to refuse 65
/// and above. From PV11 the bound is `defaultUniSize <= 32`; type sizes are
/// odd, so 31 is the largest accepted and 33 the smallest refused.
#[test]
fn constant_type_atom_count_is_unbounded_below_pv11() {
    let script =
        |atoms: usize, v: (u64, u64, u64)| cbor_of(v, validator(constant_of_type_atoms(atoms)));
    let mut cases = Vec::new();
    for (lang, v) in [(2u8, (1, 0, 0)), (3u8, (1, 0, 0))] {
        for atoms in [63usize, 65, 201, 1001, 24001] {
            cases.push(Case {
                name: Box::leak(
                    format!("V{lang} {atoms}-atom constant type at PV10").into_boxed_str(),
                ),
                lang,
                pv: 10,
                script: script(atoms, v),
                well_formed: true,
            });
        }
    }
    for atoms in [31usize, 33, 65, 201, 24001] {
        cases.push(Case {
            name: Box::leak(format!("V3 {atoms}-atom constant type at PV11").into_boxed_str()),
            lang: 3,
            pv: 11,
            script: script(atoms, (1, 0, 0)),
            well_formed: atoms <= 32,
        });
    }
    run_cases(cases, 300);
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

/// `txOuts = normalOuts <> collateralReturn`: a malformed reference script on
/// the COLLATERAL RETURN output is refused too, and a well-formed one is not.
#[test]
fn collateral_return_reference_script_is_checked() {
    let bad = cbor_of(
        (1, 0, 0),
        validator(mentions_builtin(BuiltinId::Ripemd_160)),
    );
    let good = cbor_of((1, 0, 0), validator(unit_body()));
    let mut failures = Vec::new();
    for (i, case) in [
        Case {
            name: "V2 ripemd on the collateral return at PV10",
            lang: 2,
            pv: 10,
            script: bad,
            well_formed: false,
        },
        Case {
            name: "V2 plain script on the collateral return at PV10 (control)",
            lang: 2,
            pv: 10,
            script: good,
            well_formed: true,
        },
    ]
    .iter()
    .enumerate()
    {
        failures.extend(ref_case_failures(
            case,
            Place::CollateralReturn,
            600 + i as u64,
        ));
    }
    assert!(
        failures.is_empty(),
        "{}",
        failures.join(
            "
"
        )
    );
}

/// `case` needs program 1.1.0 just as `constr` does.
#[test]
fn case_in_a_1_0_0_program_is_malformed() {
    let case_term = |ver| {
        cbor_of(
            ver,
            validator(Term::Case {
                scrutinee: Rc::new(Term::Const(Constant::Unit)),
                branches: vec![],
            }),
        )
    };
    run_cases(
        vec![
            Case {
                name: "V3 case in 1.0.0 at PV10",
                lang: 3,
                pv: 10,
                script: case_term((1, 0, 0)),
                well_formed: false,
            },
            Case {
                name: "V2 case in 1.0.0 at PV8",
                lang: 2,
                pv: 8,
                script: case_term((1, 0, 0)),
                well_formed: false,
            },
            Case {
                name: "V3 case in 1.1.0 at PV10 (control)",
                lang: 3,
                pv: 10,
                script: case_term((1, 1, 0)),
                well_formed: true,
            },
        ],
        700,
    );
}

/// Haskell checks only the scripts on outputs this tx PRODUCES. A malformed
/// script sitting on a REFERENCE INPUT's UTxO is not re-checked at phase 1, so
/// the tx is accepted on both paths.
#[test]
fn malformed_script_on_a_reference_input_is_not_rechecked() {
    use dugite_primitives::transaction::ScriptRef;
    let pv = 10;
    // Garbage that is not even a CBOR bytestring: malformed at every PV.
    let garbage = ScriptRef::PlutusV2(vec![0xff, 0x00, 0x01]);
    let cbor = build_ref_script_tx_cbor(None, Place::Output, true, 800);
    let tx = decode_spending_byron(era_id_for(pv), &cbor);
    assert_eq!(
        tx.body.reference_inputs.len(),
        1,
        "the tx lists a reference input"
    );

    let (ledger, utxo) = ref_script_ledger_with(pv, Some(garbage.clone()));
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert!(
        errors.is_empty(),
        "[mempool] a reference input's script is not re-checked; got {errors:?}"
    );
    let (ledger, _utxo) = ref_script_ledger_with(pv, Some(garbage));
    let result = apply_single_tx_block(ledger, tx, pv);
    assert!(
        result.is_ok(),
        "[block] a reference input's script is not re-checked; got {result:?}"
    );
}

// ---------------------------------------------------------------------------
// Witness-script case (the script is run, so phase 2 speaks too)
// ---------------------------------------------------------------------------

mod witness {
    use super::*;

    fn script_hash(lang: u8, script: &[u8]) -> Hash28 {
        let mut tagged = vec![lang];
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

    fn ledger_at(pv: u64, lang: u8, script: &[u8]) -> (LedgerState, UtxoSet) {
        let params = params_at(pv);
        let mut ledger = LedgerState::new(params.clone());
        ledger.epochs.protocol_params = params;
        ledger.epoch_length = 100;
        let mut utxo_set = UtxoSet::new();
        for (input, output) in [
            (txin(SCRIPT_INPUT_ID), script_out(script_hash(lang, script))),
            (txin(COLLATERAL_ID), byron_out(5_000_000)),
        ] {
            ledger.utxo.utxo_set.insert(input.clone(), output.clone());
            utxo_set.insert(input, output);
        }
        (ledger, utxo_set)
    }

    /// A tx that spends the script-locked input with a PlutusV2 witness script.
    fn build_tx_cbor(pv: u64, lang: u8, script: &[u8], salt: u64) -> Vec<u8> {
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
            lang != 3,
            lang == 3,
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
        // Witness-set key 6 is PlutusV2 scripts, key 7 PlutusV3.
        enc.u8(if lang == 3 { 7 } else { 6 }).unwrap();
        enc.array(1).unwrap();
        enc.bytes(script).unwrap();
        enc.bool(true).unwrap();
        enc.null().unwrap();
        buf
    }

    /// Every failed expectation for a witness script, mempool and block checked
    /// independently.
    fn failures(
        name: &str,
        pv: u64,
        lang: u8,
        script: &[u8],
        well_formed: bool,
        salt: u64,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        let cbor = build_tx_cbor(pv, lang, script, salt);
        let tx = decode_spending_byron(era_id_for(pv), &cbor);
        let carried = match lang {
            3 => tx.witness_set.plutus_v3_scripts.len(),
            _ => tx.witness_set.plutus_v2_scripts.len(),
        };
        assert_eq!(carried, 1, "{name}");

        let (ledger, utxo) = ledger_at(pv, lang, script);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        if well_formed {
            if !errors.is_empty() {
                failures.push(format!(
                    "[mempool] {name}: Haskell accepts this witness script at PV{pv}; got {errors:?}"
                ));
            }
        } else if !errors
            .iter()
            .any(|e| matches!(e, ValidationError::MalformedScriptWitnesses { .. }))
        {
            failures.push(format!(
                "[mempool] {name}: Haskell refuses this witness script at PV{pv} in phase 1; got {errors:?}"
            ));
        }

        let (ledger, _utxo) = ledger_at(pv, lang, script);
        match (well_formed, apply_single_tx_block(ledger, tx, pv)) {
            (true, Ok(())) => {}
            (true, Err(e)) => failures.push(format!(
                "[block] {name}: apply_block(ValidateAll) must accept at PV{pv}; got Err({e})"
            )),
            (false, Ok(())) => failures.push(format!(
                "[block] {name}: apply_block(ValidateAll) must reject the block at PV{pv}"
            )),
            (false, Err(e)) => {
                if !e.contains("(MalformedScriptWitnesses)") {
                    failures.push(format!(
                        "[block] {name}: the block must be refused with MalformedScriptWitnesses; got {e}"
                    ));
                }
            }
        }
        failures
    }

    #[test]
    fn v2_witness_script_with_a_builtin_not_yet_available() {
        let script = cbor_of(
            (1, 0, 0),
            validator(mentions_builtin(BuiltinId::VerifyEcdsaSecp256k1Signature)),
        );
        // V2 gains `verifyEcdsaSecp256k1Signature` at PV8.
        let mut f = failures("V2 ecdsa witness at PV7", 7, 2, &script, false, 1);
        f.extend(failures("V2 ecdsa witness at PV8", 8, 2, &script, true, 2));
        assert!(
            f.is_empty(),
            "{}",
            f.join(
                "
"
            )
        );
    }

    /// An EXECUTED witness script (the redeemer runs it in phase 2 at block
    /// apply) whose constant type has more than 64 atoms: well-formed at PV10,
    /// and refused from PV11 where `mbHeader = 32` applies.
    #[test]
    fn v2_witness_script_with_a_large_constant_type_is_unbounded_below_pv11() {
        let script = |atoms: usize| cbor_of((1, 0, 0), validator(constant_of_type_atoms(atoms)));
        let mut f = Vec::new();
        for (i, atoms) in [63usize, 65, 201].into_iter().enumerate() {
            f.extend(failures(
                &format!("V2 witness, {atoms}-atom constant type at PV10"),
                10,
                2,
                &script(atoms),
                true,
                10 + i as u64,
            ));
        }
        f.extend(failures(
            "V2 witness, 31 atoms at PV11",
            11,
            2,
            &script(31),
            true,
            20,
        ));
        f.extend(failures(
            "V2 witness, 65 atoms at PV11",
            11,
            2,
            &script(65),
            false,
            21,
        ));
        assert!(f.is_empty(), "{}", f.join("\n"));
    }

    /// `RemainderError` on a WITNESS script: V3 refuses bytes after the CBOR
    /// wrapper. The same script without them is the control.
    #[test]
    fn v3_witness_script_with_trailing_bytes_is_malformed() {
        // A V3 validator takes one argument (the script context) and returns unit.
        let mut script = cbor_of((1, 0, 0), Term::Lam(Rc::new(unit_body())));
        let control = script.clone();
        script.extend_from_slice(&[0x00, 0x00]);
        let mut f = failures("V3 witness with trailing bytes", 10, 3, &script, false, 3);
        f.extend(failures(
            "V3 witness, no trailing bytes",
            10,
            3,
            &control,
            true,
            4,
        ));
        assert!(
            f.is_empty(),
            "{}",
            f.join(
                "
"
            )
        );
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

/// The languages that each era's auxiliary data can hold, from the first protocol version of the
/// era to its last, with a script that is well-formed there and with bytes that are none.
#[test]
fn a_malformed_script_in_auxiliary_data_is_refused_in_every_era() {
    let good = cbor_of((1, 0, 0), validator(unit_body()));
    // Not the CBOR of a byte string; and one whose content is no program.
    let bad: [&[u8]; 2] = [&[0xff], &[0x41, 0xff]];
    let mut failures = Vec::new();
    let mut salt = 5_000;
    for (pvs, languages) in [(5..=6, 1..=1), (7..=8, 1..=2), (9..=11, 1..=3)] {
        for pv in pvs {
            for lang in languages.clone() {
                let scripts = bad.iter().map(|bad| (bad.to_vec(), false));
                for (script, well_formed) in scripts.chain([(good.clone(), true)]) {
                    let case = Case {
                        name: "auxiliary data",
                        lang,
                        pv,
                        script,
                        well_formed,
                    };
                    salt += 1;
                    failures.extend(ref_case_failures(&case, Place::AuxiliaryData, salt));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Alonzo has no `MalformedScriptWitnesses`, and still asks what its language can do at its
/// protocol version of a script in the auxiliary data.
#[test]
fn alonzo_auxiliary_data_has_the_builtins_of_alonzo() {
    let serialise = validator(mentions_builtin(BuiltinId::SerialiseData));
    let case = Case {
        name: "V1 serialiseData at PV6",
        lang: 1,
        pv: 6,
        script: cbor_of((1, 0, 0), serialise),
        well_formed: false,
    };
    let failures = ref_case_failures(&case, Place::AuxiliaryData, 5_100);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Every script counts, not the first alone, and a transaction whose script does not run is
/// refused the same (`validateMetadata` is asked before `isValid` is). A node that applies a block
/// again without judging it asks nothing.
#[test]
fn every_auxiliary_script_is_checked_whatever_is_valid_says() {
    let pv = 10;
    let good = cbor_of((1, 0, 0), validator(unit_body()));
    let bad = [0x41, 0xff];
    let cbor = build_ref_script_tx_cbor(Some((2, &good)), Place::AuxiliaryData, false, 5_200);
    let decoded = decode_spending_byron(era_id_for(pv), &cbor);
    for is_valid in [true, false] {
        for (scripts, malformed) in [
            (vec![good.clone()], vec![]),
            (
                vec![good.clone(), bad.to_vec()],
                vec![dugite_primitives::hash::blake2b_224_tagged(2, &bad).to_hex()],
            ),
        ] {
            let mut tx = decoded.clone();
            tx.is_valid = is_valid;
            tx.auxiliary_data.as_mut().unwrap().plutus_v2_scripts = scripts;
            let (ledger, utxo) = ref_script_ledger(pv);
            let errors = mempool_errors(&ledger, &utxo, &tx);
            let found = errors.iter().find_map(|e| match e {
                ValidationError::InvalidMetadata {
                    malformed_scripts, ..
                } => Some(malformed_scripts.clone()),
                _ => None,
            });
            assert_eq!(found.unwrap_or_default(), malformed, "{errors:?}");
            let block = apply_single_tx_block(ledger, tx.clone(), pv);
            let refused = block.is_err_and(|e| e.contains("InvalidMetadata"));
            assert_eq!(refused, !malformed.is_empty());
            // Without a hash in the body, that is what is wrong (`MissingTxBodyMetadataHash`,
            // `Shelley/Rules/Utxow.hs` L446-447).
            let mut without = tx.clone();
            without.body.auxiliary_data_hash = None;
            let (ledger, utxo) = ref_script_ledger(pv);
            let errors = mempool_errors(&ledger, &utxo, &without);
            assert!(!errors.is_empty());
            assert!(!errors.iter().any(|e| Place::AuxiliaryData.is_failure(e)));
            if is_valid {
                let (mut ledger, _) = ref_script_ledger(pv);
                let block = block_of(tx, era_for(pv), pv);
                let again = ledger.apply_block(&block, BlockValidationMode::ApplyOnly);
                again.expect("applied without judging it");
            }
        }
    }
}

/// The well-formedness predicate runs whatever the `is_valid` tag says: Haskell's
/// LEDGER rule runs UTXOW for both tags (`Conway/Rules/Ledger.hs`
/// `runTestOnSignal`), and `validateScriptsWellFormedTxOuts` is part of it. A
/// block producer must not be able to park a malformed reference script in the
/// UTxO by tagging the carrying tx `is_valid = false`. (The tag disagrees with
/// the tx's empty script set, so the block is refused either way; what matters
/// is that the malformed-script predicate itself reports.)
#[test]
fn malformed_reference_script_is_reported_for_an_is_valid_false_tx() {
    let pv = 10;
    // `constr` in a 1.0.0 program: refused by `decodeTerm` at every PV.
    let bad = cbor_of((1, 0, 0), validator(constr_with_fields(1)));
    let good = cbor_of((1, 0, 0), validator(unit_body()));
    for (script, malformed) in [(bad, true), (good, false)] {
        let cbor = build_ref_script_tx_cbor(Some((2, &script)), Place::Output, false, 700);
        let mut tx = decode_spending_byron(era_id_for(pv), &cbor);
        tx.is_valid = false;

        let (ledger, utxo) = ref_script_ledger(pv);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        let got_mempool = errors
            .iter()
            .any(|e| matches!(e, ValidationError::MalformedReferenceScripts { .. }));
        let (ledger, _utxo) = ref_script_ledger(pv);
        let block = apply_single_tx_block(ledger, tx, pv);
        let got_block = block
            .as_ref()
            .err()
            .is_some_and(|e| e.contains("(MalformedReferenceScripts)"));
        assert_eq!(
            got_mempool, malformed,
            "[mempool] malformed={malformed}: got {errors:?}"
        );
        assert_eq!(
            got_block, malformed,
            "[block] malformed={malformed}: got {block:?}"
        );
    }
}
