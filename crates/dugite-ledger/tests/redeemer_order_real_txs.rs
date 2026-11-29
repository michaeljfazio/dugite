//! Phase 1 must index `Reward` and `Vote` redeemers in the LEDGER's order.
//!
//! The ledger's redeemer pointer is a position in a ledger collection:
//! `Reward` = position in `Map AccountAddress Coin`, `Vote` = position in
//! `Map Voter _`. Both order `ScriptHashObj` before `KeyHashObj`
//! (cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//! `Credential.hs:98-101`, `Address.hs:183-187`, `Alonzo/UTxO.hs:385-392`,
//! `Conway/Governance/Procedures.hs:338-342`, `Conway/UTxO.hs:85-87`).
//! dugite's containers iterate Key before Script, so indexing by iteration
//! order rejected valid txs with
//! `Missing <tag> redeemer at index N; Extra redeemer ... index M`.
//!
//! Every transaction below is a REAL preprod transaction that the Haskell node
//! accepted; the CBOR comes from Koios `tx_cbor` (see
//! `tests/fixtures/redeemer_order/README.md`). They run through the public
//! Phase 1 entry point `validate_transaction_with_context`, and the assertions
//! are scoped to the redeemer-index errors (`MissingRedeemer`,
//! `ExtraRedeemer`, `MissingSpendRedeemer`, `RedeemerIndexOutOfRange`).
//!
//! Each test carries a negative control: the same tx with one redeemer index
//! moved to a wrong position MUST produce redeemer errors. That proves the
//! redeemer checks actually ran on this input and are not vacuously green.

use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{
    validate_transaction_with_context, ValidationContext, ValidationError,
};
use dugite_primitives::address::Address;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    OutputDatum, RedeemerTag, ScriptRef, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::Value;
use dugite_serialization::decode_transaction;

const CONWAY_ERA_ID: u16 = 6;
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/redeemer_order");

fn hex_fixture(name: &str) -> Vec<u8> {
    let text = std::fs::read_to_string(format!("{FIXTURES}/{name}")).expect("fixture");
    hex::decode(text.trim()).expect("hex")
}

fn decode(name: &str) -> Transaction {
    let bytes = hex_fixture(name);
    let mut tx = decode_transaction(CONWAY_ERA_ID, &bytes).expect("decode real tx");
    tx.raw_cbor = Some(bytes);
    tx
}

fn params() -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = 10;
    p.protocol_version_minor = 0;
    p
}

fn run(tx: &Transaction, utxo: &UtxoSet) -> Vec<ValidationError> {
    let size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
    validate_transaction_with_context(
        tx,
        utxo,
        &params(),
        /* current_slot */ 100,
        size,
        None,
        ValidationContext::default(),
    )
    .err()
    .unwrap_or_default()
}

fn redeemer_errors(errors: &[ValidationError]) -> Vec<&ValidationError> {
    errors
        .iter()
        .filter(|e| {
            matches!(
                e,
                ValidationError::MissingRedeemer { .. }
                    | ValidationError::ExtraRedeemer { .. }
                    | ValidationError::MissingSpendRedeemer { .. }
                    | ValidationError::RedeemerIndexOutOfRange { .. }
            )
        })
        .collect()
}

/// Move the single redeemer with `tag` to `new_index`.
fn with_redeemer_index(tx: &Transaction, tag: RedeemerTag, new_index: u32) -> Transaction {
    let mut moved = tx.clone();
    let mut hit = 0;
    for r in moved.witness_set.redeemers.iter_mut() {
        if r.tag == tag {
            r.index = new_index;
            hit += 1;
        }
    }
    assert_eq!(hit, 1, "fixture has exactly one {tag:?} redeemer");
    // The wire redeemer bytes are not consulted by the redeemer-index checks.
    moved.witness_set.raw_redeemers_cbor = None;
    moved
}

// ---------------------------------------------------------------------------
// Vote (#1263)
// ---------------------------------------------------------------------------

/// Three voters: DRep key `0c383145..`, DRep native script `aef58176..`,
/// DRep PlutusV3 script `d1f8737a..`. One Vote redeemer `(4, 1)`.
///
/// Ledger order: script `aef5` (0), script `d1f8` (1), key `0c38` (2), so the
/// redeemer at index 1 belongs to the Plutus script `d1f8`. dugite's derived
/// order put the key voter first and named index 2 for `d1f8`.
fn assert_vote_tx_accepted(name: &str, expected_hash: &str) {
    let tx = decode(name);
    assert_eq!(tx.hash.to_hex(), expected_hash, "fixture is the real tx");
    assert_eq!(tx.body.voting_procedures.len(), 3);
    let redeemers = &tx.witness_set.redeemers;
    assert_eq!(redeemers.len(), 1);
    assert_eq!(
        (redeemers[0].tag.clone(), redeemers[0].index),
        (RedeemerTag::Vote, 1)
    );

    let utxo = UtxoSet::new();
    let errors = run(&tx, &utxo);
    let bad = redeemer_errors(&errors);
    assert!(
        bad.is_empty(),
        "Haskell accepted {expected_hash}; Phase 1 redeemer errors: {bad:?} (all: {errors:?})"
    );

    // Negative control: a Vote redeemer at the BYTE/derived-order position
    // (2) must be rejected as missing at 1 and extra at 2.
    let moved = with_redeemer_index(&tx, RedeemerTag::Vote, 2);
    let errors = run(&moved, &utxo);
    let bad = redeemer_errors(&errors);
    assert!(
        bad.iter().any(|e| matches!(
            e,
            ValidationError::MissingRedeemer { tag, index: 1, .. } if tag == "Vote"
        )),
        "control must report Missing Vote at 1, got {bad:?}"
    );
    assert!(
        bad.iter().any(|e| matches!(
            e,
            ValidationError::ExtraRedeemer { tag, index: 2 } if tag == "Vote"
        )),
        "control must report Extra Vote at 2, got {bad:?}"
    );
}

#[test]
fn preprod_vote_tx_341ff9ca_is_accepted() {
    assert_vote_tx_accepted(
        "tx_341ff9ca.hex",
        "341ff9cae97463757c9a0bd7a70edf908e7dcde7e5b48043f1626c69f0441e31",
    );
}

#[test]
fn preprod_vote_tx_396f8a9c_is_accepted() {
    assert_vote_tx_accepted(
        "tx_396f8a9c.hex",
        "396f8a9cce5785e000ab33c15f51a9e986f38e1c6f55a9610460ff3abaf59dbf",
    );
}

#[test]
fn preprod_vote_tx_3d6e3286_is_accepted() {
    assert_vote_tx_accepted(
        "tx_3d6e3286.hex",
        "3d6e3286b2ccc47054b1536b27f1e40e6705f695ae4cb5e2cb270bec23f31bea",
    );
}

// ---------------------------------------------------------------------------
// Reward (#1258)
// ---------------------------------------------------------------------------

const REWARD_TX: &str = "44c3ef4e2a05ad6c1d0dac3a3dcfb1fc7b9c567f861ad0aad75d8fcd77d019b4";

/// Resolve the 12 UTxOs (5 inputs, 7 reference inputs) from the Koios
/// `utxo_info` capture committed next to the tx.
fn reward_tx_utxos() -> UtxoSet {
    let text = std::fs::read_to_string(format!("{FIXTURES}/tx_44c3ef4e.utxos.json"))
        .expect("utxo fixture");
    let rows: serde_json::Value = serde_json::from_str(&text).expect("json");
    let mut set = UtxoSet::new();
    for row in rows.as_array().expect("array") {
        let tx_hash: [u8; 32] = hex::decode(row["tx_hash"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let address =
            Address::from_bytes(&hex::decode(row["address_hex"].as_str().unwrap()).unwrap())
                .expect("address");
        let script_ref = match &row["reference_script"] {
            serde_json::Value::Null => None,
            rs => {
                assert_eq!(rs["type"], "plutusV2");
                let bytes = hex::decode(rs["bytes"].as_str().unwrap()).unwrap();
                // The fixture is only trustworthy if the script hashes to the
                // credential Koios reports.
                assert_eq!(
                    dugite_primitives::hash::blake2b_224_tagged(2, &bytes).to_hex(),
                    rs["hash"].as_str().unwrap()
                );
                Some(ScriptRef::PlutusV2(bytes))
            }
        };
        set.insert(
            TransactionInput {
                transaction_id: Hash32::from_bytes(tx_hash),
                index: row["tx_index"].as_u64().unwrap() as u32,
            },
            TransactionOutput {
                address,
                value: Value::lovelace(row["lovelace"].as_u64().unwrap()),
                datum: OutputDatum::None,
                script_ref,
                is_legacy: false,
                raw_cbor: None,
            },
        );
    }
    set
}

/// Withdrawals: script account `f01411f2..` (amount 0) and key account
/// `e03cefec..` (amount 163,932); one Reward redeemer `(3, 0)`. Byte order is
/// key (0), script (1); ledger order is script (0), key (1). The tx also
/// carries 3 Spend, 4 Mint (with ref scripts) and 2 cert purposes, so this
/// exercises every purpose the tx uses, not only Reward.
#[test]
fn preprod_reward_tx_44c3ef4e_is_accepted() {
    let tx = decode("tx_44c3ef4e.hex");
    assert_eq!(tx.hash.to_hex(), REWARD_TX, "fixture is the real tx");
    let accounts: Vec<Vec<u8>> = tx.body.withdrawals.keys().cloned().collect();
    assert_eq!(accounts.len(), 2);
    assert_eq!(
        accounts[0][0], 0xe0,
        "byte order lists the key account first"
    );
    assert_eq!(accounts[1][0], 0xf0);

    let utxo = reward_tx_utxos();
    let errors = run(&tx, &utxo);
    let bad = redeemer_errors(&errors);
    assert!(
        bad.is_empty(),
        "Haskell accepted {REWARD_TX}; Phase 1 redeemer errors: {bad:?} (all: {errors:?})"
    );

    // Negative control: Reward at the byte-order position of the script
    // account (1) must be rejected as missing at 0 and extra at 1.
    let moved = with_redeemer_index(&tx, RedeemerTag::Reward, 1);
    let errors = run(&moved, &utxo);
    let bad = redeemer_errors(&errors);
    assert!(
        bad.iter().any(|e| matches!(
            e,
            ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Reward"
        )),
        "control must report Missing Reward at 0, got {bad:?}"
    );
    assert!(
        bad.iter().any(|e| matches!(
            e,
            ValidationError::ExtraRedeemer { tag, index: 1 } if tag == "Reward"
        )),
        "control must report Extra Reward at 1, got {bad:?}"
    );
}
