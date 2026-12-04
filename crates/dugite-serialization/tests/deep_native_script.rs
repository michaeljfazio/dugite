//! A native script nested as deep as `maxTxSize` allows must decode, re-encode, clone,
//! compare, print and drop on a 2 MiB stack, in every era's witness-set decoder.
//!
//! Haskell has no depth limit on this path: the Allegra `Timelock` decoder
//! (`eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:235-245`) and the Shelley
//! `MultiSig` decoder (`eras/shelley/impl/src/Cardano/Ledger/Shelley/Scripts.hs:264-277`,
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5) recurse without a counter,
//! so the only bound is the transaction size (16,384 bytes on mainnet, about 5,450
//! levels of `[1, [ ... ]]`). dugite's recursive decoder overflowed a 2 MiB tokio worker
//! at about 650 levels, before any validation ran.
//!
//! Every test runs on a thread with a 2 MiB stack, the size of a cargo test thread and
//! of a tokio worker.

use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::{NativeScript, ScriptRef, Transaction};
use dugite_serialization::{
    decode_native_script_cbor, decode_transaction, encode_native_script, encode_script_ref,
    encode_transaction,
};

const TWO_MIB: usize = 2 * 1024 * 1024;
const MAX_TX_SIZE: usize = 16_384;

/// Run `f` on a 2 MiB stack; a stack overflow aborts the process and fails the run.
fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(TWO_MIB)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test body panicked")
}

/// The innermost leaf: `[0, h'33..33']` (a key hash). Tags 0-3 are the only ones Shelley's
/// `MultiSig` defines, so this leaf is legal in every era's decoder.
fn leaf_bytes() -> Vec<u8> {
    let mut v = vec![0x82, 0x00, 0x58, 0x1c];
    v.extend_from_slice(&[0x33; 28]);
    v
}

/// Wire bytes of a `depth`-deep script: `all` / `any` / `n of k` wrappers, definite
/// lengths, around a key-hash leaf.
fn deep_script_bytes(depth: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(depth * 4 + 5);
    for i in 0..depth {
        match i % 3 {
            0 => v.extend_from_slice(&[0x82, 0x01, 0x81]),
            1 => v.extend_from_slice(&[0x82, 0x02, 0x81]),
            _ => v.extend_from_slice(&[0x83, 0x03, 0x01, 0x81]),
        }
    }
    v.extend_from_slice(&leaf_bytes());
    v
}

/// The same shape with indefinite-length outer and child arrays (`9f .. ff`).
fn deep_indefinite_script_bytes(depth: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(depth * 5 + 5);
    for i in 0..depth {
        if i % 2 == 0 {
            v.extend_from_slice(&[0x9f, 0x01, 0x9f]);
        } else {
            v.extend_from_slice(&[0x9f, 0x03, 0x01, 0x9f]);
        }
    }
    v.extend_from_slice(&leaf_bytes());
    for _ in 0..depth {
        v.extend_from_slice(&[0xff, 0xff]);
    }
    v
}

/// Wire tx for `era_id` (1 Shelley .. 7 Dijkstra) whose witness set carries `script`.
fn tx_bytes(era_id: u16, script: &[u8]) -> Vec<u8> {
    let body = [0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00];
    // witness set `{1: [script]}`
    let mut ws = vec![0xa1, 0x01, 0x81];
    ws.extend_from_slice(script);
    // Alonzo .. Conway standalone txs are `[body, witness_set, is_valid, aux / null]`; Shelley,
    // Allegra and Mary are `ShelleyTx` and Dijkstra dropped the flag (CIP-0167): both are
    // `[body, witness_set, aux / null]`.
    let has_is_valid = (4..=6).contains(&era_id);
    let mut v = vec![if has_is_valid { 0x84 } else { 0x83 }];
    v.extend_from_slice(&body);
    v.extend_from_slice(&ws);
    if has_is_valid {
        v.push(0xf5);
    }
    v.push(0xf6);
    v
}

/// Largest depth whose whole transaction still fits `maxTxSize`.
fn max_depth_fitting(era_id: u16, build: impl Fn(usize) -> Vec<u8>) -> usize {
    let (mut lo, mut hi) = (1usize, MAX_TX_SIZE);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if tx_bytes(era_id, &build(mid)).len() <= MAX_TX_SIZE {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Nesting depth of a script, measured without recursion.
fn script_depth(s: &NativeScript) -> usize {
    let mut max = 0;
    let mut stack = vec![(s, 1usize)];
    while let Some((n, d)) = stack.pop() {
        max = max.max(d);
        match n {
            NativeScript::ScriptAll(xs)
            | NativeScript::ScriptAny(xs)
            | NativeScript::ScriptNOfK(_, xs) => stack.extend(xs.iter().map(|x| (x, d + 1))),
            _ => {}
        }
    }
    max
}

/// Decode, re-encode, clone, compare, print and drop the script in `era_id`'s tx.
fn exercise(era_id: u16, script: &[u8], expected_depth: usize, canonical: bool) {
    let bytes = tx_bytes(era_id, script);
    assert!(
        bytes.len() <= MAX_TX_SIZE || expected_depth > 6_000,
        "fits maxTxSize"
    );
    let tx = decode_transaction(era_id, &bytes)
        .unwrap_or_else(|e| panic!("era {era_id} depth {expected_depth}: {e}"));
    assert_eq!(tx.witness_set.native_scripts.len(), 1, "era {era_id}");
    let ns = &tx.witness_set.native_scripts[0];
    assert_eq!(script_depth(ns), expected_depth + 1, "era {era_id}");
    if canonical {
        assert_eq!(
            encode_native_script(ns),
            script,
            "era {era_id}: decode then encode must be the identity"
        );
    }
    let copy = ns.clone();
    assert!(&copy == ns, "era {era_id}: clone compares equal");
    assert!(
        !format!("{ns:?}").is_empty(),
        "era {era_id}: Debug must not overflow"
    );
    let r = ScriptRef::native(copy);
    assert!(r == r.clone());
    drop(r);
    drop(tx);
}

#[test]
fn max_tx_size_deep_script_decodes_in_every_era_decoder() {
    on_small_stack(|| {
        // 1 = Shelley decoder, 2..=4 = Allegra/Mary/Alonzo family, 5 = Babbage,
        // 6 = Conway, 7 = Dijkstra.
        for era_id in 1u16..=7 {
            let fit = max_depth_fitting(era_id, deep_script_bytes);
            assert!(
                fit >= 4_500,
                "era {era_id}: max depth in a maxTxSize tx is {fit}"
            );
            exercise(era_id, &deep_script_bytes(fit), fit, true);
            // The densest shape, `[1, [[1, [ .. ]]]]` at 3 bytes a level: the 5,400-level
            // script of the issue fits `maxTxSize` (16,372 bytes of script).
            let all_only = {
                let mut v = Vec::new();
                for _ in 0..5_400 {
                    v.extend_from_slice(&[0x82, 0x01, 0x81]);
                }
                v.extend_from_slice(&leaf_bytes());
                v
            };
            assert!(tx_bytes(era_id, &all_only).len() <= MAX_TX_SIZE);
            exercise(era_id, &all_only, 5_400, true);
            // Far beyond maxTxSize: the decoder itself has no bound either.
            exercise(era_id, &deep_script_bytes(100_000), 100_000, true);
        }
    });
}

#[test]
fn deep_indefinite_length_script_decodes_in_every_era_decoder() {
    on_small_stack(|| {
        for era_id in 1u16..=7 {
            exercise(era_id, &deep_indefinite_script_bytes(2_500), 2_500, false);
        }
    });
}

/// The Conway transaction encoder writes the deep script back to the same bytes, and a
/// reference script in an output round-trips through the script-ref encoder.
#[test]
fn deep_script_round_trips_through_the_transaction_and_script_ref_encoders() {
    on_small_stack(|| {
        let fit = max_depth_fitting(6, deep_script_bytes);
        let script = decode_native_script_cbor(&deep_script_bytes(fit)).expect("decode");
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([7; 32]));
        tx.era = Era::Conway;
        tx.witness_set.native_scripts = vec![script.clone()];
        let bytes = encode_transaction(&tx);
        let decoded = decode_transaction(6, &bytes).expect("decode tx");
        assert_eq!(encode_transaction(&decoded), bytes);
        assert!(decoded.witness_set.native_scripts == tx.witness_set.native_scripts);

        let sr = ScriptRef::native(script);
        let enc = encode_script_ref(&sr);
        // `[0, native_script]`: the script bytes follow a two-byte prefix.
        assert_eq!(&enc[2..], deep_script_bytes(fit).as_slice());
        drop(decoded);
        drop(tx);
    });
}

/// Malformed deep input is still rejected (the iterative driver keeps the grammar).
#[test]
fn malformed_deep_scripts_are_rejected() {
    on_small_stack(|| {
        // Truncated: depth levels open, no leaf.
        let mut v = Vec::new();
        for _ in 0..50_000 {
            v.extend_from_slice(&[0x82, 0x01, 0x81]);
        }
        assert!(decode_native_script_cbor(&v).is_err());
        // Conway: a definite outer array that declares the wrong size (3 for `all`).
        assert!(decode_native_script_cbor(&[0x83, 0x01, 0x80, 0x00]).is_err());
        // Unknown tag at depth.
        let mut v = deep_script_bytes(1_000);
        let n = v.len();
        v[n - leaf_bytes().len() + 1] = 0x09; // leaf tag 0 -> 9
        assert!(decode_native_script_cbor(&v).is_err());
        // Indefinite outer array missing its break.
        assert!(decode_native_script_cbor(&[0x9f, 0x01, 0x80]).is_err());
    });
}

/// Containers with several DISTINCT children, nested: the encoder must keep the
/// children in order (a deep single-child chain cannot tell a reversed stack from a
/// correct one).
#[test]
fn multi_child_scripts_encode_in_order_and_round_trip() {
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::time::SlotNo;
    let key = |b: u8| NativeScript::ScriptPubkey(Hash28::from_bytes([b; 28]).to_hash32_padded());
    let script = NativeScript::ScriptAll(vec![
        key(1),
        NativeScript::ScriptAny(vec![
            key(2),
            NativeScript::InvalidBefore(SlotNo(5)),
            NativeScript::ScriptNOfK(
                2,
                vec![
                    NativeScript::InvalidHereafter(SlotNo(9)),
                    key(3),
                    key(4),
                    NativeScript::ScriptAll(vec![key(5), key(6)]),
                ],
            ),
        ]),
        NativeScript::InvalidHereafter(SlotNo(1000)),
    ]);
    let k = |b: u8| {
        let mut v = vec![0x82, 0x00, 0x58, 0x1c];
        v.extend_from_slice(&[b; 28]);
        v
    };
    let mut want = vec![0x82, 0x01, 0x83];
    want.extend(k(1));
    want.extend([0x82, 0x02, 0x83]);
    want.extend(k(2));
    want.extend([0x82, 0x04, 0x05]);
    want.extend([0x83, 0x03, 0x02, 0x84]);
    want.extend([0x82, 0x05, 0x09]);
    want.extend(k(3));
    want.extend(k(4));
    want.extend([0x82, 0x01, 0x82]);
    want.extend(k(5));
    want.extend(k(6));
    want.extend([0x82, 0x05, 0x19, 0x03, 0xe8]);
    assert_eq!(encode_native_script(&script), want);
    assert!(decode_native_script_cbor(&want).expect("decode") == script);
}

/// Conway: a LEAF whose outer array declares the wrong length is rejected
/// (`decodeRecordSum`'s `matchSize`), e.g. `[5, 2000]` written as `array(3)`.
#[test]
fn conway_rejects_a_leaf_with_the_wrong_declared_length() {
    assert!(decode_native_script_cbor(&[0x83, 0x05, 0x19, 0x07, 0xd0]).is_err());
    assert!(decode_native_script_cbor(&[0x81, 0x05, 0x19, 0x07, 0xd0]).is_err());
    // The right length is accepted.
    assert!(decode_native_script_cbor(&[0x82, 0x05, 0x19, 0x07, 0xd0]).is_ok());
}
