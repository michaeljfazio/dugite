//! Dijkstra tx body key 26, `account_balance_intervals`, is keyed by `AccountAddress` bytes.
//!
//! cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2` (cardano-node 11.2.3):
//!
//! * `eras/dijkstra/impl/cddl/data/dijkstra.cddl` L855:
//!   `account_balance_intervals = {+ reward_account => account_balance_interval}` and
//!   `reward_account = bytes` (L495), the same key type as `withdrawals` (L562) and
//!   `direct_deposits` (L853).
//! * `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Scripts.hs` L715-719:
//!   `newtype AccountBalanceIntervals era = AccountBalanceIntervals
//!   {unAccountBalanceIntervals :: Map.Map AccountAddress (AccountBalanceInterval era)}`, deriving
//!   `EncCBOR`/`DecCBOR` through the newtype.
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Address.hs`: `EncCBOR AccountAddress` is
//!   `encCBOR . runPut . putAccountAddress` (a byte string, header `0xE0 .|. network`, bit 4 for a
//!   script credential, then the 28-byte hash); `Ord AccountAddress` is derived (network, then
//!   credential, script before key).
//!
//! The vectors are written by hand from those definitions, not produced by dugite's encoder.

use dugite_primitives::era::Era;
use dugite_primitives::transaction::AccountBalanceInterval;
use dugite_primitives::value::Lovelace;
use dugite_serialization::{decode_transaction, encode_transaction};

fn account(header: u8, fill: u8) -> Vec<u8> {
    let mut a = vec![header];
    a.extend_from_slice(&[fill; 28]);
    a
}

fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut v = vec![0x58, b.len() as u8];
    v.extend_from_slice(b);
    v
}

/// `[lower, null]` with a one-byte lower bound.
fn at_least(lower: u8) -> Vec<u8> {
    vec![0x82, lower, 0xf6]
}

/// `[lower, upper]`, one-byte bounds.
fn both(lower: u8, upper: u8) -> Vec<u8> {
    vec![0x82, lower, upper]
}

/// A standalone Dijkstra tx `[body, {}, null]` whose body is `{0: #6.258([]), 1: [], 2: 0,
/// 26: <key26>}`.
fn tx_with_key26(key26: &[u8]) -> Vec<u8> {
    let mut t = vec![0x83, 0xa4];
    t.extend([0x00, 0xd9, 0x01, 0x02, 0x80]);
    t.extend([0x01, 0x80]);
    t.extend([0x02, 0x00]);
    t.extend([0x18, 0x1a]);
    t.extend_from_slice(key26);
    t.extend([0xa0, 0xf6]);
    t
}

fn map_of(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut m = vec![0xa0 + entries.len() as u8];
    for (k, v) in entries {
        m.extend(cbor_bytes(k));
        m.extend_from_slice(v);
    }
    m
}

/// The decode path under test: the public standalone-transaction decoder.
fn decode(key26: &[u8]) -> Result<dugite_primitives::transaction::Transaction, String> {
    decode_transaction(7, &tx_with_key26(key26)).map_err(|e| e.to_string())
}

#[test]
fn haskell_shaped_account_address_keys_decode() {
    // Ledger (`Ord AccountAddress`) order: Testnet script, Testnet key, Mainnet script,
    // Mainnet key.
    let entries = vec![
        (account(0xF0, 0xB0), at_least(1)),
        (account(0xE0, 0xA0), both(2, 9)),
        (account(0xF1, 0xB1), at_least(3)),
        (account(0xE1, 0xA1), vec![0x82, 0xf6, 0x05]),
    ];
    let tx = decode(&map_of(&entries)).expect("a Haskell-shaped key 26 must decode");
    let m = &tx.body.account_balance_intervals;
    let get = |k: Vec<u8>| m.iter().find(|(a, _)| *a == k).map(|(_, i)| i.clone());
    assert_eq!(m.len(), 4);
    assert_eq!(
        get(account(0xE0, 0xA0)),
        Some(AccountBalanceInterval::closed_open(
            Lovelace(2),
            Lovelace(9)
        ))
    );
    assert_eq!(
        get(account(0xF1, 0xB1)),
        Some(AccountBalanceInterval::at_least(Lovelace(3)))
    );
    assert_eq!(
        get(account(0xE1, 0xA1)),
        Some(AccountBalanceInterval::below(Lovelace(5)))
    );
    // Decoded in wire order.
    assert_eq!(m[0].0, account(0xF0, 0xB0));
    assert_eq!(m[3].0, account(0xE1, 0xA1));
}

#[test]
fn encoder_writes_account_address_bytes_in_ledger_order() {
    // Input is deliberately NOT in ledger order; the encoder must write a `Map AccountAddress`
    // in `Ord AccountAddress` order, so the bytes equal the ordered vector below.
    let ordered = vec![
        (account(0xF0, 0xB0), at_least(1)),
        (account(0xE0, 0xA0), both(2, 9)),
        (account(0xF1, 0xB1), at_least(3)),
        (account(0xE1, 0xA1), vec![0x82, 0xf6, 0x05]),
    ];
    let mut shuffled = ordered.clone();
    shuffled.reverse();
    let mut tx = decode(&map_of(&shuffled)).expect("decode");
    tx.raw_cbor = None;
    tx.raw_body_cbor = None;
    tx.raw_witness_cbor = None;
    assert_eq!(
        hex::encode(encode_transaction(&tx)),
        hex::encode(tx_with_key26(&map_of(&ordered))),
        "key 26 must re-encode as bytes keys in ledger order"
    );
    assert_eq!(tx.era, Era::Dijkstra);
}

#[test]
fn same_credential_on_two_networks_is_two_keys() {
    let entries = vec![
        (account(0xE0, 0xA0), at_least(1)),
        (account(0xE1, 0xA0), at_least(2)),
    ];
    let tx = decode(&map_of(&entries)).expect("decode");
    assert_eq!(tx.body.account_balance_intervals.len(), 2);
}

#[test]
fn indefinite_length_map_decodes() {
    let mut m = vec![0xbf];
    m.extend(cbor_bytes(&account(0xE0, 0xA0)));
    m.extend(at_least(1));
    m.push(0xff);
    let tx = decode(&m).expect("decodeMap accepts an indefinite map");
    assert_eq!(tx.body.account_balance_intervals.len(), 1);
}

#[test]
fn a_credential_record_key_is_refused() {
    // The shape dugite used to read: `[kind, hash28]`. Haskell's key is a byte string.
    let mut m = vec![0xa1, 0x82, 0x00];
    m.extend(cbor_bytes(&[0xA0; 28]));
    m.extend(at_least(1));
    assert!(decode(&m).is_err(), "an array key is not an AccountAddress");
}

#[test]
fn malformed_account_address_keys_are_refused() {
    // `decodeAccountAddress`: exactly 29 bytes and `header .&. 0b11101110 == 0b11100000`.
    let mut with_junk = account(0xE0, 0xA0);
    with_junk.push(0x00);
    let bad_keys = [
        account(0xE0, 0xA0)[..28].to_vec(), // short
        with_junk,                          // trailing byte
        account(0x61, 0xA0),                // enterprise address header
        account(0xE2, 0xA0),                // network bits outside the account-address mask
        account(0x00, 0xA0),
    ];
    for key in bad_keys {
        let m = map_of(&[(key.clone(), at_least(1))]);
        assert!(
            decode(&m).is_err(),
            "key {} must be refused",
            hex::encode(&key)
        );
    }
}

#[test]
fn a_repeated_account_is_refused() {
    // `decodeMap` from decoder version 9: "Final number of elements ... does not match".
    let m = map_of(&[
        (account(0xE0, 0xA0), at_least(1)),
        (account(0xE0, 0xA0), at_least(2)),
    ]);
    assert!(decode(&m).is_err(), "a repeated key must be refused");
}

#[test]
fn an_empty_map_and_a_double_null_interval_are_refused() {
    assert!(
        decode(&[0xa0]).is_err(),
        "failOnNull: key 26 must be non-empty"
    );
    let m = map_of(&[(account(0xE0, 0xA0), vec![0x82, 0xf6, 0xf6])]);
    assert!(decode(&m).is_err(), "both bounds nil");
}
