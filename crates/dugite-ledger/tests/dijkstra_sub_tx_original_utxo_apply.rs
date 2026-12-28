//! #1497: a Dijkstra sub-transaction's spending and reference inputs must be in the
//! ORIGINAL UTxO (the UTxO before the transaction), through `apply_block(ValidateAll)`.
//!
//! cardano-ledger a88b60bdcf32 (the conformance pin), `eras/dijkstra/impl/src/Cardano/
//! Ledger/Dijkstra/Rules/SubUtxo.hs:250-253`, `dijkstraSubUtxoTransition`:
//!
//! ```haskell
//! let inputs = txBody ^. inputsTxBodyL
//! let refInputs = txBody ^. referenceInputsTxBodyL
//! runTest $ Shelley.validateBadInputsUTxO originalUtxo (inputs `Set.union` refInputs)
//! runTest $ Shelley.validateBadInputsUTxO (utxosUtxo utxoState) inputs
//! ```
//!
//! `originalUtxo` is captured once, before SUBLEDGERS (`Rules/Ledger.hs:366`), and
//! `utxoState` is the SUBLEDGERS `foldM` accumulator (`Rules/SubLedgers.hs:130-135`).
//! So a sub-transaction can neither spend nor reference an output an earlier sibling
//! created (not in `originalUtxo`), and cannot spend an original input an earlier
//! sibling consumed (not in `utxoState`). It CAN reference an original input an
//! earlier sibling consumed: reference inputs are checked against `originalUtxo` only.
//!
//! The top-level transaction runs after SUBLEDGERS (`Rules/Utxo.hs:392-396`):
//!
//! ```haskell
//! {- SpendInputsOf txTop ∪ RefInputsOf txTop ∪ CollInputsOf txTop ⊆ dom(utxo₀) -}
//! runTest $ Shelley.validateBadInputsUTxO originalUtxo allInputs
//! {- SpendInputsOf txTop ⊆ dom(utxo_s) — prevents double-spend with subtxs -}
//! runTest $ Shelley.validateBadInputsUTxO (utxosUtxo utxos) inputs
//! ```
//!
//! Every transaction here is built in memory, encoded with the production encoder and
//! decoded with the production decoder, then applied as a one-transaction Dijkstra block.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    NativeScript, OutputDatum, SubTransaction, Transaction, TransactionBody, TransactionInput,
    TransactionOutput, TransactionWitnessSet,
};
use dugite_primitives::value::{Lovelace, Value};
use dugite_serialization::{decode_transaction, encode_native_script, encode_transaction};

const DIJKSTRA_ERA_ID: u16 = 7;
const PV: u64 = 12;
const TOP_INPUT: [u8; 32] = [0x81; 32];
const A_INPUT: [u8; 32] = [0x82; 32];
const B_INPUT: [u8; 32] = [0x83; 32];
const REF_INPUT: [u8; 32] = [0x84; 32];

fn txin(id: [u8; 32]) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes(id),
        index: 0,
    }
}

fn native_hash(s: &NativeScript) -> Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(&encode_native_script(s));
    blake2b_224(&tagged)
}

/// Locks every original input: always true, supplied in the parent's witness set.
fn lock() -> NativeScript {
    NativeScript::ScriptAll(vec![])
}

fn out_to(payment: Credential, lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment,
        }),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn locked(lovelace: u64) -> TransactionOutput {
    out_to(Credential::Script(native_hash(&lock())), lovelace)
}

/// A key-locked output. Spending one needs a vkey witness that no transaction here
/// carries; the base dugite accepted a sibling's such output only because it never
/// resolved it for the witness check.
fn recipient(lovelace: u64) -> TransactionOutput {
    out_to(
        Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        lovelace,
    )
}

/// The original UTxO every case starts from.
fn original_utxo() -> Vec<(TransactionInput, TransactionOutput)> {
    vec![
        (txin(TOP_INPUT), locked(10_000_000)),
        (txin(A_INPUT), locked(5_000_000)),
        (txin(B_INPUT), locked(4_000_000)),
        (txin(REF_INPUT), locked(3_000_000)),
    ]
}

fn sub(inputs: Vec<TransactionInput>, refs: Vec<TransactionInput>, out: u64) -> SubTransaction {
    SubTransaction {
        tx_id: Hash32::ZERO,
        inputs,
        reference_inputs: refs,
        outputs: vec![recipient(out)],
        ..Default::default()
    }
}

/// Encode then decode, as a peer would send it; the decoder computes each sub-tx id.
fn wire(top_inputs: Vec<TransactionInput>, top_out: u64, subs: Vec<SubTransaction>) -> Transaction {
    let n = subs.len();
    let tx = Transaction {
        hash: Hash32::ZERO,
        era: Era::Dijkstra,
        body: TransactionBody {
            inputs: top_inputs,
            outputs: vec![recipient(top_out)],
            fee: Lovelace(2_000_000),
            sub_transactions: subs,
            ..Default::default()
        },
        witness_set: TransactionWitnessSet {
            native_scripts: vec![lock()],
            ..Default::default()
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    let bytes = encode_transaction(&tx);
    let decoded = decode_transaction(DIJKSTRA_ERA_ID, &bytes).expect("the transaction decodes");
    assert_eq!(decoded.era, Era::Dijkstra);
    assert_eq!(decoded.body.sub_transactions.len(), n);
    decoded
}

/// The id the decoder gives sub-transaction `s` (it hashes the sub-tx body).
fn sub_id(s: &SubTransaction) -> Hash32 {
    let tx = wire(vec![txin(TOP_INPUT)], 8_000_000, vec![s.clone()]);
    tx.body.sub_transactions[0].tx_id
}

fn output_of(s: &SubTransaction) -> TransactionInput {
    TransactionInput {
        transaction_id: sub_id(s),
        index: 0,
    }
}

fn block_of(tx: Transaction) -> Block {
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
                major: PV,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: Era::Dijkstra,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// Apply `tx` as a one-tx block over the original UTxO. On refusal the UTxO must be
/// untouched: every original entry still there, no sub-tx output created.
fn apply(tx: Transaction) -> Result<LedgerState, String> {
    let _drafts = dugite_ledger::eras::dijkstra_unjudged::drafts::JudgeWithDrafts::new();
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = PV;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    ledger.epoch_length = 100;
    for (input, output) in original_utxo() {
        ledger.utxo.utxo_set.insert(input, output);
    }
    let sub_outputs: Vec<TransactionInput> = tx
        .body
        .sub_transactions
        .iter()
        .map(|s| TransactionInput {
            transaction_id: s.tx_id,
            index: 0,
        })
        .collect();
    match ledger.apply_block(&block_of(tx), BlockValidationMode::ValidateAll) {
        Ok(_) => Ok(ledger),
        Err(e) => {
            for (input, _) in original_utxo() {
                assert!(
                    ledger.utxo.utxo_set.contains(&input),
                    "a refused block must leave {input} unspent"
                );
            }
            for input in sub_outputs {
                assert!(
                    !ledger.utxo.utxo_set.contains(&input),
                    "a refused block must not create {input}"
                );
            }
            Err(format!("{e:?}"))
        }
    }
}

/// Which UTxO a failure was checked against (the two `validateBadInputsUTxO` tests).
const ORIGINAL: &str = "(not in the original UTxO)";
const AFTER_SUBS: &str = "(not in the UTxO after earlier sub-transactions)";

/// Refused with exactly one failure: `needle {input}` against `against`.
fn refused_with(tx: Transaction, needle: &str, input: &TransactionInput, against: &str) -> String {
    let err = match apply(tx) {
        Ok(_) => panic!("the block must be refused with {needle} naming {input}"),
        Err(e) => e,
    };
    let want = format!("{needle} {{{input}}} {against}");
    assert!(err.contains(&want), "want `{want}`, got: {err}");
    for other in [ORIGINAL, AFTER_SUBS] {
        if other != against {
            assert!(!err.contains(other), "only `{want}` may fail, got: {err}");
        }
    }
    err
}

/// Sub-tx A spends an original input; sibling B spends A's output. Not in
/// `originalUtxo` (`SubUtxo.hs:252`).
#[test]
fn a_sub_tx_spending_a_sibling_output_is_refused() {
    let a = sub(vec![txin(A_INPUT)], vec![], 5_000_000);
    let a_out = output_of(&a);
    let b = sub(vec![a_out.clone()], vec![], 5_000_000);
    let tx = wire(vec![txin(TOP_INPUT)], 8_000_000, vec![a, b]);
    let err = refused_with(tx, "SubBadInputsUTxO", &a_out, ORIGINAL);
    eprintln!("sibling-output spend refused with: {err}");
}

/// Sub-tx A spends an original input; sibling B spends another original input and
/// REFERENCES A's output. Not in `originalUtxo` (`SubUtxo.hs:252`).
#[test]
fn a_sub_tx_referencing_a_sibling_output_is_refused() {
    let a = sub(vec![txin(A_INPUT)], vec![], 5_000_000);
    let a_out = output_of(&a);
    let b = sub(vec![txin(B_INPUT)], vec![a_out.clone()], 4_000_000);
    let tx = wire(vec![txin(TOP_INPUT)], 8_000_000, vec![a, b]);
    let err = refused_with(tx, "SubBadInputsUTxO", &a_out, ORIGINAL);
    eprintln!("sibling-output reference refused with: {err}");
}

/// Control: both siblings spend original inputs, one references an original input.
#[test]
fn sub_txs_spending_and_referencing_original_inputs_apply() {
    let a = sub(vec![txin(A_INPUT)], vec![txin(REF_INPUT)], 5_000_000);
    let b = sub(vec![txin(B_INPUT)], vec![], 4_000_000);
    let (a_out, b_out) = (output_of(&a), output_of(&b));
    let tx = wire(vec![txin(TOP_INPUT)], 8_000_000, vec![a, b]);
    let ledger = apply(tx).unwrap_or_else(|e| panic!("the block must apply, got: {e}"));
    let utxo = &ledger.utxo.utxo_set;
    for spent in [TOP_INPUT, A_INPUT, B_INPUT] {
        assert!(!utxo.contains(&txin(spent)), "{} spent", txin(spent));
    }
    assert!(
        utxo.contains(&txin(REF_INPUT)),
        "a reference input is not spent"
    );
    assert!(utxo.contains(&a_out) && utxo.contains(&b_out));
}

/// Two siblings spend the same original input. The second fails the accumulator test
/// (`SubUtxo.hs:253`): `SubBadInputsUTxO` naming that input.
#[test]
fn two_sub_txs_spending_the_same_original_input_are_refused() {
    let a = sub(vec![txin(A_INPUT)], vec![], 5_000_000);
    // A different body (so a different sub-tx id) spending the same input.
    let b = sub(vec![txin(A_INPUT)], vec![txin(REF_INPUT)], 5_000_000);
    let tx = wire(vec![txin(TOP_INPUT)], 8_000_000, vec![a, b]);
    let err = refused_with(tx, "SubBadInputsUTxO", &txin(A_INPUT), AFTER_SUBS);
    eprintln!("sibling double spend refused with: {err}");
}

/// Sibling B REFERENCES an original input that A spent. Reference inputs are checked
/// against `originalUtxo` only (`SubUtxo.hs:252`), so Haskell accepts.
#[test]
fn a_sub_tx_referencing_an_original_input_a_sibling_spent_applies() {
    let a = sub(vec![txin(A_INPUT)], vec![], 5_000_000);
    let b = sub(vec![txin(B_INPUT)], vec![txin(A_INPUT)], 4_000_000);
    let tx = wire(vec![txin(TOP_INPUT)], 8_000_000, vec![a, b]);
    let ledger = apply(tx).unwrap_or_else(|e| panic!("the block must apply, got: {e}"));
    assert!(!ledger.utxo.utxo_set.contains(&txin(A_INPUT)));
    assert!(!ledger.utxo.utxo_set.contains(&txin(B_INPUT)));
}

/// The TOP-level tx spends an original input a sub-tx spent (`Utxo.hs:396`, "prevents
/// double-spend with subtxs"): `BadInputsUTxO` naming that input.
#[test]
fn the_top_level_tx_spending_an_input_a_sub_tx_spent_is_refused() {
    let a = sub(vec![txin(A_INPUT)], vec![], 5_000_000);
    let tx = wire(vec![txin(TOP_INPUT), txin(A_INPUT)], 13_000_000, vec![a]);
    let err = refused_with(
        tx,
        "BadInputsUTxO",
        &txin(A_INPUT),
        "(not in the UTxO after the sub-transactions)",
    );
    eprintln!("top-level double spend refused with: {err}");
}

/// The TOP-level tx spends a sub-tx's output: not in `originalUtxo` (`Utxo.hs:393`).
#[test]
fn the_top_level_tx_spending_a_sub_tx_output_is_refused() {
    let a = sub(vec![txin(A_INPUT)], vec![], 5_000_000);
    let a_out = output_of(&a);
    let tx = wire(vec![txin(TOP_INPUT), a_out], 13_000_000, vec![a]);
    let err = apply(tx).expect_err("the block must be refused");
    eprintln!("top-level spend of a sub-tx output refused with: {err}");
}
