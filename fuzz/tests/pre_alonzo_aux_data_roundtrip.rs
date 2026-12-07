//! Allegra and Mary auxiliary data survive `encode_transaction` -> `decode_transaction`.
//!
//! The nightly `fuzz_structured_tx_encode` / `fuzz_encode_roundtrip` targets found an Allegra and
//! a Mary transaction whose auxiliary data came out as the Alonzo `tag(259)` map. cardano-ledger
//! `95b369053fd3` `eras/allegra/impl/src/Cardano/Ledger/Allegra/TxAuxData.hs` L178-210: the
//! pre-Alonzo decoder takes a metadata map or a `[metadata, scripts]` list and nothing else
//! ("Failed to decode AuxiliaryDataRaw"), so the encoder must never write `tag(259)` for era 2 or
//! 3.
//!
//! The crash inputs are the exact libFuzzer artifacts, replayed through the same code the targets
//! run: the structured ones through `Gen`, the decode-first one through `decode_transaction`.

use dugite_fuzz::Gen;
use dugite_primitives::era::Era;
use dugite_serialization::{decode_transaction, encode_transaction};

/// `fuzz_structured_tx_encode` crash-89dc3fa0: first byte 0x01 selects Allegra.
const STRUCTURED_ALLEGRA: &[u8] =
    include_bytes!("fixtures/structured_tx_encode/crash-89dc3fa0-allegra-aux-tag259");
/// `fuzz_structured_tx_encode` crash-8f01281c: first byte 0xf0 selects Mary.
const STRUCTURED_MARY: &[u8] =
    include_bytes!("fixtures/structured_tx_encode/crash-8f01281c-mary-aux-tag259");
/// `fuzz_encode_roundtrip` crash-e818547d: a standalone Allegra transaction.
const DECODE_FIRST_LEGACY: &[u8] =
    include_bytes!("fixtures/encode_roundtrip/crash-e818547d-allegra-aux-tag259");

const ERAS: [(Era, u16); 7] = [
    (Era::Shelley, 1),
    (Era::Allegra, 2),
    (Era::Mary, 3),
    (Era::Alonzo, 4),
    (Era::Babbage, 5),
    (Era::Conway, 6),
    (Era::Dijkstra, 7),
];

/// The target's own prologue and P1 -> P3 -> P2 (`dugite_fuzz::check_structured_tx`), so the era
/// byte is consumed exactly as the target consumes it.
fn structured_p1(data: &[u8]) -> Era {
    match dugite_fuzz::check_structured_tx(data) {
        Ok(era) => era,
        Err(message) => panic!("{message}"),
    }
}

#[test]
fn structured_allegra_crash_input_round_trips() {
    assert_eq!(structured_p1(STRUCTURED_ALLEGRA), Era::Allegra);
}

#[test]
fn structured_mary_crash_input_round_trips() {
    assert_eq!(structured_p1(STRUCTURED_MARY), Era::Mary);
}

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

/// The crash inputs above name the generator stream of the day; the generator has changed since,
/// so they no longer all reach an auxiliary-data script. This test reaches it directly: every
/// generated Allegra and Mary transaction that carries aux native scripts must survive the
/// encoder both as generated and as a decoded-then-edited value (`raw_cbor` cleared, so the
/// encoder writes the fields). It fails with the era-aware encoder disabled.
#[test]
fn generated_pre_alonzo_aux_scripts_round_trip_through_the_encoder() {
    for (era, era_id) in [(Era::Allegra, 2u16), (Era::Mary, 3u16)] {
        let mut reached = 0;
        for seed in 0..4000u64 {
            let data = seed_bytes(seed, 16384);
            let tx = Gen::new(&data).transaction(era);
            if tx
                .auxiliary_data
                .as_ref()
                .is_none_or(|a| a.native_scripts.is_empty())
            {
                continue;
            }
            reached += 1;
            let encoded = encode_transaction(&tx);
            let mut decoded = decode_transaction(era_id, &encoded).unwrap_or_else(|e| {
                panic!("era {era:?} seed {seed}: encode_transaction emitted bytes its own decoder rejects: {e}")
            });
            decoded.auxiliary_data.as_mut().unwrap().raw_cbor = None;
            let re_encoded = encode_transaction(&decoded);
            decode_transaction(era_id, &re_encoded).unwrap_or_else(|e| {
                panic!("era {era:?} seed {seed}: the re-encoded edited aux data is rejected: {e}")
            });
        }
        assert!(
            reached > 10,
            "{era:?}: only {reached} aux-script transactions reached"
        );
    }
}

/// The `fuzz_encode_roundtrip` crash input is a legacy 4-element Allegra array
/// (`[body, witnesses, true, aux]`). A pre-Alonzo transaction is exactly `[body, witnesses, aux]`
/// (cardano-ledger `95b369053fd3` `Shelley/Tx.hs` L185-194, `RecD ShelleyTx <! From <! From <!
/// aux`), so every era from Shelley to Mary must REFUSE it; the later eras refuse it for the
/// transaction shape too. The test states the rejection rather than skipping when decode fails.
#[test]
fn legacy_four_element_crash_input_is_refused_in_every_era() {
    for (era, era_id) in ERAS {
        let result = decode_transaction(era_id, DECODE_FIRST_LEGACY);
        assert!(
            result.is_err(),
            "{era:?}: the legacy 4-element Allegra transaction must be refused, got {result:?}"
        );
    }
}
