//! A Plutus collection error other than `BadTranslation` refuses the block in
//! the Alonzo era too, and a language with no cost model is `NoCostModel` in
//! every era, for either `is_valid` tag.
//!
//! cardano-ledger 95b369053fd3 (cardano-node 11.2.x):
//!
//! * `Alonzo/Rules/Utxos.hs` L168-187 `scriptsTransition`:
//!   `failOnNonEmpty (either (NonEmpty.filter isNotBadTranslation) (const [])
//!   scriptsWithContext) CollectErrors`. Only `BadTranslation` is filtered, so
//!   `NoRedeemer`, `NoWitness` and `NoCostModel` raise `CollectErrors`.
//!   `alonzoEvalScriptsTxValid` (L189) and `alonzoEvalScriptsTxInvalid` (L222)
//!   both go through it.
//! * `Alonzo/Plutus/Evaluate.hs` L142-166:
//!   `costModel <- maybe (Left (NoCostModel lang)) Right $ Map.lookup lang $
//!   costModelsValid costModels`.
//! * `Babbage/Rules/Utxos.hs` L139-155 (`expectScriptsToPass`) and L201-215
//!   (`babbageEvalScriptsTxInvalid`), reused by Conway: every collect error,
//!   `BadTranslation` included, raises `CollectErrors`.
//!
//! Before this was enforced an Alonzo block carrying a PlutusV1 script with no
//! V1 cost model was applied (`warn!`, trusting the chain), while the same block
//! in Babbage was refused.

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction, ValidationError};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224_tagged, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    CostModels, ExUnits, OutputDatum, PlutusData, Redeemer, RedeemerTag, Transaction,
    TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet, VKeyWitness,
};
use dugite_primitives::value::{AssetName, Lovelace, Value};
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone, Copy, Debug)]
struct Row {
    era: Era,
    pv: u64,
}

const ALONZO: Row = Row {
    era: Era::Alonzo,
    pv: 6,
};
const BABBAGE: Row = Row {
    era: Era::Babbage,
    pv: 8,
};
const CONWAY: Row = Row {
    era: Era::Conway,
    pv: 9,
};
const ROWS: [Row; 3] = [ALONZO, BABBAGE, CONWAY];

const FEE: u64 = 2_000_000;
const FUND_VALUE: u64 = 100_000_000;
const COLLATERAL_VALUE: u64 = 10_000_000;
const KEY_SEED: [u8; 32] = [7u8; 32];
const TX_HASH: [u8; 32] = [0xC0; 32];

fn txin(tag: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }
}

/// PlutusV1 minting policy `\_ _ -> ()`.
fn script_bytes() -> Vec<u8> {
    let unit = Term::Const(Constant::Unit);
    let body = Term::Lam(Rc::new(Term::Lam(Rc::new(unit))));
    Program {
        version: Program::version_triple(1, 0, 0),
        term: body,
    }
    .to_cbor()
    .expect("encode script")
}

fn params(row: Row, with_v1_cost_model: bool) -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = row.pv;
    p.cost_models = CostModels {
        plutus_v1: with_v1_cost_model.then(|| vec![100; 166]),
        ..Default::default()
    };
    p
}

fn key_hash() -> Hash28 {
    dugite_crypto::keys::PaymentSigningKey::from_bytes(&KEY_SEED)
        .unwrap()
        .verification_key()
        .hash()
}

fn vkey_witness() -> VKeyWitness {
    let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&KEY_SEED).unwrap();
    VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(&TX_HASH),
    }
}

fn out(address: Credential, value: Value) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: address,
        }),
        value,
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: true,
        raw_cbor: None,
    }
}

struct Built {
    utxos: Vec<(TransactionInput, TransactionOutput)>,
    tx: Transaction,
    params: ProtocolParameters,
    spent: TransactionInput,
}

impl Built {
    fn utxo_set(&self) -> UtxoSet {
        let mut s = UtxoSet::new();
        for (i, o) in &self.utxos {
            s.insert(i.clone(), o.clone());
        }
        s
    }
}

/// A transaction minting one token under a PlutusV1 policy that is in the
/// witness set. `with_redeemer = false` leaves the script without its redeemer.
fn build(row: Row, with_v1_cost_model: bool, with_redeemer: bool, is_valid: bool) -> Built {
    let bytes = script_bytes();
    let hash = blake2b_224_tagged(1, &bytes);
    let fund = txin(0x10);
    let collateral = txin(0x11);
    let utxos = vec![
        (
            fund.clone(),
            out(
                Credential::VerificationKey(key_hash()),
                Value::lovelace(FUND_VALUE),
            ),
        ),
        (
            collateral.clone(),
            out(
                Credential::VerificationKey(key_hash()),
                Value::lovelace(COLLATERAL_VALUE),
            ),
        ),
    ];
    let mut out_value = Value::lovelace(FUND_VALUE - FEE);
    out_value
        .multi_asset
        .entry(hash)
        .or_default()
        .insert(AssetName(b"T".to_vec()), 1);
    let mut body = TransactionBody {
        inputs: vec![fund.clone()],
        outputs: vec![out(
            Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
            out_value,
        )],
        fee: Lovelace(FEE),
        ttl: None,
        certificates: vec![],
        withdrawals: BTreeMap::new(),
        auxiliary_data_hash: None,
        validity_interval_start: None,
        mint: BTreeMap::new(),
        script_data_hash: None,
        collateral: vec![],
        required_signers: vec![],
        network_id: None,
        collateral_return: None,
        total_collateral: None,
        reference_inputs: vec![],
        update: None,
        voting_procedures: BTreeMap::new(),
        proposal_procedures: vec![],
        treasury_value: None,
        donation: None,
        sub_transactions: vec![],
        starting_account_balance_intervals: Vec::new(),
        required_top_level_guards: Vec::new(),
        account_balance_intervals: vec![],
        direct_deposits: BTreeMap::new(),
        guards: vec![],
    };
    body.mint
        .entry(hash)
        .or_default()
        .insert(AssetName(b"T".to_vec()), 1);
    let mut witness_set = TransactionWitnessSet {
        vkey_witnesses: vec![vkey_witness()],
        native_scripts: vec![],
        bootstrap_witnesses: vec![],
        plutus_v1_scripts: vec![bytes],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_v4_scripts: Vec::new(),
        plutus_data: vec![],
        redeemers: vec![],
        raw_redeemers_cbor: None,
        raw_plutus_data_cbor: None,
        original_script_data_hash: None,
    };
    let p = params(row, with_v1_cost_model);
    body.collateral = vec![collateral];
    if with_redeemer {
        witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Mint,
            index: 0,
            data: PlutusData::Integer(0.into()),
            ex_units: ExUnits {
                mem: 1_000_000,
                steps: 500_000_000,
            },
        });
        body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
            &witness_set.redeemers,
            &[],
            &p.cost_models,
            true,
            false,
            false,
            None,
            None,
            row.pv >= 9,
        ));
    }
    let tx = Transaction {
        era: row.era,
        hash: Hash32::from_bytes(TX_HASH),
        body,
        witness_set,
        is_valid,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    Built {
        utxos,
        tx,
        params: p,
        spent: fund,
    }
}

fn block_of(tx: Transaction, row: Row) -> Block {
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
                major: row.pv,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: row.era,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// Apply `b` as a one-transaction block under `ValidateAll`.
fn apply_one(b: &Built, row: Row) -> (LedgerState, Result<(), String>) {
    let mut ledger = LedgerState::new(b.params.clone());
    ledger.epochs.protocol_params = b.params.clone();
    ledger.epoch_length = 100;
    for (i, o) in &b.utxos {
        ledger.utxo.utxo_set.insert(i.clone(), o.clone());
    }
    let r = ledger
        .apply_block(
            &block_of(b.tx.clone(), row),
            BlockValidationMode::ValidateAll,
        )
        .map_err(|e| format!("{e:?}"));
    (ledger, r)
}

fn admit(b: &Built) -> Result<(), Vec<ValidationError>> {
    validate_transaction(
        &b.tx,
        &b.utxo_set(),
        &b.params,
        100,
        600,
        Some(&SlotConfig::preview()),
    )
}

/// Control: with a V1 cost model the fixture applies in every era, so every
/// refusal below is the missing cost model's doing and not another defect of
/// the fixture.
#[test]
fn control_with_a_cost_model_the_transaction_applies_and_is_admitted() {
    for row in ROWS {
        let b = build(row, true, true, true);
        let (ledger, r) = apply_one(&b, row);
        r.unwrap_or_else(|e| panic!("{row:?}: applies: {e}"));
        assert!(!ledger.utxo.utxo_set.contains(&b.spent), "{row:?}");
        admit(&b).unwrap_or_else(|e| panic!("{row:?}: admitted: {e:?}"));

        // The `is_valid = false` twin: the script passes, so it is a tag
        // mismatch in Haskell; what matters here is only that the cost model is
        // not the reason it is refused.
        let b = build(row, true, true, false);
        let (_, r) = apply_one(&b, row);
        // Applied today; once a tag mismatch is block-fatal it is refused as
        // `PassedUnexpectedly`. Either way not as a collection error.
        if let Err(e) = r {
            assert!(
                e.contains("PassedUnexpectedly") && !e.contains("Phase2CollectErrors"),
                "{row:?}: refused as a tag mismatch, not for the cost model: {e}"
            );
        }
    }
}

/// `NoCostModel` refuses the block in every era, for either tag.
#[test]
fn a_missing_cost_model_refuses_the_block_in_every_era() {
    for row in ROWS {
        for is_valid in [true, false] {
            let b = build(row, false, true, is_valid);
            let (ledger, r) = apply_one(&b, row);
            let label = format!("{row:?} is_valid={is_valid}");
            let e = r.expect_err(&format!("{label}: the block is refused"));
            assert!(
                e.contains("Phase2CollectErrors") && e.contains("NoCostModel"),
                "{label}: refused for the collection error: {e}"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&b.spent),
                "{label}: nothing consumed"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&txin(0x11)),
                "{label}: collateral not consumed"
            );
        }
    }
}

/// The mempool refuses it too, in every era, for either tag.
#[test]
fn a_missing_cost_model_is_refused_by_mempool_admission_in_every_era() {
    for row in ROWS {
        for is_valid in [true, false] {
            let b = build(row, false, true, is_valid);
            let errors = admit(&b).expect_err(&format!("{row:?} is_valid={is_valid}: refused"));
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::Phase2NoCostModel { .. })),
                "{row:?} is_valid={is_valid}: {errors:?}"
            );
        }
    }
}

/// `NoRedeemer`: a Plutus script that is provided and needed but has no
/// redeemer. Haskell reaches `NoRedeemer` only after UTXOW's
/// `hasExactSetOfRedeemers` (`Alonzo/Rules/Utxow.hs`) has already refused it;
/// either way the block is refused, in every era.
#[test]
fn a_script_without_a_redeemer_refuses_the_block_in_every_era() {
    for row in ROWS {
        for is_valid in [true, false] {
            let b = build(row, true, false, is_valid);
            let (ledger, r) = apply_one(&b, row);
            let label = format!("{row:?} is_valid={is_valid}");
            let e = r.expect_err(&format!("{label}: the block is refused"));
            assert!(
                e.contains("BlockTxValidationFailed") && e.contains("Missing Mint redeemer"),
                "{label}: refused by Phase-1 for the missing redeemer: {e}"
            );
            assert!(
                !e.contains("Phase2CollectErrors"),
                "{label}: not a Phase-2 error: {e}"
            );
            assert!(ledger.utxo.utxo_set.contains(&b.spent), "{label}");
        }
    }
}

/// Mempool REVALIDATION skips Phase-2 on an unchanged protocol version and cost models, and must
/// run it again when either changed (`reapply_tx_for_mempool_with_phase2`): a transaction
/// admitted under the old basis could otherwise be forged into a block as `is_valid = true`
/// with a script that no longer evaluates the same. The transaction is Phase-1-clean and has a
/// redeemer; with no slot configuration an EVALUATED Phase-2 reports `MissingSlotConfig`, a
/// skipped one reports nothing, so the two modes are told apart by their verdict.
#[test]
fn mempool_revalidation_reruns_phase2_only_when_the_basis_changed() {
    use dugite_ledger::validation::{reapply_tx_for_mempool_with_phase2, ValidationContext};
    for row in ROWS {
        let b = build(row, true, true, true);
        let run = |rerun: bool| {
            reapply_tx_for_mempool_with_phase2(
                &b.tx,
                &b.utxo_set(),
                &b.params,
                100,
                600,
                None,
                ValidationContext::default(),
                rerun,
            )
        };
        run(false).unwrap_or_else(|e| panic!("{row:?}: skipped Phase-2 passes: {e:?}"));
        // A transaction admitted before the node recorded any basis (a fresh process whose
        // first block changes the protocol version or cost models): `None` must re-run it.
        let rerun_for_unknown_basis =
            dugite_ledger::validation::Phase2Basis::of(&b.params).invalidates(None);
        assert!(
            rerun_for_unknown_basis,
            "{row:?}: unknown basis fails closed"
        );
        let errors = run(rerun_for_unknown_basis)
            .expect_err(&format!("{row:?}: Phase-2 runs again for an unknown basis"));
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingSlotConfig)),
            "{row:?}: the re-run reached the evaluator: {errors:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The script-integrity hash of a used language with no cost model (#1518).
// ---------------------------------------------------------------------------
//
// cardano-ledger 95b369053fd3 `Alonzo/PParams.hs` L571-572:
// `costModelEncoding = serialize' version $ maybe encodeNull encodeCostModel
// costModel`, and L561-564 for PlutusV1:
// `LangDepView (serialize' version (serialize' version lang))
// (serialize' version costModelEncoding)`. `mkScriptIntegrity`
// (`Alonzo/Tx.hs` L473) builds the view for EVERY used language, and
// `encodeLangViews` (`PParams.hs` L575-583) writes each one. So for a used
// PlutusV1 script with no V1 cost model, the language views are the bytes
// `a1 41 00 41 f6`: map(1), key bstr(0x00), value bstr(0xf6).
//
// UTXOW (`Alonzo/Rules/Utxow.hs` L382-384) checks that hash BEFORE collection
// (L378-381 note that `NoCostModel` is raised later, from
// `collectTwoPhaseScriptInputs`), so a transaction that declares the Haskell
// hash passes the integrity check and is then refused as `NoCostModel`, while
// one that declares the hash with the view left out fails the integrity check.

/// The hash Haskell computes, assembled byte by byte so the test does not
/// route through the function under test: `blake2b_256(redeemers ||
/// languageViews)` with no datums term.
fn haskell_hash_for_missing_v1_model(b: &Built, row: Row) -> Hash32 {
    let mut preimage =
        dugite_serialization::encode_redeemers(&b.tx.witness_set.redeemers, row.pv >= 9);
    preimage.extend_from_slice(&[0xa1, 0x41, 0x00, 0x41, 0xf6]);
    dugite_primitives::hash::blake2b_256(&preimage)
}

/// The hash dugite computed before: the used language skipped, empty map.
fn hash_with_the_view_left_out(b: &Built, row: Row) -> Hash32 {
    let mut preimage =
        dugite_serialization::encode_redeemers(&b.tx.witness_set.redeemers, row.pv >= 9);
    preimage.push(0xa0);
    dugite_primitives::hash::blake2b_256(&preimage)
}

/// The Haskell hash passes the integrity check and the transaction is then
/// refused for the missing cost model, in every era, through both the
/// mempool path and block apply.
#[test]
fn the_haskell_hash_for_a_missing_cost_model_passes_the_integrity_check() {
    for row in ROWS {
        let mut b = build(row, false, true, true);
        b.tx.body.script_data_hash = Some(haskell_hash_for_missing_v1_model(&b, row));

        let errors = admit(&b).expect_err(&format!("{row:?}: refused"));
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::ScriptDataHashMismatch { .. })),
            "{row:?}: the Haskell hash must satisfy the integrity check: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::Phase2NoCostModel { .. })),
            "{row:?}: refused for the cost model: {errors:?}"
        );

        let (_, r) = apply_one(&b, row);
        let e = r.expect_err(&format!("{row:?}: the block is refused"));
        assert!(
            e.contains("Phase2CollectErrors") && e.contains("NoCostModel"),
            "{row:?}: block refused for the collection error, not the hash: {e}"
        );
    }
}

/// The hash with the view left out (what dugite used to expect) is the
/// integrity failure, and the failure carries the Haskell value as expected.
#[test]
fn the_hash_with_the_view_left_out_fails_the_integrity_check() {
    for row in ROWS {
        let mut b = build(row, false, true, true);
        let wrong = hash_with_the_view_left_out(&b, row);
        let right = haskell_hash_for_missing_v1_model(&b, row);
        assert_ne!(wrong, right);
        b.tx.body.script_data_hash = Some(wrong);

        let errors = admit(&b).expect_err(&format!("{row:?}: refused"));
        let mismatch = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::ScriptDataHashMismatch { actual, .. } => Some(actual.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{row:?}: integrity failure expected: {errors:?}"));
        assert_eq!(
            mismatch,
            right.to_hex(),
            "{row:?}: the computed hash carries the null view"
        );

        let (_, r) = apply_one(&b, row);
        let e = r.expect_err(&format!("{row:?}: the block is refused"));
        assert!(
            e.contains("Script data hash mismatch"),
            "{row:?}: block refused by the integrity check: {e}"
        );
    }
}
