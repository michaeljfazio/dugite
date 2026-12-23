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
//! The first vectors are written by hand from those definitions, not produced by dugite's
//! encoder. The ones at the end are transactions cardano-cli 11.7.0.0 built.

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

// ── Recorded from cardano-cli 11.7.0.0 (cardano-node 11.2.4), offline ───────────────────────────
//
// `cardano-cli dijkstra transaction build-raw --tx-in 1111...1111#0 --fee 0
//    --account-balance-interval STAKE_ADDRESS{>=LOWER|<UPPER|>=LOWER,<UPPER} --out-file F`
// gives the envelope `Tx DijkstraEra`, whose `cborHex` is the first column, and
// `cardano-cli dijkstra transaction txid --tx-body-file F` the second.
//
// The accounts: `e0 aa..` (testnet, key), `f0 22..` (testnet, script), `e1 bb..` (mainnet, key)
// and `e0 33..` (testnet, key). Key 26 is a map from the 29 account address bytes; `>=1` is
// `[1, null]`, `<9` is `[null, 9]`, `>=1,<9` is `[1, 9]`.
//
// `=5` is the exact balance and is written as the coin alone, `... 181a a1 581d e0aa.. 05`
// (`CARDANO_CLI_EXACT`).
//
// `--starting-account-balance-interval` writes body key 27, the same map
// (`CARDANO_CLI_KEY_27`).
//
// cardano-cli refuses the same account twice before it writes anything ("Duplicate accounts in
// --account-balance-interval"), and `>=9,<1` in its option parser ("The lower bound must be
// strictly less than the upper bound").

/// `--account-balance-interval <e0 aa..>=5`: transaction bytes and id.
const CARDANO_CLI_EXACT: (&str, &str) = (
    "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa1581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa05a0f6",
    "6146f17c6d0b33b14b9f0a8dfaff79dc5893e46e5a7583bf80cbe20e243f60f7",
);

/// An exact balance is the coin alone: it decodes as that, keeps cardano-cli's id and is
/// written back as the coin alone, not as `[5, 6]`.
#[test]
fn cardano_cli_exact_balance_decodes_and_encodes_as_the_coin_alone() {
    let (cbor_hex, id) = CARDANO_CLI_EXACT;
    let bytes = hex::decode(cbor_hex).unwrap();
    let mut tx = decode_transaction(7, &bytes)
        .unwrap_or_else(|e| panic!("cardano-cli's exact balance is refused: {e}"));
    assert_eq!(tx.hash.to_hex(), id);
    assert_eq!(
        tx.body.account_balance_intervals,
        vec![(
            account(0xE0, 0xAA),
            AccountBalanceInterval::exactly(Lovelace(5))
        )]
    );
    tx.raw_cbor = None;
    tx.raw_body_cbor = None;
    tx.raw_witness_cbor = None;
    assert_eq!(hex::encode(encode_transaction(&tx)), cbor_hex);
}

/// `TypeUInt` and `TypeUInt64` are both the exact balance (`Dijkstra/Scripts.hs` L687-688):
/// every width of an unsigned integer, zero included. A negative integer is neither form.
#[test]
fn an_exact_balance_of_any_width_decodes() {
    for (coin_bytes, coin) in [
        (vec![0x00], 0u64),
        (vec![0x17], 23),
        (vec![0x18, 0x18], 24),
        (vec![0x19, 0x01, 0x00], 256),
        (vec![0x1a, 0x00, 0x01, 0x00, 0x00], 65_536),
        (
            vec![0x1b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            u64::MAX,
        ),
    ] {
        let m = map_of(&[(account(0xE0, 0xA0), coin_bytes.clone())]);
        let tx = decode(&m).unwrap_or_else(|e| panic!("exact {coin}: {e}"));
        assert_eq!(
            tx.body.account_balance_intervals,
            vec![(
                account(0xE0, 0xA0),
                AccountBalanceInterval::exactly(Lovelace(coin))
            )]
        );
        // The encoder writes the same coin, in the shortest form.
        let mut tx = tx;
        tx.raw_cbor = None;
        tx.raw_body_cbor = None;
        tx.raw_witness_cbor = None;
        assert_eq!(
            hex::encode(encode_transaction(&tx)),
            hex::encode(tx_with_key26(&m)),
            "exact {coin}"
        );
    }
    let negative = map_of(&[(account(0xE0, 0xA0), vec![0x20])]);
    assert!(decode(&negative).is_err(), "-1 is not a balance");
}

/// (transaction bytes, transaction id), both as cardano-cli gave them.
const CARDANO_CLI_KEY_26: [(&str, &str); 7] = [
    // lower
    (
        "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa1581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa8201f6a0f6",
        "feb0d3c7bf11923f3551e7f24cfefe9b374ab6f138ab69f7b53753f69903c9cc",
    ),
    // upper
    (
        "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa1581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa82f609a0f6",
        "40c847b6f081136a795310a71ddf77630cc8f64cd19d34e027703735cd88862b",
    ),
    // both
    (
        "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa1581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa820109a0f6",
        "544d389b0ecde6fea6dabb3495038e72e2983f40782c4b0175eea492b6c1cca1",
    ),
    // script
    (
        "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa1581df022222222222222222222222222222222222222222222222222222222820109a0f6",
        "2930ceda5e1ac3d6db876624996bc6a9db337b95b74c964cc72a042f47b7530c",
    ),
    // mainnet
    (
        "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa1581de1bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb820109a0f6",
        "0a5f52b6c3e1d8efc4c9b061542fe0f255b783775bd7d902eab21f6db71af63f",
    ),
    // order
    (
        "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa4581df02222222222222222222222222222222222222222222222222222222282f609581de0333333333333333333333333333333333333333333333333333333338204f6581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa8201f6581de1bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb820203a0f6",
        "99ae19326518ff3c21e944b18dbe37985941701083f80fdfd51c29465845cff2",
    ),
    // big
    (
        "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa1581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa821bfffffffffffffffff6a0f6",
        "f01c77ccfcff9749e668b056a677d4edad4ae82388b4f2fda4ad5547e645ccf0",
    ),
];

/// Every recorded transaction decodes, has cardano-cli's id, and is written back byte for byte
/// from the decoded value alone.
#[test]
fn cardano_cli_key_26_transactions_decode_and_encode_to_the_same_bytes() {
    for (cbor_hex, id) in CARDANO_CLI_KEY_26 {
        let bytes = hex::decode(cbor_hex).unwrap();
        let mut tx = decode_transaction(7, &bytes)
            .unwrap_or_else(|e| panic!("cardano-cli's transaction {id} is refused: {e}"));
        assert_eq!(tx.era, Era::Dijkstra);
        assert_eq!(tx.hash.to_hex(), id, "transaction id");
        assert!(!tx.body.account_balance_intervals.is_empty(), "{id}");
        for (account, _) in &tx.body.account_balance_intervals {
            assert_eq!(account.len(), 29, "{id}: the key is the account address");
        }

        // Without the bytes it was decoded from, the encoder writes what cardano-cli wrote.
        tx.raw_cbor = None;
        tx.raw_body_cbor = None;
        tx.raw_witness_cbor = None;
        assert_eq!(hex::encode(encode_transaction(&tx)), cbor_hex, "{id}");
    }
}

/// The three interval forms and the account bytes, as cardano-cli wrote them.
#[test]
fn cardano_cli_key_26_intervals_and_accounts() {
    let intervals = |row: usize| {
        let bytes = hex::decode(CARDANO_CLI_KEY_26[row].0).unwrap();
        decode_transaction(7, &bytes)
            .unwrap()
            .body
            .account_balance_intervals
    };
    // `>=1`, `<9`, `>=1,<9` on the testnet key account.
    assert_eq!(
        intervals(0),
        vec![(
            account(0xE0, 0xAA),
            AccountBalanceInterval::at_least(Lovelace(1))
        )]
    );
    assert_eq!(
        intervals(1),
        vec![(
            account(0xE0, 0xAA),
            AccountBalanceInterval::below(Lovelace(9))
        )]
    );
    assert_eq!(
        intervals(2),
        vec![(
            account(0xE0, 0xAA),
            AccountBalanceInterval::closed_open(Lovelace(1), Lovelace(9))
        )]
    );
    // A script account and a mainnet account keep their header byte.
    assert_eq!(intervals(3)[0].0, account(0xF0, 0x22));
    assert_eq!(intervals(4)[0].0, account(0xE1, 0xBB));
    // Four accounts, given to cardano-cli as key aa (`>=1`), script 22 (`<9`), key 33 (`>=4`),
    // mainnet key bb (`>=2,<3`): it
    // wrote them testnet first, and there the script account before the key accounts.
    assert_eq!(
        intervals(5),
        vec![
            (
                account(0xF0, 0x22),
                AccountBalanceInterval::below(Lovelace(9))
            ),
            (
                account(0xE0, 0x33),
                AccountBalanceInterval::at_least(Lovelace(4))
            ),
            (
                account(0xE0, 0xAA),
                AccountBalanceInterval::at_least(Lovelace(1))
            ),
            (
                account(0xE1, 0xBB),
                AccountBalanceInterval::closed_open(Lovelace(2), Lovelace(3))
            ),
        ]
    );
    // The largest coin.
    assert_eq!(
        intervals(6),
        vec![(
            account(0xE0, 0xAA),
            AccountBalanceInterval::at_least(Lovelace(u64::MAX))
        )]
    );
}

/// Two bodies cardano-cli 11.7.0.0 refuses (`dijkstra transaction txid`), and its words:
///
/// * a key that is a credential record `[0, hash]`: `DeserialiseFailure 50 "expected string"`;
/// * an interval `[null, null]`: `DeserialiseFailure 84 "An error occured while decoding
///   AccountBalanceInterval.\nError: Both interval bounds cannot be nil."`.
#[test]
fn what_cardano_cli_refuses_in_key_26_is_refused() {
    let head = "83a400d901028182582011111111111111111111111111111111\
                111111111111111111111111111111110001800200181a";
    let aa = "aa".repeat(28);
    for (tx, why) in [
        (
            format!("{head}a18200581c{aa}820109a0f6"),
            "a credential record as the key",
        ),
        (format!("{head}a1581de0{aa}82f6f6a0f6"), "both bounds null"),
    ] {
        let bytes = hex::decode(&tx).unwrap();
        assert!(decode_transaction(7, &bytes).is_err(), "{why} is taken");
    }
}

/// Four accounts, one of them with the exact balance 0 (`00`), as cardano-cli wrote them:
/// transaction bytes and id.
const CARDANO_CLI_FOUR_ACCOUNTS_ONE_EXACT: (&str, &str) = (
    "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa4581df02222222222222222222222222222222222222222222222222222222282f609581de03333333333333333333333333333333333333333333333333333333300581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa8201f6581de1bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb820203a0f6",
    "6314e48051271dac8d986f0144df53e4d32eb1d3e072bb3db1cbdf61a4fd9d8f",
);

/// Exact and interval forms in one map, in the order of `Ord AccountAddress`.
#[test]
fn cardano_cli_four_accounts_one_of_them_exact() {
    let (cbor_hex, id) = CARDANO_CLI_FOUR_ACCOUNTS_ONE_EXACT;
    let bytes = hex::decode(cbor_hex).unwrap();
    let mut tx = decode_transaction(7, &bytes).unwrap_or_else(|e| panic!("refused: {e}"));
    assert_eq!(tx.hash.to_hex(), id);
    assert_eq!(
        tx.body.account_balance_intervals,
        vec![
            (
                account(0xF0, 0x22),
                AccountBalanceInterval::below(Lovelace(9))
            ),
            (
                account(0xE0, 0x33),
                AccountBalanceInterval::exactly(Lovelace(0))
            ),
            (
                account(0xE0, 0xAA),
                AccountBalanceInterval::at_least(Lovelace(1))
            ),
            (
                account(0xE1, 0xBB),
                AccountBalanceInterval::closed_open(Lovelace(2), Lovelace(3))
            ),
        ]
    );
    tx.raw_cbor = None;
    tx.raw_body_cbor = None;
    tx.raw_witness_cbor = None;
    // Written from the fields alone, in whatever order they are held.
    tx.body.account_balance_intervals.reverse();
    assert_eq!(hex::encode(encode_transaction(&tx)), cbor_hex);
}

/// Body key 27 as cardano-cli 11.7.0.0 wrote it (`--starting-account-balance-interval`):
/// (transaction bytes, transaction id). The first has key 27 alone, `>=1,<9`; the second has
/// key 26 (`f0 22..` exactly 7) and key 27 (`e0 aa..` exactly 5), in that order.
const CARDANO_CLI_KEY_27: [(&str, &str); 2] = [
    (
        "83a400d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181ba1581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa820109a0f6",
        "d9a240e61974058ea4b27faa971d49a57274bffcb7622d65df011b09c317c8f8",
    ),
    (
        "83a500d901028182582011111111111111111111111111111111111111111111111111111111111111110001800200181aa1581df02222222222222222222222222222222222222222222222222222222207181ba1581de0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa05a0f6",
        "74edf1cc14c63e673188a748edaea32c72c6939460e9018c5357339e078c07ef",
    ),
];

/// Key 27 decodes into its own field, keeps cardano-cli's id, and is written back after
/// key 26, byte for byte.
#[test]
fn cardano_cli_key_27_transactions_decode_and_encode_to_the_same_bytes() {
    let expected: [(Vec<_>, Vec<_>); 2] = [
        (
            vec![],
            vec![(
                account(0xE0, 0xAA),
                AccountBalanceInterval::closed_open(Lovelace(1), Lovelace(9)),
            )],
        ),
        (
            vec![(
                account(0xF0, 0x22),
                AccountBalanceInterval::exactly(Lovelace(7)),
            )],
            vec![(
                account(0xE0, 0xAA),
                AccountBalanceInterval::exactly(Lovelace(5)),
            )],
        ),
    ];
    for ((cbor_hex, id), (key26, key27)) in CARDANO_CLI_KEY_27.iter().zip(expected) {
        let bytes = hex::decode(cbor_hex).unwrap();
        let mut tx = decode_transaction(7, &bytes).unwrap_or_else(|e| panic!("{id}: {e}"));
        assert_eq!(tx.hash.to_hex(), *id);
        assert_eq!(tx.body.account_balance_intervals, key26, "{id}: key 26");
        assert_eq!(
            tx.body.starting_account_balance_intervals, key27,
            "{id}: key 27"
        );
        tx.raw_cbor = None;
        tx.raw_body_cbor = None;
        tx.raw_witness_cbor = None;
        assert_eq!(hex::encode(encode_transaction(&tx)), *cbor_hex, "{id}");
    }
}

/// A body with key 27 in place of key 26 of `tx_with_key26`.
fn tx_with_key27(key27: &[u8]) -> Vec<u8> {
    let mut t = tx_with_key26(key27);
    let at = t
        .windows(2)
        .position(|w| w == [0x18, 0x1a])
        .expect("key 26");
    t[at + 1] = 0x1b;
    t
}

/// Key 27 is the same `AccountBalanceIntervals` as key 26: what is refused there is refused
/// here, an empty map included (`emptyNamedFailure "StartingAccountBalanceIntervals"`).
#[test]
fn what_is_refused_in_key_26_is_refused_in_key_27() {
    let mut record_key = vec![0xa1, 0x82, 0x00];
    record_key.extend(cbor_bytes(&[0xA0; 28]));
    record_key.extend(at_least(1));
    let refused: [(&str, Vec<u8>); 5] = [
        ("an empty map", vec![0xa0]),
        (
            "both bounds nil",
            map_of(&[(account(0xE0, 0xA0), vec![0x82, 0xf6, 0xf6])]),
        ),
        (
            "an enterprise address as the account",
            map_of(&[(account(0x61, 0xA0), at_least(1))]),
        ),
        (
            "the same account twice",
            map_of(&[
                (account(0xE0, 0xA0), at_least(1)),
                (account(0xE0, 0xA0), vec![0x05]),
            ]),
        ),
        ("a credential record as the key", record_key),
    ];
    for (what, key27) in refused {
        assert!(
            decode_transaction(7, &tx_with_key27(&key27)).is_err(),
            "key 27 with {what} must be refused"
        );
    }
    // The control: the same body with a well-formed map decodes.
    let good = map_of(&[(account(0xE0, 0xA0), at_least(1))]);
    let tx = decode_transaction(7, &tx_with_key27(&good)).expect("a well-formed key 27");
    assert_eq!(tx.body.starting_account_balance_intervals.len(), 1);
    assert!(tx.body.account_balance_intervals.is_empty());
}

/// A Conway transaction `[body, witnesses, true, null]` whose body is cardano-cli's inputs,
/// no outputs, fee 0 and, when given, one more key with its value.
fn conway_tx(extra: Option<(u8, &[u8])>) -> Vec<u8> {
    let mut t = vec![0x84, if extra.is_some() { 0xa4 } else { 0xa3 }];
    t.extend([0x00, 0xd9, 0x01, 0x02, 0x81, 0x82, 0x58, 0x20]);
    t.extend([0x11; 32]);
    t.extend([0x00, 0x01, 0x80, 0x02, 0x00]);
    if let Some((key, value)) = extra {
        t.extend([0x18, key]);
        t.extend_from_slice(value);
    }
    t.extend([0xa0, 0xf5, 0xf6]);
    t
}

/// Dijkstra only: a Conway body (era 6) with key 26 or key 27 is refused as before, whatever
/// the form of the value, and key 27 twice in one Dijkstra body is refused.
#[test]
fn conway_bodies_refuse_keys_26_and_27_and_a_repeated_key_27_is_refused() {
    // The control: the same Conway transaction without the key decodes.
    decode_transaction(6, &conway_tx(None)).expect("the Conway control decodes");
    for value in [at_least(1), vec![0x05]] {
        let m = map_of(&[(account(0xE0, 0xA0), value)]);
        for key in [26u8, 27] {
            let err = decode_transaction(6, &conway_tx(Some((key, &m))))
                .expect_err("a Conway body has no such key")
                .to_string();
            assert!(
                err.contains(&format!("key {key}")),
                "key {key} in a Conway body: {err}"
            );
        }
    }
    // Dijkstra, {0: inputs, 1: outputs, 2: fee, 27: m, 27: m}
    let m = map_of(&[(account(0xE0, 0xA0), at_least(1))]);
    let mut t = vec![0x83, 0xa5];
    t.extend([0x00, 0xd9, 0x01, 0x02, 0x80, 0x01, 0x80, 0x02, 0x00]);
    for _ in 0..2 {
        t.extend([0x18, 0x1b]);
        t.extend_from_slice(&m);
    }
    t.extend([0xa0, 0xf6]);
    assert!(decode_transaction(7, &t).is_err(), "key 27 twice");
}

/// An encoder asked for a Conway body writes neither key, even when the fields are set.
#[test]
fn a_conway_body_is_written_without_keys_26_and_27() {
    let (cbor_hex, _) = CARDANO_CLI_KEY_27[1];
    let mut tx = decode_transaction(7, &hex::decode(cbor_hex).unwrap()).unwrap();
    tx.raw_cbor = None;
    tx.raw_body_cbor = None;
    tx.raw_witness_cbor = None;
    tx.era = Era::Conway;
    let written = hex::encode(encode_transaction(&tx));
    assert!(
        !written.contains("181a"),
        "key 26 in a Conway body: {written}"
    );
    assert!(
        !written.contains("181b"),
        "key 27 in a Conway body: {written}"
    );
    // `[body, witnesses, is_valid, aux]`, the body a map of three keys: inputs, outputs, fee.
    assert!(written.starts_with("84a3"), "{written}");
}
