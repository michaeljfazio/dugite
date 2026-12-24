//! Allegra reads native script witnesses as Mary does, shown with mainnet's Mary witness sets.
//!
//! No Allegra transaction with a native script is at hand. Both eras go through
//! `decode_alonzo_witness_set` and `witness_native_script_original_bytes`, which take the era
//! as a label, so the label is all that this test changes. `native_script_original_bytes_count`
//! does the same with every Mary witness set of the stored blocks that has one.

use dugite_primitives::era::Era;
use dugite_primitives::hash::blake2b_224_tagged;
use dugite_serialization::{decode_transaction_for_era, witness_native_script_original_bytes};

/// `[body, witness set, null]` with a body of one input, no outputs, no fee and a time to live.
fn transaction_around(witness_set: &[u8]) -> Vec<u8> {
    let mut tx = vec![0x83, 0xa4, 0x00, 0x81, 0x82, 0x58, 0x20];
    tx.extend([0x11; 32]);
    tx.extend([0x00, 0x01, 0x80, 0x02, 0x00, 0x03, 0x01]);
    tx.extend(witness_set);
    tx.push(0xf6);
    tx
}

#[test]
fn marys_native_script_witnesses_read_as_allegras_keep_their_original_bytes() {
    let mut read = 0;
    for line in include_str!("fixtures/mainnet_mary_native_script_witness_sets.txt").lines() {
        if line.starts_with('#') {
            continue;
        }
        let [id, hashes, witness_set] = line.split(' ').collect::<Vec<_>>()[..] else {
            panic!("three fields: {line}");
        };
        let hashes: Vec<&str> = hashes.split(',').collect();
        let raw = hex::decode(witness_set).expect("hex");
        let [mary, allegra] = [Era::Mary, Era::Allegra].map(|era| {
            let tx = decode_transaction_for_era(era, &transaction_around(&raw))
                .unwrap_or_else(|e| panic!("{id} as {era:?}: {e}"));
            assert_eq!(tx.era, era);
            assert_eq!(tx.raw_witness_cbor.as_deref(), Some(&raw[..]), "{id}");
            let spans = witness_native_script_original_bytes(&raw, tx.era)
                .unwrap_or_else(|| panic!("{id} as {era:?}: nothing cut"));
            assert_eq!(spans.len(), tx.witness_set.native_scripts.len(), "{id}");
            let cut: Vec<String> = spans
                .iter()
                .map(|span| blake2b_224_tagged(0, span).to_hex())
                .collect();
            assert_eq!(cut, hashes, "{id} as {era:?}");
            tx.witness_set.native_scripts
        });
        assert!(mary == allegra, "{id}: the eras read other scripts");
        read += allegra.len();
    }
    assert_eq!(read, 9, "scripts in the file");
}
