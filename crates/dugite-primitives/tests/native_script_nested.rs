//! `NativeScript` nests without bound (Haskell's `Timelock` has no depth limit, and a
//! valid transaction carries about 5,400 levels at `maxTxSize`), so `Drop`, `Clone`,
//! `PartialEq`, `Debug` and the serde impls must not recurse natively. Each test runs
//! on a 2 MiB stack, the size of a cargo test thread and of a tokio worker.

use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{NativeScript, ScriptRef};

fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test body panicked")
}

fn nested(depth: usize) -> NativeScript {
    let mut s = NativeScript::InvalidBefore(SlotNo(1));
    for i in 0..depth {
        s = match i % 3 {
            0 => NativeScript::ScriptAll(vec![s]),
            1 => NativeScript::ScriptAny(vec![s]),
            _ => NativeScript::ScriptNOfK(1, vec![s]),
        };
    }
    s
}

/// Dropping a deep script does not recurse (the derived `Drop` overflowed at ~100k
/// levels on this stack; the iterative one frees one node at a time).
#[test]
fn dropping_a_deep_script_does_not_overflow() {
    on_small_stack(|| {
        for depth in [5_450usize, 100_000, 400_000] {
            drop(nested(depth));
        }
    });
}

#[test]
fn clone_compare_and_debug_a_deep_script() {
    on_small_stack(|| {
        let a = nested(100_000);
        let b = a.clone();
        assert!(a == b);
        let c = nested(99_999);
        assert!(a != c);
        // `Debug` renders every level; it must not overflow.
        assert!(format!("{a:?}").len() > 100_000);
        let r = ScriptRef::native(a);
        assert!(r.clone() == r);
    });
}

/// bincode (the UTxO store's format) round-trips a deep script.
#[test]
fn deep_script_round_trips_through_bincode() {
    on_small_stack(|| {
        for depth in [5_450usize, 50_000] {
            let sr = ScriptRef::native(nested(depth));
            let bytes = bincode::serialize(&sr).expect("serialize");
            let back: ScriptRef = bincode::deserialize(&bytes).expect("deserialize");
            assert!(back == sr);
        }
    });
}

/// The serde wire format is the derived one: the hand-written impls must not change it.
/// The threshold is an `i64` (8 bytes) since SNAPSHOT_VERSION 41 / UTxO store schema 3
/// (the reference's `RequireMOf !Int`); before that it was a `u32`.
#[test]
fn bincode_wire_format_is_unchanged() {
    let s = NativeScript::ScriptNOfK(
        2,
        vec![
            NativeScript::ScriptPubkey(Hash32::from_bytes([9; 32])),
            NativeScript::ScriptAll(vec![NativeScript::InvalidHereafter(SlotNo(7))]),
        ],
    );
    let mut want = Vec::new();
    want.extend_from_slice(&3u32.to_le_bytes()); // variant ScriptNOfK
    want.extend_from_slice(&2i64.to_le_bytes()); // n
    want.extend_from_slice(&2u64.to_le_bytes()); // child count
    want.extend_from_slice(&0u32.to_le_bytes()); // variant ScriptPubkey
                                                 // `Hash32` serialises as its 64-character hex string.
    want.extend_from_slice(&64u64.to_le_bytes());
    want.extend_from_slice("09".repeat(32).as_bytes());
    want.extend_from_slice(&1u32.to_le_bytes()); // variant ScriptAll
    want.extend_from_slice(&1u64.to_le_bytes());
    want.extend_from_slice(&5u32.to_le_bytes()); // variant InvalidHereafter
    want.extend_from_slice(&7u64.to_le_bytes());
    assert_eq!(bincode::serialize(&s).expect("serialize"), want);
    let back: NativeScript = bincode::deserialize(&want).expect("deserialize");
    assert!(back == s);
}
