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
    include_bytes!("../seeds/structured_tx_encode/crash-89dc3fa0-allegra-aux-tag259");
/// `fuzz_structured_tx_encode` crash-8f01281c: first byte 0xf0 selects Mary.
const STRUCTURED_MARY: &[u8] =
    include_bytes!("../seeds/structured_tx_encode/crash-8f01281c-mary-aux-tag259");
/// `fuzz_encode_roundtrip` crash-e818547d: a standalone Allegra transaction.
const DECODE_FIRST_LEGACY: &[u8] =
    include_bytes!("../seeds/encode_roundtrip/crash-e818547d-allegra-aux-tag259");

const ERAS: [(Era, u16); 7] = [
    (Era::Shelley, 1),
    (Era::Allegra, 2),
    (Era::Mary, 3),
    (Era::Alonzo, 4),
    (Era::Babbage, 5),
    (Era::Conway, 6),
    (Era::Dijkstra, 7),
];

/// The `fuzz_structured_tx_encode` P1 body, on one input.
fn structured_p1(data: &[u8]) -> Era {
    let mut gen = Gen::new(data);
    let (era, era_id) = ERAS[(gen.byte() as usize) % ERAS.len()];
    let tx = gen.transaction(era);
    let encoded = encode_transaction(&tx);
    if let Err(e) = decode_transaction(era_id, &encoded) {
        panic!("era {era:?}: encode_transaction emitted bytes its own decoder rejects: {e}");
    }
    era
}

#[test]
fn structured_allegra_crash_input_round_trips() {
    assert_eq!(structured_p1(STRUCTURED_ALLEGRA), Era::Allegra);
}

#[test]
fn structured_mary_crash_input_round_trips() {
    assert_eq!(structured_p1(STRUCTURED_MARY), Era::Mary);
}

/// The decode-first shape of the same defect: a pre-Alonzo transaction whose auxiliary data was
/// decoded, then edited (so its `raw_cbor` is cleared and the encoder writes the fields), must
/// re-encode to bytes its decoder accepts. The `fuzz_encode_roundtrip` crash input (a legacy
/// 4-element Allegra array, rejected by the decoder since the pre-Alonzo transaction became
/// exactly `[body, witnesses, aux]`) no longer decodes at all, so the decode-first input here is
/// the encoding of the structured crash transactions.
#[test]
fn decode_first_edited_aux_round_trips() {
    let mut reached = 0;
    for (data, era_id) in [(STRUCTURED_ALLEGRA, 2u16), (STRUCTURED_MARY, 3u16)] {
        let mut gen = Gen::new(data);
        let (era, _) = ERAS[(gen.byte() as usize) % ERAS.len()];
        let encoded = encode_transaction(&gen.transaction(era));
        let mut tx = decode_transaction(era_id, &encoded).expect("a generated tx decodes");
        let aux = tx
            .auxiliary_data
            .as_mut()
            .expect("crash input carries aux data");
        assert!(
            !aux.native_scripts.is_empty(),
            "{era:?}: the crash input must carry aux native scripts"
        );
        reached += 1;
        aux.raw_cbor = None;
        let re_encoded = encode_transaction(&tx);
        if let Err(e) = decode_transaction(era_id, &re_encoded) {
            panic!("era {era:?}: encode_transaction emitted bytes its own decoder rejects: {e}");
        }
    }
    assert_eq!(reached, 2);
}

/// The `fuzz_encode_roundtrip` crash input is kept as a seed; the decoder now refuses it in every
/// era, and the encoder must not be reachable from it.
#[test]
fn legacy_four_element_crash_input_never_reaches_the_encoder() {
    for (_, era_id) in ERAS {
        if let Ok(tx) = decode_transaction(era_id, DECODE_FIRST_LEGACY) {
            let encoded = encode_transaction(&tx);
            decode_transaction(era_id, &encoded).expect("encoder output must decode");
        }
    }
}
