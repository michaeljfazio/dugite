//! The `fuzz_encode_roundtrip` crash of nightly run 46249387542 (2026-11-29),
//! replayed through the properties the target asserts (P2, the structural fixpoint, compares after
//! `dugite_fuzz::normalise_for_comparison`, which this crate cannot depend on,
//! so it is left to the target itself; the crash was P1).
//!
//! The libFuzzer input is `hKCggtGggqCggqCfnwGfnwGf/////////xsBn58BABIA`, which `decode_transaction` accepts in the
//! Allegra era (id 2). The fuzz target then asserts P1 (`D(E(tx))` succeeds),
//! P3 (`E(D(E(tx))) == E(tx)`) and P2 (`D(E(tx)) == tx`). The crash was P1: the
//! encoder wrote the Alonzo `tag(259)` auxiliary-data form for an Allegra
//! transaction, which the Allegra decoder refuses ("expected a metadata map or
//! a [metadata, scripts] array, got tag").
//!
//! The input is also a seed of the target
//! (`fuzz/seeds/encode_roundtrip/crash-allegra-aux-data-framing-20261129`).

use dugite_serialization::{decode_transaction, encode_transaction};

const CRASH: &[u8] = &[
    0x84, 0xa0, 0xa0, 0x82, 0xd1, 0xa0, 0x82, 0xa0, 0xa0, 0x82, 0xa0, 0x9f, 0x9f, 0x01, 0x9f, 0x9f,
    0x01, 0x9f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x1b, 0x01, 0x9f, 0x9f, 0x01, 0x00, 0x12,
    0x00,
];

#[test]
fn the_nightly_crash_input_round_trips_in_every_era_that_decodes_it() {
    let mut decoded_in = 0;
    for era_id in 1u16..=7 {
        let Ok(tx) = decode_transaction(era_id, CRASH) else {
            continue;
        };
        decoded_in += 1;
        let encoded = encode_transaction(&tx);
        // P1 — self-decodability.
        let again = decode_transaction(era_id, &encoded).unwrap_or_else(|e| {
            panic!(
                "era {era_id}: encode_transaction emitted bytes its own decoder rejects: {e}; \
                 encoded = {}",
                hex(&encoded)
            )
        });
        // P3 — idempotence.
        assert_eq!(
            encoded,
            encode_transaction(&again),
            "era {era_id}: the encoder is not idempotent"
        );
    }
    assert!(
        decoded_in > 0,
        "control: at least one era decodes the crash input, or the test checks nothing"
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
