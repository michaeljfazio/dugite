//! P1 of `fuzz_structured_tx_encode` as a deterministic test: `decode(encode(tx))` succeeds for
//! generated transactions of every era, over a fixed stream of seeds.
//!
//! The Alonzo and Babbage protocol-parameter-update decoder reads cost models at decoder version
//! < 9 (`decodeCostModelsFailing` / `decodeCostModelLegacy`, cardano-ledger `95b369053fd3`
//! `CostModels.hs` L372-408): only languages 0 and 1, with EXACTLY 166 (PlutusV1) and 175
//! (PlutusV2) values ("Expected array with 166 entries"). A generator drawing any other length,
//! or a V3/V4/unknown language, for such an update builds a value cardano-ledger cannot decode,
//! so the target's P1 failed on it as a false positive (issue #1551), never reaching the later
//! eras.

use dugite_fuzz::Gen;
use dugite_primitives::era::Era;
use dugite_serialization::{decode_transaction, encode_transaction};

fn seed_bytes(seed: u64, len: usize) -> Vec<u8> {
    // xorshift64*: a fixed, platform-independent byte stream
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

const ERAS: [(Era, u16); 7] = [
    (Era::Shelley, 1),
    (Era::Allegra, 2),
    (Era::Mary, 3),
    (Era::Alonzo, 4),
    (Era::Babbage, 5),
    (Era::Conway, 6),
    (Era::Dijkstra, 7),
];

#[test]
fn generated_transactions_decode_in_every_era() {
    let mut cost_models_seen = [0usize; 7];
    for seed in 0..1500u64 {
        let data = seed_bytes(seed, 4096);
        for (idx, (era, era_id)) in ERAS.iter().enumerate() {
            let mut gen = Gen::new(&data);
            let tx = gen.transaction(*era);
            if tx.body.update.as_ref().is_some_and(|u| {
                u.proposed_updates
                    .iter()
                    .any(|(_, p)| p.cost_models.is_some())
            }) {
                cost_models_seen[idx] += 1;
            }
            let encoded = encode_transaction(&tx);
            if let Err(e) = decode_transaction(*era_id, &encoded) {
                panic!(
                    "seed {seed}, era {era:?}: encode_transaction emitted bytes its own decoder rejects: {e}"
                );
            }
        }
    }
    // the test must reach the shape it is about
    assert!(
        cost_models_seen[3] > 0,
        "no Alonzo update with cost models was generated"
    );
    assert!(
        cost_models_seen[4] > 0,
        "no Babbage update with cost models was generated"
    );
}
