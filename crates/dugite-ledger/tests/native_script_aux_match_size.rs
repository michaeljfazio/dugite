//! A Conway PV10 transaction whose AUXILIARY-DATA native script declares the wrong outer
//! array size must not reach validation.
//!
//! The script `83 05 19 07d0 00` is `[5, 2000, 0]`: `InvalidHereafter 2000` written as an
//! array of three. Haskell decodes auxiliary-data scripts with the era's `Timelock`
//! decoder (`Alonzo/TxAuxData.hs:245-257`, `decodeStrictSeq decCBOR`), a `decodeRecordSum`
//! whose `matchSize` (`Decoder.hs:1408-1416`) fails on a size mismatch
//! (cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5). Dugite decoded this aux data
//! with a dialect that skipped the check, so such a transaction passed
//! `validate_transaction_with_context`, while the same script in the witness set was refused.
//!
//! The transaction is a valid, balanced spend of a script-locked output (the witness
//! carries the script that locks it) with the auxiliary-data hash in the body. The control
//! carries a correctly sized aux script and validates with no errors, so the refusal is
//! about the script and nothing else in the fixture.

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
const CONWAY_ERA_ID: u16 = 6;

/// `[5, 2000]`: valid until slot 2000. Locks the spent output and rides in the witness set.
const LOCK_SCRIPT: [u8; 5] = [0x82, 0x05, 0x19, 0x07, 0xd0];
/// `[5, 2000, 0]`.
const OVERSIZED: [u8; 6] = [0x83, 0x05, 0x19, 0x07, 0xd0, 0x00];

fn script_hash(script: &[u8]) -> dugite_primitives::hash::Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(script);
    blake2b_224(&tagged)
}

/// `#6.259 {1: [script]}`, or the ShelleyMa `[{}, [script]]`.
fn aux_data(script: &[u8], post_alonzo: bool) -> Vec<u8> {
    let mut a = if post_alonzo {
        vec![0xd9, 0x01, 0x03, 0xa1, 0x01, 0x81]
    } else {
        vec![0x82, 0xa0, 0x81]
    };
    a.extend_from_slice(script);
    a
}

fn tx_cbor(aux_script: &[u8], post_alonzo: bool) -> Vec<u8> {
    let aux = aux_data(aux_script, post_alonzo);
    let mut body = vec![0xa5, 0x00, 0x81, 0x82, 0x58, 0x20];
    body.extend_from_slice(&LOCKED_ID);
    body.extend_from_slice(&[0x00, 0x01, 0x81, 0xa2, 0x00, 0x58, 0x1d, 0x61]);
    body.extend_from_slice(&[0xbb; 28]);
    body.extend_from_slice(&[0x01, 0x1a]);
    body.extend_from_slice(&((VALUE - FEE) as u32).to_be_bytes());
    body.extend_from_slice(&[0x02, 0x1a]);
    body.extend_from_slice(&(FEE as u32).to_be_bytes());
    body.extend_from_slice(&[0x03, 0x19]);
    body.extend_from_slice(&(TTL as u16).to_be_bytes());
    body.extend_from_slice(&[0x07, 0x58, 0x20]);
    body.extend_from_slice(blake2b_256(&aux).as_bytes());
    let mut ws = vec![0xa1, 0x01, 0x81];
    ws.extend_from_slice(&LOCK_SCRIPT);
    let mut t = vec![0x84];
    t.extend(body);
    t.extend(ws);
    t.push(0xf5);
    t.extend(aux);
    t
}

fn validation_errors(tx_bytes: &[u8]) -> Vec<String> {
    let tx = decode_transaction(CONWAY_ERA_ID, tx_bytes).expect("decodes");
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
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

#[test]
fn a_correctly_sized_aux_script_validates() {
    for post_alonzo in [true, false] {
        let errors = validation_errors(&tx_cbor(&LOCK_SCRIPT, post_alonzo));
        assert!(errors.is_empty(), "post_alonzo={post_alonzo}: {errors:?}");
    }
}

#[test]
fn an_aux_script_with_a_wrong_declared_size_never_reaches_validation() {
    for post_alonzo in [true, false] {
        let bytes = tx_cbor(&OVERSIZED, post_alonzo);
        let err = decode_transaction(CONWAY_ERA_ID, &bytes)
            .map(|_| ())
            .expect_err("a Conway tx with [5, 2000, 0] in its aux data must not decode");
        assert!(
            err.to_string().contains("declared array(3)"),
            "post_alonzo={post_alonzo}: {err}"
        );
    }
}
