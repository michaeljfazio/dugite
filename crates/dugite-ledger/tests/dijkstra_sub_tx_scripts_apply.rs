//! #1286: a Dijkstra sub-transaction's needed scripts are checked against what the
//! transaction provides, at every level, through `apply_block(ValidateAll)`.
//!
//! cardano-ledger a88b60bd (the conformance pin; f649f975 and 95b369053fd3 are the same
//! but for a helper's name), `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Rules/
//! Utxow.hs:241-266`, `dijkstraUtxowTransition`:
//!
//! ```haskell
//! let allScriptHashesNeeded =
//!       Set.unions $
//!         topScriptHashesNeeded
//!           : (getScriptsHashesNeeded . scriptsNeededStAnnTx <$> subStAnnTxs)
//! ...
//! let witnessScripts =
//!       Map.keysSet (tx ^. witsTxL . scriptTxWitsL)
//!         <> foldMap (Map.keysSet . (^. witsTxL . scriptTxWitsL)) subTxs
//!     allRefScriptInputs = <top ref inputs> <> <top inputs>
//!       <> foldMap (\subTx -> <sub ref inputs> <> <sub inputs>) subTxs
//!     refScripts = Map.keysSet $ getReferenceScripts originalUtxo allRefScriptInputs
//! runTest $ Babbage.babbageMissingScripts pp allScriptHashesNeeded refScripts witnessScripts
//! ```
//!
//! and `babbageMissingScripts` (`eras/babbage/impl/src/Cardano/Ledger/Babbage/Rules/
//! Utxow.hs:200-208`) reports `ExtraneousScriptWitnessesUTXOW` then
//! `MissingScriptWitnessesUTXOW`. `dijkstraSubUtxowTransition` (`Rules/SubUtxow.hs:
//! 219-259`) has no missing-script test of its own; it evaluates native scripts from the
//! TOP-level provided set (`Dijkstra.hs:123, 130, 194`).
//!
//! Every transaction here is built in memory, encoded with the production encoder and
//! decoded with the production decoder, then applied as a one-transaction Dijkstra block.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, blake2b_224_tagged, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    NativeScript, OutputDatum, ScriptRef, SubTransaction, Transaction, TransactionBody,
    TransactionInput, TransactionOutput, TransactionWitnessSet,
};
use dugite_primitives::value::{Lovelace, Value};
use dugite_serialization::{decode_transaction, encode_native_script, encode_transaction};

const DIJKSTRA_ERA_ID: u16 = 7;
const PV: u64 = 12;
const TOP_INPUT: [u8; 32] = [0x71; 32];
const SUB_INPUT: [u8; 32] = [0x72; 32];
const REF_INPUT: [u8; 32] = [0x73; 32];
const SIBLING_INPUT: [u8; 32] = [0x74; 32];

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

fn recipient(lovelace: u64) -> TransactionOutput {
    out_to(
        Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        lovelace,
    )
}

/// The top-level input's lock: always true, and distinct from every script below.
fn top_script() -> NativeScript {
    NativeScript::ScriptAny(vec![NativeScript::ScriptAll(vec![])])
}
/// The sub-transaction input's native lock: always true.
fn sub_script() -> NativeScript {
    NativeScript::ScriptAll(vec![])
}
/// Always false.
fn failing_script() -> NativeScript {
    NativeScript::ScriptAny(vec![])
}
/// Always true, and needed by nobody.
fn unneeded_script() -> NativeScript {
    NativeScript::ScriptAll(vec![NativeScript::ScriptAll(vec![])])
}
/// Bytes standing in for a Plutus V3 script (never executed by these tests).
fn plutus() -> Vec<u8> {
    vec![0x01, 0x00, 0x00, 0x33, 0x22, 0x22, 0x20, 0x05]
}
fn plutus_hash() -> Hash28 {
    blake2b_224_tagged(3, &plutus())
}
fn other_plutus() -> Vec<u8> {
    vec![0x01, 0x00, 0x00, 0x33, 0x22, 0x22, 0x20, 0x06]
}

/// What locks the sub-transaction's input.
#[derive(Clone, Copy, Debug)]
enum Lock {
    Native,
    Failing,
    Plutus,
}

/// Where a script is supplied.
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    SubWitness,
    ParentWitness,
    SubReference,
    /// A reference input of the PARENT.
    ParentReference,
    /// The witness set of a SIBLING sub-transaction (which spends its own input).
    SiblingWitness,
}

struct Case {
    lock: Lock,
    /// Where the lock's script is supplied (none: not supplied at all).
    supplied: Option<At>,
    /// An extra, unneeded script in the sub-transaction's witness set.
    extra_in_sub: Option<Extra>,
}

#[derive(Clone, Copy, Debug)]
enum Extra {
    Native,
    Plutus,
}

fn lock_hash(lock: Lock) -> Hash28 {
    match lock {
        Lock::Native => native_hash(&sub_script()),
        Lock::Failing => native_hash(&failing_script()),
        Lock::Plutus => plutus_hash(),
    }
}

fn add_script(ws: &mut TransactionWitnessSet, lock: Lock) {
    match lock {
        Lock::Native => ws.native_scripts.push(sub_script()),
        Lock::Failing => ws.native_scripts.push(failing_script()),
        Lock::Plutus => ws.plutus_v3_scripts.push(plutus()),
    }
}

fn script_ref(lock: Lock) -> ScriptRef {
    match lock {
        Lock::Native => ScriptRef::native(sub_script()),
        Lock::Failing => ScriptRef::native(failing_script()),
        Lock::Plutus => ScriptRef::PlutusV3(plutus()),
    }
}

/// `(transaction, original UTxO)` for a case.
fn build(case: &Case) -> (Transaction, Vec<(TransactionInput, TransactionOutput)>) {
    let mut utxos = vec![
        (
            txin(TOP_INPUT),
            out_to(Credential::Script(native_hash(&top_script())), 10_000_000),
        ),
        (
            txin(SUB_INPUT),
            out_to(Credential::Script(lock_hash(case.lock)), 5_000_000),
        ),
    ];

    let mut sub = SubTransaction {
        tx_id: Hash32::ZERO,
        inputs: vec![txin(SUB_INPUT)],
        outputs: vec![recipient(5_000_000)],
        ..Default::default()
    };
    let mut parent_reference_inputs: Vec<TransactionInput> = vec![];
    let mut siblings: Vec<SubTransaction> = vec![];
    let mut parent_ws = TransactionWitnessSet {
        native_scripts: vec![top_script()],
        ..Default::default()
    };
    match case.supplied {
        None => {}
        Some(At::SubWitness) => add_script(&mut sub.witness_set, case.lock),
        Some(At::ParentWitness) => add_script(&mut parent_ws, case.lock),
        Some(At::SubReference) => {
            let mut holder = recipient(3_000_000);
            holder.script_ref = Some(script_ref(case.lock));
            utxos.push((txin(REF_INPUT), holder));
            sub.reference_inputs.push(txin(REF_INPUT));
        }
        Some(At::ParentReference) => {
            let mut holder = recipient(3_000_000);
            holder.script_ref = Some(script_ref(case.lock));
            utxos.push((txin(REF_INPUT), holder));
            parent_reference_inputs.push(txin(REF_INPUT));
        }
        Some(At::SiblingWitness) => {
            // The sibling spends an output locked by the parent's own (always-true)
            // script, which the parent's witness set already provides.
            utxos.push((
                txin(SIBLING_INPUT),
                out_to(Credential::Script(native_hash(&top_script())), 4_000_000),
            ));
            let mut sibling = SubTransaction {
                tx_id: Hash32::ZERO,
                inputs: vec![txin(SIBLING_INPUT)],
                outputs: vec![recipient(4_000_000)],
                ..Default::default()
            };
            add_script(&mut sibling.witness_set, case.lock);
            siblings.push(sibling);
        }
    }
    match case.extra_in_sub {
        None => {}
        Some(Extra::Native) => sub.witness_set.native_scripts.push(unneeded_script()),
        Some(Extra::Plutus) => sub.witness_set.plutus_v3_scripts.push(other_plutus()),
    }

    let tx = Transaction {
        hash: Hash32::ZERO,
        era: Era::Dijkstra,
        body: TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: vec![recipient(8_000_000)],
            fee: Lovelace(2_000_000),
            reference_inputs: parent_reference_inputs,
            sub_transactions: std::iter::once(sub).chain(siblings).collect(),
            ..Default::default()
        },
        witness_set: parent_ws,
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    // Through the production wire path: the ledger sees what a peer would send.
    let bytes = encode_transaction(&tx);
    let decoded = decode_transaction(DIJKSTRA_ERA_ID, &bytes).expect("the transaction decodes");
    assert_eq!(decoded.era, Era::Dijkstra);
    assert_eq!(
        decoded.body.sub_transactions.len(),
        1 + usize::from(case.supplied == Some(At::SiblingWitness))
    );
    (decoded, utxos)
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

/// Apply the case's transaction as a one-tx block; `Ok` or the error text.
fn apply(case: &Case) -> Result<(), String> {
    let _drafts = dugite_ledger::eras::dijkstra_unjudged::drafts::JudgeWithDrafts::new();
    let (tx, utxos) = build(case);
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = PV;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    ledger.epoch_length = 100;
    for (input, output) in utxos {
        ledger.utxo.utxo_set.insert(input, output);
    }
    let result = ledger
        .apply_block(&block_of(tx), BlockValidationMode::ValidateAll)
        .map_err(|e| format!("{e:?}"));
    let spent = !ledger.utxo.utxo_set.contains(&txin(SUB_INPUT));
    assert_eq!(
        result.is_ok(),
        spent,
        "an applied block spends the sub-tx input, a refused one leaves it"
    );
    result
}

fn rejected_with(case: &Case, needle: &str, hash: &Hash28) -> String {
    let err = match apply(case) {
        Ok(()) => panic!(
            "lock={:?} supplied={:?} extra={:?}: the block must be refused",
            case.lock, case.supplied, case.extra_in_sub
        ),
        Err(e) => e,
    };
    assert!(
        err.contains(needle) && err.contains(&hash.to_hex()),
        "lock={:?} supplied={:?} extra={:?}: want {needle} naming {}, got: {err}",
        case.lock,
        case.supplied,
        case.extra_in_sub,
        hash.to_hex()
    );
    err
}

fn accepted(case: &Case) {
    if let Err(e) = apply(case) {
        panic!(
            "lock={:?} supplied={:?} extra={:?}: the block must apply, got: {e}",
            case.lock, case.supplied, case.extra_in_sub
        );
    }
}

// ---------------------------------------------------------------------------
// Missing: a sub-tx spends a script-locked output and nobody supplies the script.
// ---------------------------------------------------------------------------

#[test]
fn native_locked_sub_tx_spend_without_the_script_is_refused() {
    let case = Case {
        lock: Lock::Native,
        supplied: None,
        extra_in_sub: None,
    };
    rejected_with(&case, "Missing script witness", &lock_hash(Lock::Native));
}

#[test]
fn plutus_locked_sub_tx_spend_without_the_script_is_refused() {
    let case = Case {
        lock: Lock::Plutus,
        supplied: None,
        extra_in_sub: None,
    };
    rejected_with(&case, "Missing script witness", &plutus_hash());
}

// ---------------------------------------------------------------------------
// Extraneous: a sub-tx's witness set carries a script no level needs.
// ---------------------------------------------------------------------------

#[test]
fn unneeded_native_script_in_a_sub_tx_witness_set_is_refused() {
    let case = Case {
        lock: Lock::Native,
        supplied: Some(At::SubWitness),
        extra_in_sub: Some(Extra::Native),
    };
    rejected_with(
        &case,
        "Extraneous script witness",
        &native_hash(&unneeded_script()),
    );
}

#[test]
fn unneeded_plutus_script_in_a_sub_tx_witness_set_is_refused() {
    let case = Case {
        lock: Lock::Native,
        supplied: Some(At::SubWitness),
        extra_in_sub: Some(Extra::Plutus),
    };
    rejected_with(
        &case,
        "Extraneous script witness",
        &blake2b_224_tagged(3, &other_plutus()),
    );
}

// ---------------------------------------------------------------------------
// Controls: the script is supplied, at any level, and holds.
// ---------------------------------------------------------------------------

#[test]
fn native_script_in_the_sub_tx_witness_set_applies() {
    accepted(&Case {
        lock: Lock::Native,
        supplied: Some(At::SubWitness),
        extra_in_sub: None,
    });
}

#[test]
fn native_script_on_a_sub_tx_reference_input_applies() {
    accepted(&Case {
        lock: Lock::Native,
        supplied: Some(At::SubReference),
        extra_in_sub: None,
    });
}

/// Haskell aggregates `witnessScripts` and `allScriptHashesNeeded` across levels, so the
/// parent's witness script satisfies the sub-tx's need and is NOT extraneous.
#[test]
fn native_script_in_the_parent_witness_set_satisfies_the_sub_tx() {
    accepted(&Case {
        lock: Lock::Native,
        supplied: Some(At::ParentWitness),
        extra_in_sub: None,
    });
}

// ---------------------------------------------------------------------------
// A supplied script is EVALUATED at the sub-tx level, wherever it was supplied.
// ---------------------------------------------------------------------------

#[test]
fn a_failing_native_script_fails_the_sub_tx_wherever_it_is_supplied() {
    for at in [
        At::SubWitness,
        At::SubReference,
        At::ParentWitness,
        At::ParentReference,
        At::SiblingWitness,
    ] {
        let case = Case {
            lock: Lock::Failing,
            supplied: Some(at),
            extra_in_sub: None,
        };
        rejected_with(
            &case,
            "SubScriptWitnessNotValidatingUTXOW",
            &lock_hash(Lock::Failing),
        );
    }
}

// ---------------------------------------------------------------------------
// Plutus supplied: Haskell requires a sub-tx redeemer and runs the script. dugite
// models neither, so it refuses rather than accept the spend unexecuted.
// ---------------------------------------------------------------------------

#[test]
fn plutus_locked_sub_tx_spend_with_the_script_is_refused_not_run() {
    // (A Plutus script in the PARENT's witness set is refused by the top-level Plutus
    // checks first, so only the sub-tx sources reach the sub-tx guard.)
    for at in [
        At::SubWitness,
        At::SubReference,
        At::ParentReference,
        At::SiblingWitness,
    ] {
        let case = Case {
            lock: Lock::Plutus,
            supplied: Some(at),
            extra_in_sub: None,
        };
        rejected_with(&case, "SubPlutusScriptsNotYetSupported", &plutus_hash());
    }
}

/// A native script supplied by the parent's reference input, or by a SIBLING
/// sub-transaction's witness set, satisfies the sub-tx's need (Haskell aggregates
/// `witnessScripts` and `allRefScriptInputs` over every level).
#[test]
fn native_script_from_a_parent_reference_or_a_sibling_satisfies_the_sub_tx() {
    for at in [At::ParentReference, At::SiblingWitness] {
        accepted(&Case {
            lock: Lock::Native,
            supplied: Some(at),
            extra_in_sub: None,
        });
    }
}

/// A Plutus script in the PARENT's witness set for a sub-tx's need is refused. The
/// top-level Plutus checks see it first; whichever rule fires, the block must not apply
/// and the sub-tx input must stay unspent.
#[test]
fn plutus_script_in_the_parent_witness_set_for_a_sub_tx_need_is_refused() {
    let case = Case {
        lock: Lock::Plutus,
        supplied: Some(At::ParentWitness),
        extra_in_sub: None,
    };
    let err = apply(&case).expect_err("the block must be refused");
    eprintln!("parent-witness Plutus refused with: {err}");
}
