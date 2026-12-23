//! A native script with more than 23 scripts in a list hashes as in cardano-cli 11.7.0.0, whose
//! `transaction policyid` gave these hashes.

use dugite_primitives::hash::{blake2b_224_tagged, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::NativeScript;
use dugite_serialization::{decode_native_script_cbor, encode_native_script};

fn signatures(count: usize) -> Vec<NativeScript> {
    // The key hash is the first 28 bytes.
    let mut key = [0; 32];
    key[..28].fill(0x11);
    vec![NativeScript::ScriptPubkey(Hash32::from_bytes(key)); count]
}

#[test]
fn long_lists_hash_as_in_cardano_cli() {
    use NativeScript::*;
    let nested = ScriptAny(vec![ScriptAll(signatures(24)), InvalidBefore(SlotNo(5))]);
    for (script, hash) in [
        (
            ScriptAll(signatures(23)),
            "08559a6f025554f31d954d813bdf27c0863362c6a72c1365fffe4b26",
        ),
        (
            ScriptAll(signatures(24)),
            "5662e44d4bd9198450f27261671aca49148598130d960e8b7e2e81c5",
        ),
        (
            ScriptAny(signatures(23)),
            "9025c8c78051952a0a4a20367554bf11fa4127f9b5b035f66ed4b3cf",
        ),
        (
            ScriptAny(signatures(24)),
            "55fdad90d7e6b3016bfb4d1156cf9503d3ef51c037958c02b2960c57",
        ),
        (
            ScriptNOfK(2, signatures(23)),
            "6f1a0a680842b1f6c121848c5e895b335a1464e831498c71d8774205",
        ),
        (
            ScriptNOfK(2, signatures(24)),
            "7ae7948473d2c64b49e5b05bee03ed386897b1c33f6964f6d77fb1fd",
        ),
        (
            nested,
            "198d7b654545055d2962675982b073ef17f77f072e9fdbb0a6638db0",
        ),
    ] {
        let cbor = encode_native_script(&script);
        assert_eq!(blake2b_224_tagged(0, &cbor).to_hex(), hash);
        assert!(decode_native_script_cbor(&cbor).unwrap() == script);
    }
}
