//! A vkey witness covers a Byron input whose address root is the key's hash.
//!
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//!
//! * `eras/shelley/impl/src/Cardano/Ledger/Shelley/UTxO.hs` L216-227,
//!   `inputAuthors`: `AddrBootstrap bootAddr -> Set.insert (asWitness
//!   (bootstrapKeyHash bootAddr)) ans`; `bootstrapKeyHash` is the raw Byron
//!   `addrRoot` (`libs/cardano-ledger-core/src/Cardano/Ledger/Address.hs`
//!   L400-408).
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Core.hs` L538-544,
//!   `keyHashWitnessesTxWits`: `Set.map witVKeyHash (addrTxWitsL)` UNION
//!   `Set.map bootstrapWitKeyHash (bootAddrTxWitsL)`.
//! * `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Utxow.hs` L412-423,
//!   `validateNeededWitnesses`: fails only on `Set.difference needed
//!   witsKeyHashes`.
//!
//! The eight transactions are real preprod Conway transactions (blocks
//! 3,158,876 .. 3,166,218), every one accepted by cardano-node. Each spends
//! Byron-address inputs and carries ONLY vkey witnesses (witness-set key 0, no
//! key 2), and `blake2b_224(vkey)` equals the Byron address root.
//! Provenance: see `tests/fixtures/byron_input_vkey_witness/README.md`.

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::LedgerState;
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::{AssetName, Value};
use dugite_serialization::decode_transaction;

const CONWAY_ERA_ID: u16 = 6;
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/byron_input_vkey_witness"
);

struct Case {
    hash: String,
    slot: u64,
    tx: Transaction,
    cbor_len: u64,
}

fn load_json(name: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(format!("{FIXTURES}/{name}")).expect("fixture");
    serde_json::from_str(&text).expect("json")
}

fn txin(spec: &str) -> TransactionInput {
    let (id, ix) = spec.split_once('#').expect("txid#ix");
    TransactionInput {
        transaction_id: Hash32::from_bytes(hex::decode(id).unwrap().try_into().unwrap()),
        index: ix.parse().unwrap(),
    }
}

fn utxo_set() -> UtxoSet {
    let utxos = load_json("utxos.json");
    let mut set = UtxoSet::new();
    for u in utxos["utxos"].as_array().unwrap() {
        let input = txin(&format!(
            "{}#{}",
            u["tx_hash"].as_str().unwrap(),
            u["tx_index"]
        ));
        let mut value = Value::lovelace(u["lovelace"].as_str().unwrap().parse().unwrap());
        for a in u["asset_list"].as_array().unwrap() {
            let policy = Hash28::from_bytes(
                hex::decode(a["policy_id"].as_str().unwrap())
                    .unwrap()
                    .try_into()
                    .unwrap(),
            );
            let name = AssetName(hex::decode(a["asset_name"].as_str().unwrap()).unwrap());
            let qty: u64 = a["quantity"].as_str().unwrap().parse().unwrap();
            value
                .multi_asset
                .entry(policy)
                .or_default()
                .insert(name, qty);
        }
        set.insert(
            input,
            TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: hex::decode(u["address_bytes_hex"].as_str().unwrap()).unwrap(),
                }),
                value,
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
    }
    set
}

fn cases() -> Vec<Case> {
    let txs = load_json("txs.json");
    txs["txs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let cbor = hex::decode(t["cbor_hex"].as_str().unwrap()).unwrap();
            let tx = decode_transaction(CONWAY_ERA_ID, &cbor).expect("decode");
            let hash = t["tx_hash"].as_str().unwrap().to_owned();
            assert_eq!(tx.hash.to_hex(), hash, "decoded hash is the on-chain tx id");
            Case {
                hash,
                slot: t["absolute_slot"].as_u64().unwrap(),
                tx,
                cbor_len: cbor.len() as u64,
            }
        })
        .collect()
}

/// Preprod at epoch 196: Conway, PV10, the Shelley-family fee coefficients.
fn params() -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = 10;
    p.protocol_version_minor = 0;
    p.min_fee_a = 44;
    p.min_fee_b = 155_381;
    p
}

fn errors_for(tx: &Transaction, slot: u64, cbor_len: u64, utxo: &UtxoSet) -> Vec<ValidationError> {
    let p = params();
    let mut ledger = LedgerState::new(p.clone());
    ledger.epochs.protocol_params = p.clone();
    validate_transaction_with_context(
        tx,
        utxo,
        &p,
        slot,
        cbor_len,
        Some(&SlotConfig::preprod()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
}

fn is_missing_witness(e: &ValidationError) -> bool {
    matches!(
        e,
        ValidationError::MissingInputWitness(_)
            | ValidationError::MissingWithdrawalWitness(_)
            | ValidationError::MissingRequiredSigner(_)
    )
}

#[test]
fn fixtures_have_the_shape_the_issue_describes() {
    let cases = cases();
    assert_eq!(cases.len(), 8);
    let utxo = utxo_set();
    for c in &cases {
        let ws = &c.tx.witness_set;
        assert!(
            ws.bootstrap_witnesses.is_empty(),
            "{}: only vkey witnesses",
            c.hash
        );
        assert!(!ws.vkey_witnesses.is_empty(), "{}", c.hash);
        for input in &c.tx.body.inputs {
            let out = utxo.lookup(input).expect("input resolves");
            assert!(
                matches!(out.address, Address::Byron(_)),
                "{}: Byron input",
                c.hash
            );
        }
    }
}

#[test]
fn real_preprod_txs_with_byron_inputs_and_vkey_witnesses_have_no_missing_witness() {
    let utxo = utxo_set();
    for c in cases() {
        let errors = errors_for(&c.tx, c.slot, c.cbor_len, &utxo);
        let missing: Vec<_> = errors.iter().filter(|e| is_missing_witness(e)).collect();
        assert!(
            missing.is_empty(),
            "{}: cardano-node accepted this tx; missing-witness errors {missing:?} (all {errors:?})",
            c.hash
        );
    }
}

#[test]
fn real_preprod_txs_pass_phase1_entirely() {
    let utxo = utxo_set();
    for c in cases() {
        let errors = errors_for(&c.tx, c.slot, c.cbor_len, &utxo);
        assert!(
            errors.is_empty(),
            "{}: cardano-node accepted this tx; got {errors:?}",
            c.hash
        );
    }
}

/// Negative control on the real transactions: with the vkey witnesses removed,
/// the same transaction MUST fail with the missing-witness error for the root.
#[test]
fn real_preprod_txs_without_their_vkey_witness_are_rejected() {
    let utxo = utxo_set();
    for c in cases() {
        let mut tx = c.tx.clone();
        let keys: Vec<[u8; 28]> = tx
            .witness_set
            .vkey_witnesses
            .iter()
            .map(|w| *blake2b_224(&w.vkey).as_bytes())
            .collect();
        tx.witness_set.vkey_witnesses.clear();
        let errors = errors_for(&tx, c.slot, c.cbor_len, &utxo);
        let missing: Vec<String> = errors
            .iter()
            .filter_map(|e| match e {
                ValidationError::MissingInputWitness(h) => Some(h.clone()),
                _ => None,
            })
            .collect();
        assert!(!missing.is_empty(), "{}: got {errors:?}", c.hash);
        for k in keys {
            let hex_k: String = k.iter().map(|b| format!("{b:02x}")).collect();
            assert!(
                missing.contains(&hex_k),
                "{}: root {hex_k} must be reported missing, got {missing:?}",
                c.hash
            );
        }
    }
}
