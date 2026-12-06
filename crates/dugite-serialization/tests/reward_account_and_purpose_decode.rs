//! Reward accounts and redeemer purposes.
//!
//! * cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`, `Cardano/Ledger/Address.hs`
//!   `fromCborAccountAddress` (L913-916) and `decodeAccountAddressT` (L938-955): a reward account
//!   (`Withdrawals`, `DirectDeposits`, `PoolParams`' reward account, a proposal's return
//!   account, a `TreasuryWithdrawals` key) is 29 bytes, `header .&. 0b11101110 == 0b11100000`
//!   (`0xE0 0xE1 0xF0 0xF1`), no byte after the credential, in EVERY era. dugite kept the raw
//!   bytes, and the ledger looks a withdrawal up by bytes 1..29 and two header bits, so a key
//!   with junk after it, or with another header, named a registered account.
//! * `Alonzo/Scripts.hs` L405-413, `DecCBORGroup (AlonzoPlutusPurpose f era)`: tags 0-3 only
//!   (`Unexpected tag for AlonzoPlutusPurpose`); Babbage reuses it. Conway adds 4 and 5.

use dugite_serialization::{decode_block, decode_block_minimal, decode_transaction};

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut v = if b.len() < 24 {
        vec![0x40 + b.len() as u8]
    } else {
        vec![0x58, b.len() as u8]
    };
    v.extend_from_slice(b);
    v
}

fn standalone(era_id: u16, body: &[u8]) -> Vec<u8> {
    let (head, tail): (u8, &[u8]) = match era_id {
        1..=3 => (0x83, &[0xa0, 0xf6]),
        4..=6 => (0x84, &[0xa0, 0xf5, 0xf6]),
        7 => (0x83, &[0xa0, 0xf6]),
        _ => unreachable!(),
    };
    let mut t = vec![head];
    t.extend_from_slice(body);
    t.extend_from_slice(tail);
    t
}

fn block(vector: &str, body: &[u8], witnesses: &[u8]) -> Vec<u8> {
    let full = load_vector(vector);
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap();
    let n = d.array().unwrap().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let mut blk = vec![0x82, era as u8, 0x80 + n as u8];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x81);
    blk.extend_from_slice(body);
    blk.push(0x81);
    blk.extend_from_slice(witnesses);
    blk.push(0xa0);
    if n == 5 {
        blk.push(0x80);
    }
    blk
}

const ERAS: &[(u16, &str)] = &[(1, "shelley"), (4, "alonzo"), (5, "babbage"), (6, "conway")];

fn account(header: u8, len: usize) -> Vec<u8> {
    if len == 0 {
        return vec![];
    }
    let mut a = vec![header];
    a.extend(std::iter::repeat_n(0xcc, len - 1));
    a
}

/// (label, bytes, valid)
fn accounts() -> Vec<(&'static str, Vec<u8>, bool)> {
    vec![
        ("0xe0", account(0xe0, 29), true),
        ("0xe1", account(0xe1, 29), true),
        ("0xf0", account(0xf0, 29), true),
        ("0xf1", account(0xf1, 29), true),
        ("junk after", account(0xe1, 30), false),
        ("28 bytes", account(0xe1, 28), false),
        ("base header 0x01", account(0x01, 29), false),
        ("enterprise header 0x61", account(0x61, 29), false),
        ("0xe2", account(0xe2, 29), false),
        ("0xe8", account(0xe8, 29), false),
        ("0xe3", account(0xe3, 29), false),
        ("0xd1", account(0xd1, 29), false),
        ("empty", account(0, 0), false),
    ]
}

fn body_with_withdrawal(acct: &[u8]) -> Vec<u8> {
    let mut b = vec![
        0xa5, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00, 0x05, 0xa1,
    ];
    b.extend(cbor_bytes(acct));
    b.push(0x00);
    b
}

fn body_with_pool_reward_account(acct: &[u8]) -> Vec<u8> {
    let mut cert = vec![0x8a, 0x03];
    cert.extend(cbor_bytes(&[0x11; 28]));
    cert.extend(cbor_bytes(&[0x22; 32]));
    cert.extend([0x00, 0x00, 0xd8, 0x1e, 0x82, 0x01, 0x02]);
    cert.extend(cbor_bytes(acct));
    cert.extend([0x80, 0x80, 0xf6]);
    let mut b = vec![
        0xa5, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00, 0x04, 0x81,
    ];
    b.extend(cert);
    b
}

fn proposal(acct: &[u8], action: &[u8]) -> Vec<u8> {
    let mut p = vec![0x84, 0x00];
    p.extend(cbor_bytes(acct));
    p.extend_from_slice(action);
    p.extend([0x82, 0x60]);
    p.extend(cbor_bytes(&[0x66; 32]));
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x14, 0x81];
    b.extend(p);
    b
}

#[test]
fn withdrawals_and_pool_reward_accounts_must_be_account_addresses_in_every_era() {
    for (label, acct, valid) in accounts() {
        for (what, body) in [
            ("withdrawal", body_with_withdrawal(&acct)),
            ("pool reward account", body_with_pool_reward_account(&acct)),
        ] {
            for &(era_id, vector) in ERAS {
                let tx = decode_transaction(era_id, &standalone(era_id, &body));
                let blk = block(vector, &body, &[0xa0]);
                let full = decode_block(&blk);
                let minimal = decode_block_minimal(&blk);
                let ctx = format!("{what} {label} era {era_id}");
                if valid {
                    tx.unwrap_or_else(|e| panic!("{ctx}: tx refused: {e}"));
                    full.unwrap_or_else(|e| panic!("{ctx}: block refused: {e}"));
                    minimal.unwrap_or_else(|e| panic!("{ctx}: minimal refused: {e}"));
                } else {
                    assert!(tx.is_err(), "{ctx}: tx submission must refuse");
                    assert!(full.is_err(), "{ctx}: decode_block must refuse");
                    assert!(minimal.is_err(), "{ctx}: decode_block_minimal must refuse");
                }
            }
        }
    }
    // Dijkstra carries withdrawals (key 5) too
    for (label, acct, valid) in accounts() {
        assert_eq!(
            decode_transaction(7, &standalone(7, &body_with_withdrawal(&acct))).is_ok(),
            valid,
            "dijkstra withdrawal {label}"
        );
    }
}

#[test]
fn proposal_return_accounts_and_treasury_withdrawal_keys_must_be_account_addresses() {
    let good = account(0xe1, 29);
    let info = vec![0x81, 0x06];
    let treasury = |acct: &[u8]| {
        let mut a = vec![0x83, 0x02, 0xa1];
        a.extend(cbor_bytes(acct));
        a.extend([0x01, 0xf6]);
        a
    };
    for era_id in [6u16, 7] {
        let ok = |body: &[u8]| decode_transaction(era_id, &standalone(era_id, body)).is_ok();
        assert!(
            ok(&proposal(&good, &info)),
            "era {era_id}: good return account"
        );
        assert!(
            ok(&proposal(&good, &treasury(&good))),
            "era {era_id}: good treasury key"
        );
        for (label, bad, _) in accounts().into_iter().filter(|(_, _, v)| !v) {
            assert!(
                !ok(&proposal(&bad, &info)),
                "era {era_id}: return account {label}"
            );
            assert!(
                !ok(&proposal(&good, &treasury(&bad))),
                "era {era_id}: treasury key {label}"
            );
        }
    }
}

/// `{5: [[tag, 0, 0, [1, 2]]]}`: one redeemer in the list form.
fn redeemer_witness(tag: u8) -> Vec<u8> {
    vec![0xa1, 0x05, 0x81, 0x84, tag, 0x00, 0x00, 0x82, 0x01, 0x02]
}

fn body_plain() -> Vec<u8> {
    vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00]
}

#[test]
fn redeemer_purposes_vote_and_propose_are_conway_only() {
    for tag in 0u8..=5 {
        for &(era_id, vector) in &ERAS[1..] {
            let allowed = tag <= 3 || era_id == 6;
            let mut tx = vec![0x84];
            tx.extend(body_plain());
            tx.extend(redeemer_witness(tag));
            tx.extend([0xf5, 0xf6]);
            let tx = decode_transaction(era_id, &tx);
            let blk = block(vector, &body_plain(), &redeemer_witness(tag));
            let full = decode_block(&blk);
            let minimal = decode_block_minimal(&blk);
            let ctx = format!("purpose tag {tag}, era {era_id}");
            assert_eq!(tx.is_ok(), allowed, "{ctx}: tx submission");
            assert_eq!(full.is_ok(), allowed, "{ctx}: decode_block");
            assert_eq!(minimal.is_ok(), allowed, "{ctx}: decode_block_minimal");
        }
    }
}
