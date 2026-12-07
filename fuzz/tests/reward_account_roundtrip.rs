//! The structured generator builds only reward accounts an `AccountAddress` can hold, and the
//! decoder still refuses the rest.
//!
//! `fuzz_structured_tx_encode` crash-9316fedd: the generator drew a reward account header as
//! `0xe0 | (byte & 0x1f)`, 32 headers of which 28 are not an account address, and the Conway
//! decoder refused `0xf9`. cardano-ledger `95b369053fd3`, `Cardano/Ledger/Address.hs`
//! `decodeAccountAddressT` (L938-955) accepts `header .&. 0b11101110 == 0b11100000` only, i.e.
//! `0xe0`, `0xe1`, `0xf0`, `0xf1`. Haskell's `AccountAddress` is a typed network plus credential,
//! so the encoder can never be handed any other header there; the generator must not hand dugite's
//! raw-bytes encoder one either. The decoder is not relaxed: `invalid_header_is_still_refused`
//! pins that.

use std::collections::BTreeSet;

use dugite_fuzz::Gen;
use dugite_primitives::era::Era;
use dugite_primitives::transaction::Transaction;
use dugite_primitives::value::Lovelace;
use dugite_serialization::{decode_transaction, encode_transaction};

/// `fuzz_structured_tx_encode` crash-9316fedd: first byte 0xad selects Conway (0xad % 7 == 5, index 5 of ENCODABLE_ERAS).
const CRASH: &[u8] =
    include_bytes!("fixtures/structured_tx_encode/crash-9316fedd-conway-reward-account-0xf9");

const VALID_HEADERS: [u8; 4] = [0xe0, 0xe1, 0xf0, 0xf1];

fn seed_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        })
        .collect()
}

fn conway_tx_with_withdrawals(accounts: &[Vec<u8>]) -> Transaction {
    let mut gen = Gen::new(&[0u8; 64]);
    let mut tx = gen.transaction(Era::Conway);
    tx.body.withdrawals = accounts.iter().cloned().map(|a| (a, Lovelace(1))).collect();
    tx
}

/// The target's prologue on the crash input (era byte, generation, then P1 decode, P3
/// idempotence and P2 survival, all through `check_structured_tx`). This panicked before the
/// generator fix.
#[test]
fn crash_input_round_trips() {
    // 0xad % 7 == 5: Conway in `ENCODABLE_ERAS`.
    match dugite_fuzz::check_structured_tx(CRASH) {
        Ok(era) => assert_eq!(era, Era::Conway),
        Err(message) => panic!("{message}"),
    }
}

/// Every account the generator can emit is an account address, and all four forms (both
/// networks, key and script credential) are still reached: coverage is not narrowed.
#[test]
fn generator_emits_every_valid_account_form_and_nothing_else() {
    let mut seen = BTreeSet::new();
    for seed in 0..4000u64 {
        let data = seed_bytes(seed, 64);
        let mut gen = Gen::new(&data);
        let acct = gen.reward_account();
        assert_eq!(acct.len(), 29, "seed {seed}");
        assert!(
            VALID_HEADERS.contains(&acct[0]),
            "seed {seed}: header {:#04x} is not an account address header",
            acct[0]
        );
        seen.insert(acct[0]);
    }
    assert_eq!(
        seen.into_iter().collect::<Vec<_>>(),
        VALID_HEADERS.to_vec(),
        "the generator must still reach every valid form"
    );
}

/// Each valid form survives encode -> decode through the real Conway transaction codec.
#[test]
fn every_valid_account_form_round_trips_in_a_withdrawal() {
    for header in VALID_HEADERS {
        let mut acct = vec![header];
        acct.extend([0x42u8; 28]);
        let tx = conway_tx_with_withdrawals(std::slice::from_ref(&acct));
        let encoded = encode_transaction(&tx);
        let decoded = decode_transaction(6, &encoded)
            .unwrap_or_else(|e| panic!("header {header:#04x} must decode: {e}"));
        assert_eq!(
            decoded.body.withdrawals.keys().cloned().collect::<Vec<_>>(),
            vec![acct],
            "header {header:#04x}"
        );
    }
}

/// The decoder is not relaxed: the nightly's `0xf9` (and every other non-account header) is still
/// refused.
#[test]
fn invalid_header_is_still_refused() {
    for header in (0u8..=255).filter(|h| !VALID_HEADERS.contains(h)) {
        let mut acct = vec![header];
        acct.extend([0x42u8; 28]);
        let tx = conway_tx_with_withdrawals(&[acct]);
        let encoded = encode_transaction(&tx);
        assert!(
            decode_transaction(6, &encoded).is_err(),
            "header {header:#04x} must be refused"
        );
    }
}
