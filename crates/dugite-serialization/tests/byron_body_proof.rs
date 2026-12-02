//! Byron header <-> body proof on REAL chain blocks.
//!
//! cardano-ledger `eras/byron/ledger/impl/src/Cardano/Chain/Block/Validation.hs`
//! `validateHeaderMatchesBody`: the proof the header carries must equal
//! `recoverProof` of the body. The decoder computes the recovered proof from
//! the exact wire spans; these tests pin that it equals the header's claim on
//! every real Byron block in `tests/fixtures/byron_blocks` (provenance in the
//! README there), and that a substituted body no longer equals it.

use dugite_serialization::{decode_block, decode_block_with_byron_epoch_length};

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/byron_blocks")
}

fn load(name: &str) -> Vec<u8> {
    let p = fixtures_dir().join(name);
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    hex::decode(text.trim()).expect("hex")
}

fn pallas_names() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(fixtures_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("pallas_byron") && n.ends_with(".hex"))
        .collect();
    v.sort();
    v
}

fn preprod_era() -> Vec<Vec<u8>> {
    std::fs::read_to_string(fixtures_dir().join("preprod_byron_era.hex"))
        .unwrap()
        .lines()
        .map(|l| hex::decode(l.trim()).unwrap())
        .collect()
}

/// Transaction counts 0, 1, 2 and 6 among the real blocks exercise the Merkle
/// tree's empty, single-leaf, balanced and 4+2 split shapes.
#[test]
fn recovered_proof_equals_header_claim_on_every_real_block() {
    let names = pallas_names();
    assert_eq!(names.len(), 8, "fixtures missing: {names:?}");
    let mut counts = std::collections::BTreeSet::new();
    for name in names {
        let block = decode_block(&load(&name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let aux = block.byron.as_ref().expect("main block");
        let claimed = aux
            .claimed_body_proof
            .as_ref()
            .unwrap_or_else(|| panic!("{name}: header proof did not decode"));
        assert_eq!(
            claimed, &aux.recovered_body_proof,
            "{name}: recovered body proof must equal the header's claim"
        );
        assert_eq!(
            claimed.tx_count as usize,
            block.transactions.len(),
            "{name}"
        );
        counts.insert(claimed.tx_count);
    }
    assert!(counts.is_superset(&[0, 1, 2, 6].into()), "{counts:?}");
}

#[test]
fn recovered_proof_equals_header_claim_on_the_whole_preprod_byron_era() {
    let raw = preprod_era();
    assert_eq!(raw.len(), 46);
    for (i, r) in raw.iter().enumerate() {
        let block = decode_block_with_byron_epoch_length(r, 21_600)
            .unwrap_or_else(|e| panic!("block {i}: {e}"));
        match block.byron.as_ref() {
            None => assert_eq!(i, 0, "only the epoch-0 boundary block has no body"),
            Some(aux) => assert_eq!(
                aux.claimed_body_proof.as_ref(),
                Some(&aux.recovered_body_proof),
                "block {i}"
            ),
        }
    }
}

/// Each substitution of one body part changes exactly the matching element of
/// the recovered proof and leaves the header's claim untouched.
#[test]
fn a_substituted_body_part_changes_the_recovered_proof() {
    // transaction: one byte of the first input's transaction id
    let honest = load("pallas_byron2.hex");
    let block = decode_block(&honest).unwrap();
    let id = block.transactions[0].body.inputs[0].transaction_id;
    let at = honest
        .windows(32)
        .position(|w| w == id.as_bytes())
        .expect("input id on the wire");
    let mut bad = honest.clone();
    bad[at] ^= 1;
    let (a, b) = (
        decode_block(&honest).unwrap().byron.unwrap(),
        decode_block(&bad).unwrap().byron.unwrap(),
    );
    assert_eq!(a.claimed_body_proof, b.claimed_body_proof);
    assert_ne!(
        a.recovered_body_proof.tx_root,
        b.recovered_body_proof.tx_root
    );
    assert_eq!(
        a.recovered_body_proof.dlg_hash,
        b.recovered_body_proof.dlg_hash
    );
    assert_eq!(
        a.recovered_body_proof.upd_hash,
        b.recovered_body_proof.upd_hash
    );

    // update payload: one byte of the first vote's signature
    let raw = &preprod_era()[2];
    let a = decode_block_with_byron_epoch_length(raw, 21_600)
        .unwrap()
        .byron
        .unwrap();
    let sig = &a.upd_votes[0].signature;
    let at = raw.windows(sig.len()).position(|w| w == sig).unwrap();
    let mut bad = raw.clone();
    bad[at] ^= 1;
    let b = decode_block_with_byron_epoch_length(&bad, 21_600)
        .unwrap()
        .byron
        .unwrap();
    assert_eq!(a.claimed_body_proof, b.claimed_body_proof);
    assert_ne!(
        a.recovered_body_proof.upd_hash,
        b.recovered_body_proof.upd_hash
    );
    assert_eq!(
        a.recovered_body_proof.tx_root,
        b.recovered_body_proof.tx_root
    );
}
