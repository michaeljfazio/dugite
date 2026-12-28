//! dugite decodes every form of a Dijkstra transaction, and some of them have no rule yet. A
//! block with one must stop the ledger before anything of it is applied, in every mode and
//! whatever the transaction's `isValid`.

use dugite_ledger::eras::dijkstra_unjudged::unjudged_form;
use dugite_ledger::state::{BlockValidationMode, LedgerError, LedgerState};
use dugite_primitives::block::{Block, Point};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash28;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    AuxiliaryData, Certificate, NativeScript, ScriptRef, SubTransaction, Transaction,
};

/// A real block with one transaction, the registration of a pool with a BLS key.
fn block() -> Block {
    let cbor = include_bytes!(
        "../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131770082.cbor"
    );
    dugite_serialization::decode_block(cbor).expect("a real block")
}

fn pool_of(tx: &mut Transaction) -> &mut dugite_primitives::transaction::PoolParams {
    match &mut tx.body.certificates[..] {
        [Certificate::PoolRegistration(pool)] => pool,
        other => panic!("{other:?}"),
    }
}

/// The real transaction, in which everything has a rule.
fn judged() -> Transaction {
    block().transactions.remove(0)
}

type Change = fn(&mut Transaction);

fn v4_output(tx: &mut Transaction) -> dugite_primitives::transaction::TransactionOutput {
    let mut output = tx.body.outputs[0].clone();
    output.script_ref = Some(ScriptRef::PlutusV4(vec![1]));
    output
}

fn v4_data() -> AuxiliaryData {
    AuxiliaryData {
        metadata: Default::default(),
        native_scripts: vec![],
        plutus_v1_scripts: vec![],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_v4_scripts: vec![vec![1]],
        raw_cbor: None,
    }
}

fn with_sub(tx: &mut Transaction, sub: SubTransaction) {
    // Behind one that has nothing of the kind.
    tx.body.sub_transactions = vec![SubTransaction::default(), sub];
}

const UNJUDGED: [(&str, Change); 7] = [
    ("a PlutusV4 script", |tx| {
        let mut sub = SubTransaction::default();
        sub.witness_set.plutus_v4_scripts = vec![vec![1]];
        with_sub(tx, sub);
    }),
    ("a PlutusV4 script", |tx| {
        let sub = SubTransaction {
            auxiliary_data: Some(v4_data()),
            ..Default::default()
        };
        with_sub(tx, sub);
    }),
    ("a PlutusV4 script", |tx| {
        let sub = SubTransaction {
            outputs: vec![v4_output(tx)],
            ..Default::default()
        };
        with_sub(tx, sub);
    }),
    ("a PlutusV4 script", |tx| {
        tx.witness_set.plutus_v4_scripts = vec![vec![1]];
    }),
    ("a PlutusV4 script", |tx| {
        tx.auxiliary_data = Some(v4_data());
    }),
    ("a PlutusV4 script", |tx| {
        let output = v4_output(tx);
        tx.body.outputs.push(output);
    }),
    ("a PlutusV4 script", |tx| {
        tx.body.collateral_return = Some(v4_output(tx));
    }),
];

#[test]
fn a_block_with_an_unjudged_form_is_refused_and_changes_nothing() {
    for (form, change) in UNJUDGED {
        for is_valid in [true, false] {
            let mut block = block();
            let mut tx = judged();
            change(&mut tx);
            tx.is_valid = is_valid;
            // Behind a transaction that has nothing of the kind.
            block.transactions = vec![judged(), tx];
            for mode in [
                BlockValidationMode::ApplyOnly,
                BlockValidationMode::ValidateAll,
            ] {
                let mut params = ProtocolParameters::mainnet_defaults();
                params.protocol_version_major = 12;
                let mut ledger = LedgerState::new(params);
                let era = ledger.era;
                match ledger.apply_block(&block, mode) {
                    Err(LedgerError::UnjudgedTransaction {
                        slot,
                        tx_hash,
                        form: found,
                    }) => {
                        assert_eq!((slot, found), (block.slot().0, form));
                        assert_eq!(tx_hash, block.transactions[1].hash.to_hex());
                    }
                    other => panic!("{form}: {other:?}"),
                }
                assert_eq!(ledger.tip.point, Point::Origin);
                assert_eq!(ledger.era, era);
            }
        }
    }
}

#[test]
fn what_has_a_rule_is_not_held_back() {
    let mut tx = judged();
    let key = Credential::VerificationKey(Hash28::from_bytes([1; 28]));
    tx.body.guards = vec![key.clone()];
    tx.witness_set.native_scripts = vec![NativeScript::RequireGuard(key)];
    tx.witness_set.plutus_v3_scripts = vec![vec![1]];
    tx.body.sub_transactions = vec![SubTransaction::default()];
    assert_eq!(unjudged_form(&tx), None);
    // No other era has these forms, whatever the fields say.
    for (_, change) in UNJUDGED {
        let mut tx = judged();
        change(&mut tx);
        assert!(unjudged_form(&tx).is_some());
        tx.era = Era::Conway;
        assert_eq!(unjudged_form(&tx), None);
    }
}

/// The registration on the chain: cardano-node made the proof and took it.
#[test]
fn the_real_bls_pool_registration_proves_its_key() {
    use dugite_crypto::leios::proves_possession;
    let mut tx = judged();
    let mut key = pool_of(&mut tx).bls_key.clone().expect("a key");
    assert!(proves_possession(&key.public_key, &key.possession_proof));
    key.possession_proof[95] ^= 1;
    assert!(!proves_possession(&key.public_key, &key.possession_proof));
}
