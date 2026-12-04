//! A transaction whose auxiliary data has an outer shape its era's decoder does not accept
//! must not reach validation (#1169).
//!
//! `9f a0 81 83 05 19 07d0 00 ff` is an indefinite array around `[5, 2000, 0]`, an
//! `InvalidHereafter 2000` declared as an array of three: it fails `matchSize`
//! (`Decoder.hs:1408-1416`), yet the decoder skipped the contents of any outer shape it did not
//! recognise, so the transaction passed `validate_transaction_with_context`. Haskell's aux-data
//! decoder takes a map, a definite 2-array or tag 259 and decodes what is inside
//! (`Alonzo/TxAuxData.hs:217-261`, `:302-313`, cardano-ledger
//! f649f9751074d2ab3de033fc3912f29c9862c1f5).
//!
//! The transaction is a valid, balanced spend of a script-locked output (the witness carries
//! the script that locks it) with the auxiliary-data hash in the body. Each shape that the era
//! accepts validates with no errors, so the refusals are about the aux data and nothing else in
//! the fixture.

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::LedgerState;
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{blake2b_224, blake2b_256, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
use dugite_primitives::value::Value;
use dugite_serialization::decode_transaction;

const LOCKED_ID: [u8; 32] = [0x71; 32];
const FEE: u64 = 2_000_000;
const VALUE: u64 = 400_000_000;
const TTL: u64 = 1_000;

/// `(era id, protocol version major, name)` of the eras whose aux data this exercises.
const ERAS: [(u16, u64, &str); 6] = [
    (1, 2, "Shelley"),
    (2, 3, "Allegra"),
    (3, 4, "Mary"),
    (4, 5, "Alonzo"),
    (5, 7, "Babbage"),
    (6, 10, "Conway"),
];

/// `[1, []]`: `all of []`, satisfied by every transaction and defined in every era. Locks the
/// spent output and rides in the witness set.
const LOCK_SCRIPT: [u8; 3] = [0x82, 0x01, 0x80];

fn script_hash(script: &[u8]) -> dugite_primitives::hash::Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(script);
    blake2b_224(&tagged)
}

fn h(s: &str) -> Vec<u8> {
    hex::decode(s.replace(' ', "")).unwrap()
}

fn tx_cbor(era_id: u16, aux: &[u8]) -> Vec<u8> {
    let mut body = vec![0xa5, 0x00, 0x81, 0x82, 0x58, 0x20];
    body.extend_from_slice(&LOCKED_ID);
    // The output is `[address, coin]` before Babbage and `{0: address, 1: coin}` from it.
    if era_id >= 5 {
        body.extend_from_slice(&[0x00, 0x01, 0x81, 0xa2, 0x00, 0x58, 0x1d, 0x61]);
        body.extend_from_slice(&[0xbb; 28]);
        body.extend_from_slice(&[0x01, 0x1a]);
    } else {
        body.extend_from_slice(&[0x00, 0x01, 0x81, 0x82, 0x58, 0x1d, 0x61]);
        body.extend_from_slice(&[0xbb; 28]);
        body.push(0x1a);
    }
    body.extend_from_slice(&((VALUE - FEE) as u32).to_be_bytes());
    body.extend_from_slice(&[0x02, 0x1a]);
    body.extend_from_slice(&(FEE as u32).to_be_bytes());
    body.extend_from_slice(&[0x03, 0x19]);
    body.extend_from_slice(&(TTL as u16).to_be_bytes());
    body.extend_from_slice(&[0x07, 0x58, 0x20]);
    body.extend_from_slice(blake2b_256(aux).as_bytes());
    let mut ws = vec![0xa1, 0x01, 0x81];
    ws.extend_from_slice(&LOCK_SCRIPT);
    // Shelley, Allegra and Mary are `ShelleyTx` (`[body, witnesses, aux]`, no `isValid`);
    // Alonzo and later carry the flag.
    let has_is_valid = era_id >= 4;
    let mut t = vec![if has_is_valid { 0x84 } else { 0x83 }];
    t.extend(body);
    t.extend(ws);
    if has_is_valid {
        t.push(0xf5);
    }
    t.extend_from_slice(aux);
    t
}

fn validation_errors(era_id: u16, pv: u64, tx_bytes: &[u8]) -> Vec<String> {
    let tx = decode_transaction(era_id, tx_bytes).expect("decodes");
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let mut utxo = UtxoSet::new();
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes(LOCKED_ID),
        index: 0,
    };
    let locked = TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(script_hash(&LOCK_SCRIPT)),
        }),
        value: Value::lovelace(VALUE),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    ledger.utxo.utxo_set.insert(input.clone(), locked.clone());
    utxo.insert(input, locked);
    validate_transaction_with_context(
        &tx,
        &utxo,
        &ledger.epochs.protocol_params,
        100,
        tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64),
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
    .iter()
    .map(|e| e.to_string())
    .collect()
}

const GOOD: &str = "82 05 19 07d0";
const BAD: &str = "83 05 19 07d0 00";

/// The shapes the era accepts, with a correctly sized script.
fn valid_shapes(era_id: u16) -> Vec<(&'static str, Vec<u8>)> {
    let mut shapes = vec![("metadata map", h("a1 00 01"))];
    if era_id >= 2 {
        shapes.push(("[metadata, scripts]", h(&format!("82 a0 81 {GOOD}"))));
    }
    if era_id >= 4 {
        shapes.push(("tag 259", h(&format!("d9 0103 a1 01 81 {GOOD}"))));
    }
    shapes
}

/// Shapes no era accepts, each around the oversized script where it can carry one.
fn refused_shapes() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("indefinite array", h(&format!("9f a0 81 {BAD} ff"))),
        (
            "indefinite array, good script",
            h(&format!("9f a0 81 {GOOD} ff")),
        ),
        ("array of three", h(&format!("83 a0 81 {BAD} 00"))),
        (
            "array of three, good script",
            h(&format!("83 a0 81 {GOOD} 00")),
        ),
        ("array of one", h("81 a0")),
        ("definite array, bad script", h(&format!("82 a0 81 {BAD}"))),
        ("tag 259, bad script", h(&format!("d9 0103 a1 01 81 {BAD}"))),
        ("tag 258", h(&format!("d9 0102 a1 01 81 {GOOD}"))),
        ("integer", h("01")),
        ("byte string", h("40")),
    ]
}

#[test]
fn every_accepted_shape_validates_with_no_errors() {
    for (era_id, pv, name) in ERAS {
        for (label, aux) in valid_shapes(era_id) {
            let errors = validation_errors(era_id, pv, &tx_cbor(era_id, &aux));
            assert!(errors.is_empty(), "{name} {label}: {errors:?}");
        }
    }
}

#[test]
fn a_shape_no_era_accepts_never_reaches_validation() {
    for (era_id, _, name) in ERAS {
        for (label, aux) in refused_shapes() {
            let r = decode_transaction(era_id, &tx_cbor(era_id, &aux));
            assert!(r.is_err(), "{name} {label}: decoded");
        }
    }
}

#[test]
fn shapes_valid_in_a_later_era_are_refused_in_an_earlier_one() {
    // Shelley: a bare metadata map only.
    for aux in [
        h(&format!("82 a0 81 {GOOD}")),
        h(&format!("d9 0103 a1 01 81 {GOOD}")),
    ] {
        assert!(decode_transaction(1, &tx_cbor(1, &aux)).is_err());
    }
    // Allegra and Mary: no tag 259.
    for era_id in [2, 3] {
        let aux = h(&format!("d9 0103 a1 01 81 {GOOD}"));
        assert!(decode_transaction(era_id, &tx_cbor(era_id, &aux)).is_err());
    }
}
