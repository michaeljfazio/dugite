//! A Conway transaction carrying native-script tag 6 (`RequireGuard`) never reaches
//! validation: Haskell's Conway `Timelock` decoder rejects it
//! (`Allegra/Scripts.hs:245`, `decRaw n = Invalid n`; tag 6 is decoded only by
//! `Dijkstra/Scripts.hs:291`, cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5).
//!
//! The production admission path (`dugite-node/src/node/serve.rs`, N2C `LocalTxSubmission`)
//! is `decode_transaction(era_id, bytes)` then `validate_transaction_with_context`; a decode
//! failure is `TxValidationError::DecodeFailed`. [`admit`] is that pipeline. On the code
//! before the fix a spend of an output locked by `any[[6, [0, h]], [5, 2000]]` decoded and
//! validated with no errors, so a block producer would have admitted it to its mempool and
//! forged a block the Haskell network rejects.

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::LedgerState;
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{blake2b_224, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{OutputDatum, ScriptRef, TransactionInput, TransactionOutput};
use dugite_primitives::value::Value;
use dugite_serialization::decode_transaction;
use minicbor::Encoder;

const INPUT_ID: [u8; 32] = [0x41; 32];
const FEE: u64 = 2_000_000;
const INPUT_VALUE: u64 = 400_000_000;
const TTL: u64 = 1_000;
const CONWAY_ERA_ID: u16 = 6;
const DIJKSTRA_ERA_ID: u16 = 7;

/// `any[[6, [0, h]], [5, 2000]]`
fn tag6_script() -> Vec<u8> {
    let mut v = vec![0x82, 0x02, 0x82, 0x82, 0x06, 0x82, 0x00, 0x58, 0x1c];
    v.extend_from_slice(&[0x33; 28]);
    v.extend_from_slice(&[0x82, 0x05, 0x19, 0x07, 0xd0]);
    v
}

/// `any[[4, 7], [5, 2000]]`: the same shape without tag 6.
fn plain_script() -> Vec<u8> {
    let mut v = vec![0x82, 0x02, 0x82, 0x82, 0x04, 0x07];
    v.extend_from_slice(&[0x82, 0x05, 0x19, 0x07, 0xd0]);
    v
}

fn native_script_hash(script: &[u8]) -> dugite_primitives::hash::Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(script);
    blake2b_224(&tagged)
}

fn script_locked_output(script: &[u8]) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(native_script_hash(script)),
        }),
        value: Value::lovelace(INPUT_VALUE),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// Where the script goes. `Witness` spends the script-locked input; the others spend a
/// plain input and attach the script as data.
#[derive(Clone, Copy, Debug)]
enum Site {
    Witness,
    ReferenceScript,
    AuxData,
}

const SITES: [Site; 3] = [Site::Witness, Site::ReferenceScript, Site::AuxData];

/// Wire CBOR of a spend of `INPUT_ID#0` (`ttl = TTL`) carrying `script` at `site`.
fn tx_cbor(era_id: u16, script: &[u8], site: Site) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    let is_conway = era_id != DIJKSTRA_ERA_ID;
    // `#6.259 {1: [script]}`
    let mut aux = vec![0xd9, 0x01, 0x03, 0xa1, 0x01, 0x81];
    aux.extend_from_slice(script);
    let has_aux = matches!(site, Site::AuxData);
    enc.array(if is_conway { 4 } else { 3 }).unwrap();
    enc.map(if has_aux { 5 } else { 4 }).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    enc.array(2).unwrap();
    enc.bytes(&INPUT_ID).unwrap();
    enc.u8(0).unwrap();
    enc.u8(1).unwrap();
    enc.array(1).unwrap();
    {
        let ref_script = matches!(site, Site::ReferenceScript);
        enc.map(if ref_script { 3 } else { 2 }).unwrap();
        enc.u8(0).unwrap();
        let mut recipient = vec![0x61u8];
        recipient.extend_from_slice(&[0xBB; 28]);
        enc.bytes(&recipient).unwrap();
        enc.u8(1).unwrap();
        enc.u64(INPUT_VALUE - FEE).unwrap();
        if ref_script {
            let mut inner = vec![0x82, 0x00];
            inner.extend_from_slice(script);
            enc.u8(3).unwrap();
            enc.tag(minicbor::data::Tag::new(24)).unwrap();
            enc.bytes(&inner).unwrap();
        }
    }
    enc.u8(2).unwrap();
    enc.u64(FEE).unwrap();
    enc.u8(3).unwrap();
    enc.u64(TTL).unwrap();
    if has_aux {
        // key 7: `auxiliary_data_hash`
        enc.u8(7).unwrap();
        enc.bytes(dugite_primitives::hash::blake2b_256(&aux).as_ref())
            .unwrap();
    }
    match site {
        Site::Witness => {
            enc.map(1).unwrap();
            enc.u8(1).unwrap();
            enc.array(1).unwrap();
            enc.writer_mut().extend_from_slice(script);
        }
        _ => {
            enc.map(0).unwrap();
        }
    }
    if is_conway {
        enc.bool(true).unwrap();
    }
    match site {
        Site::AuxData => enc.writer_mut().extend_from_slice(&aux),
        _ => {
            enc.null().unwrap();
        }
    }
    buf
}

/// The admission pipeline of `serve.rs`: decode, then validate against the ledger.
/// `Err(decode_error)` when the bytes do not decode; `Ok(validation_errors)` otherwise.
fn admit(era_id: u16, cbor: &[u8], script: &[u8], site: Site) -> Result<Vec<String>, String> {
    let mut tx = decode_transaction(era_id, cbor).map_err(|e| e.to_string())?;
    // The spent input is at the fixture Byron address: it needs its witness.
    tx.witness_set
        .vkey_witnesses
        .push(dugite_ledger::byron_fixture::witness(&tx.hash));

    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes(INPUT_ID),
        index: 0,
    };
    let locked = match site {
        // The witness case spends an output locked by the script itself.
        Site::Witness => script_locked_output(script),
        _ => TransactionOutput {
            // Payload with no extractable root: no witness is required.
            address: dugite_ledger::byron_fixture::address(),
            ..script_locked_output(script)
        },
    };
    ledger.utxo.utxo_set.insert(input.clone(), locked.clone());
    let mut utxo = UtxoSet::new();
    utxo.insert(input, locked);

    let errors = validate_transaction_with_context(
        &tx,
        &utxo,
        &ledger.epochs.protocol_params,
        100,
        cbor.len() as u64,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default();
    Ok(errors.iter().map(|e| e.to_string()).collect())
}

/// The Conway tx is refused at decode, so it never reaches `validate_transaction_with_context`
/// or the mempool, whichever site carries the script.
#[test]
fn conway_tx_with_tag6_is_refused_before_validation() {
    for site in SITES {
        let script = tag6_script();
        let cbor = tx_cbor(CONWAY_ERA_ID, &script, site);
        match admit(CONWAY_ERA_ID, &cbor, &script, site) {
            Err(e) => assert!(
                e.contains("not a valid key: 6"),
                "{site:?}: expected the `Invalid 6` decode error, got: {e}"
            ),
            Ok(errors) => {
                panic!("{site:?}: Conway tx with tag 6 was ADMITTED (errors: {errors:?})")
            }
        }
    }
}

/// Control: the same transactions with a legal script decode and validate clean, so the
/// refusal above is the script and nothing else in the fixture.
#[test]
fn control_conway_tx_without_tag6_is_admitted() {
    for site in SITES {
        let script = plain_script();
        let cbor = tx_cbor(CONWAY_ERA_ID, &script, site);
        let errors = admit(CONWAY_ERA_ID, &cbor, &script, site)
            .unwrap_or_else(|e| panic!("{site:?}: decode failed: {e}"));
        assert!(errors.is_empty(), "{site:?}: validation errors: {errors:?}");
    }
}

/// Dijkstra decodes the same script at every site.
#[test]
fn dijkstra_tx_with_tag6_decodes() {
    for site in SITES {
        let script = tag6_script();
        let cbor = tx_cbor(DIJKSTRA_ERA_ID, &script, site);
        let tx = decode_transaction(DIJKSTRA_ERA_ID, &cbor)
            .unwrap_or_else(|e| panic!("Dijkstra {site:?}: {e}"));
        let found = match site {
            Site::Witness => tx.witness_set.native_scripts.len(),
            Site::ReferenceScript => tx
                .body
                .outputs
                .iter()
                .filter(|o| matches!(o.script_ref, Some(ScriptRef::NativeScript { .. })))
                .count(),
            Site::AuxData => tx
                .auxiliary_data
                .as_ref()
                .map_or(0, |a| a.native_scripts.len()),
        };
        assert_eq!(found, 1, "Dijkstra {site:?}: the script decoded");
    }
}
