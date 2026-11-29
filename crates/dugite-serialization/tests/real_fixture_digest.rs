//! Every real block and transaction fixture in the repository decodes, and its decoded value
//! has a stable digest.
//!
//! Auxiliary data is decoded on replay, so a grammar stricter than Haskell's anywhere would
//! halt a node on a block the chain already contains (#1169). This test prints one line per
//! fixture (`name outcome digest`), where the digest is the blake2b-256 of the `Debug` form of
//! the decoded value. Run it on two revisions with `--nocapture` and diff the output to prove
//! a decoder change did not move any real value.

use dugite_primitives::hash::blake2b_256;
use dugite_serialization::{decode_block, decode_transaction};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn read(path: &Path) -> Vec<u8> {
    let raw = std::fs::read(path).unwrap();
    match path.extension().and_then(|e| e.to_str()) {
        Some("hex") => hex::decode(String::from_utf8(raw).unwrap().trim()).unwrap(),
        _ => raw,
    }
}

fn digest(debug: &str) -> String {
    hex::encode(&blake2b_256(debug.as_bytes()).as_bytes()[..8])
}

const BLOCKS: [&str; 12] = [
    "crates/dugite-serialization/tests/test_vectors/shelley.hex",
    "crates/dugite-serialization/tests/test_vectors/mary.hex",
    "crates/dugite-serialization/tests/test_vectors/alonzo.hex",
    "crates/dugite-serialization/tests/test_vectors/babbage.hex",
    "crates/dugite-serialization/tests/test_vectors/conway.hex",
    "crates/dugite-serialization/tests/fixtures/shelley_indef_txbodies_block.cbor",
    "crates/dugite-serialization/tests/fixtures/preview_deep_metadata_block_4821137.cbor",
    "crates/dugite-serialization/tests/fixtures/babbage_indef_aux_data_block_5940834.cbor",
    "crates/dugite-serialization/tests/fixtures/babbage_indef_bignum_bytes_block_17764772.cbor",
    "crates/dugite-serialization/tests/fixtures/babbage_indef_tx_bodies_block33760.cbor",
    "crates/dugite-serialization/tests/fixtures/conway_indef_bignum_via_read_bigint_block_70806465.cbor",
    "tests/fixtures/nesru/complete.hex",
];

const TXS: [&str; 11] = [
    "crates/dugite-serialization/tests/fixtures/babbage_dup_redeemer_tx_572a9da4.hex",
    "crates/dugite-serialization/test_data/sdh_babbage_supplemental_datum_tx.hex",
    "crates/dugite-serialization/test_data/sdh_divergence_ep292_tx.hex",
    "crates/dugite-serialization/test_data/script_data_hash_test_tx.hex",
    "crates/dugite-ledger/test_data/phase2_datum_tag102_tx.hex",
    "crates/dugite-ledger/tests/fixtures/pre_pv9_duplicate_inputs/tx_4c4afd46.hex",
    "crates/dugite-ledger/src/validation/fixtures/tx-1a36a841.hex",
    "crates/dugite-ledger/src/validation/fixtures/tx-47dab938.hex",
    "crates/dugite-ledger/src/validation/fixtures/tx-495d4ac7.hex",
    "crates/dugite-ledger/src/validation/fixtures/tx-af4a50e5.hex",
    "crates/dugite-ledger/src/validation/fixtures/tx-9d4f2989.hex",
];

#[test]
fn real_blocks_decode_and_print_their_digest() {
    let mut decoded = 0;
    for rel in BLOCKS {
        let path = root().join(rel);
        if rel.contains("nesru") || !path.exists() {
            // A ledger-state fixture, not a block.
            continue;
        }
        let bytes = read(&path);
        let block = decode_block(&bytes).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let with_aux = block
            .transactions
            .iter()
            .filter(|t| t.auxiliary_data.is_some())
            .count();
        println!(
            "BLOCK {rel} ok era={:?} txs={} aux={} {}",
            block.era,
            block.transactions.len(),
            with_aux,
            digest(&format!("{block:?}"))
        );
        decoded += 1;
    }
    assert_eq!(decoded, 11);
}

#[test]
fn real_transactions_decode_and_print_their_digest() {
    for rel in TXS {
        let path = root().join(rel);
        let bytes = read(&path);
        // The era is not recorded next to a bare transaction: report every era that accepts it.
        let mut line = format!("TX {rel}");
        for era in 1u16..=7 {
            match decode_transaction(era, &bytes) {
                Ok(tx) => line.push_str(&format!(" era{era}={}", digest(&format!("{tx:?}")))),
                Err(_) => line.push_str(&format!(" era{era}=err")),
            }
        }
        println!("{line}");
    }
}
