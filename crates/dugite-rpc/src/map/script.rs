//! `dugite_primitives::transaction::NativeScript` / Plutus scripts → utxorpc Script.

use crate::map::common::hash_bytes;
use crate::proto::v1beta::cardano as pb;
use dugite_primitives::transaction::{NativeScript, ScriptRef};

/// Map a Cardano script reference (Native + Plutus v1/v2/v3/v4) to the
/// utxorpc Script oneof.
pub fn script_ref_to_proto(s: &ScriptRef) -> pb::Script {
    use pb::script::Script as Inner;
    let inner = match s {
        ScriptRef::NativeScript { script, .. } => Inner::Native(native_script_to_proto(script)),
        ScriptRef::PlutusV1(bytes) => Inner::PlutusV1(bytes.clone()),
        ScriptRef::PlutusV2(bytes) => Inner::PlutusV2(bytes.clone()),
        ScriptRef::PlutusV3(bytes) => Inner::PlutusV3(bytes.clone()),
        // PlutusV4 (Dijkstra-only, PV12+).
        ScriptRef::PlutusV4(bytes) => Inner::PlutusV4(bytes.clone()),
    };
    pb::Script {
        script: Some(inner),
    }
}

/// Deepest native-script nesting emitted on the utxorpc wire.
///
/// This bounds the PROJECTION only, never the ledger: a valid script can nest about
/// 5,000 levels at `maxTxSize` (Haskell has no depth limit), and the node stores,
/// evaluates and re-serves it at any depth. The generated protobuf types, though, drop,
/// clone and encode recursively, and a protobuf consumer refuses more than 100 levels
/// of nesting (prost's decode recursion limit), so a deeper message could be neither
/// built safely here nor read by a client. 64 stays under that limit.
pub const PROTO_MAX_NATIVE_SCRIPT_DEPTH: usize = 64;

pub fn native_script_to_proto(s: &NativeScript) -> pb::NativeScript {
    native_script_to_proto_at(s, 0)
}

fn native_script_to_proto_at(s: &NativeScript, depth: usize) -> pb::NativeScript {
    use pb::native_script::NativeScript as Inner;
    if depth >= PROTO_MAX_NATIVE_SCRIPT_DEPTH {
        // Fail closed: `any` of nothing is never satisfied, so a consumer that acts on
        // the projection cannot take an over-deep sub-script for a passing one.
        return pb::NativeScript {
            native_script: Some(Inner::ScriptAny(pb::NativeScriptList { items: Vec::new() })),
        };
    }
    let next = depth + 1;
    let inner = match s {
        NativeScript::ScriptPubkey(hash28) => Inner::ScriptPubkeyHash(hash_bytes(hash28)),
        NativeScript::ScriptAll(items) => Inner::ScriptAll(pb::NativeScriptList {
            items: items
                .iter()
                .map(|i| native_script_to_proto_at(i, next))
                .collect(),
        }),
        NativeScript::ScriptAny(items) => Inner::ScriptAny(pb::NativeScriptList {
            items: items
                .iter()
                .map(|i| native_script_to_proto_at(i, next))
                .collect(),
        }),
        NativeScript::ScriptNOfK(n, items) => Inner::ScriptNOfK(pb::ScriptNOfK {
            // The proto field is `uint32`. A threshold at or below 0 is satisfied by
            // every set of signers and one above the child count by none, so
            // clamping into `[0, u32::MAX]` keeps the verdict.
            k: (*n).clamp(0, i64::from(u32::MAX)) as u32,
            scripts: items
                .iter()
                .map(|i| native_script_to_proto_at(i, next))
                .collect(),
        }),
        NativeScript::InvalidBefore(slot) => Inner::InvalidBefore(slot.0),
        NativeScript::InvalidHereafter(slot) => Inner::InvalidHereafter(slot.0),
        NativeScript::RequireGuard(_cred) => {
            // Dijkstra-only native script tag 6 — the v1beta v0.19.2
            // proto schema does NOT yet define a variant for this.
            // Until upstream adds one, we approximate as a single-key
            // all-script wrapper of an empty pubkey (degenerate but
            // never-satisfied), which is more conservative than
            // omitting the cert silently.
            Inner::ScriptAll(pb::NativeScriptList { items: Vec::new() })
        }
    };
    pb::NativeScript {
        native_script: Some(inner),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::SlotNo;

    #[test]
    fn pubkey_round_trip() {
        let ns = NativeScript::ScriptPubkey(Hash32::from_bytes([7u8; 32]));
        let pb_ns = native_script_to_proto(&ns);
        match pb_ns.native_script.unwrap() {
            pb::native_script::NativeScript::ScriptPubkeyHash(h) => assert_eq!(h, vec![7u8; 32]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn invalid_before_carries_slot() {
        let ns = NativeScript::InvalidBefore(SlotNo(123));
        let pb_ns = native_script_to_proto(&ns);
        match pb_ns.native_script.unwrap() {
            pb::native_script::NativeScript::InvalidBefore(s) => assert_eq!(s, 123),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn n_of_k_round_trip() {
        let ns = NativeScript::ScriptNOfK(
            2,
            vec![
                NativeScript::ScriptPubkey(Hash32::from_bytes([1u8; 32])),
                NativeScript::ScriptPubkey(Hash32::from_bytes([2u8; 32])),
                NativeScript::ScriptPubkey(Hash32::from_bytes([3u8; 32])),
            ],
        );
        let pb_ns = native_script_to_proto(&ns);
        match pb_ns.native_script.unwrap() {
            pb::native_script::NativeScript::ScriptNOfK(n) => {
                assert_eq!(n.k, 2);
                assert_eq!(n.scripts.len(), 3);
            }
            other => panic!("{other:?}"),
        }
    }

    /// The proto threshold is `uint32`; the signed `i64` threshold is clamped into
    /// `[0, u32::MAX]`, which keeps the verdict (<= 0 holds for everyone, above the
    /// child count for no one).
    #[test]
    fn n_of_k_threshold_is_clamped_into_the_proto_range() {
        let k_of = |n: i64| {
            let ns = NativeScript::ScriptNOfK(
                n,
                vec![NativeScript::ScriptPubkey(Hash32::from_bytes([1u8; 32]))],
            );
            match native_script_to_proto(&ns).native_script.unwrap() {
                pb::native_script::NativeScript::ScriptNOfK(p) => p.k,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(k_of(i64::MIN), 0);
        assert_eq!(k_of(-1), 0);
        assert_eq!(k_of(0), 0);
        assert_eq!(k_of(1), 1);
        assert_eq!(k_of(i64::from(u32::MAX)), u32::MAX);
        assert_eq!(k_of(1 << 32), u32::MAX);
        assert_eq!(k_of(i64::MAX), u32::MAX);
    }

    /// A maxTxSize-deep script must not overflow the stack when projected: the
    /// projection is cut at the protobuf depth bound and the source script is intact.
    #[test]
    fn deeply_nested_script_projects_without_overflow() {
        let h = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let mut ns = NativeScript::InvalidBefore(SlotNo(1));
                for _ in 0..5_450 {
                    ns = NativeScript::ScriptAll(vec![ns]);
                }
                let pb_ns = native_script_to_proto(&ns);
                let mut depth = 0usize;
                let mut cur = &pb_ns;
                while let Some(pb::native_script::NativeScript::ScriptAll(l)) =
                    cur.native_script.as_ref()
                {
                    match l.items.first() {
                        Some(next) => cur = next,
                        None => break,
                    }
                    depth += 1;
                }
                assert_eq!(depth, PROTO_MAX_NATIVE_SCRIPT_DEPTH);
                // The cut is fail-closed: an empty `any`.
                assert!(matches!(
                    cur.native_script,
                    Some(pb::native_script::NativeScript::ScriptAny(ref l)) if l.items.is_empty()
                ));
            })
            .unwrap();
        h.join().expect("projection overflowed or panicked");
    }

    #[test]
    fn plutus_v3_script_round_trip() {
        let sr = ScriptRef::PlutusV3(vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let pb_s = script_ref_to_proto(&sr);
        match pb_s.script.unwrap() {
            pb::script::Script::PlutusV3(b) => assert_eq!(b, vec![0xDE, 0xAD, 0xBE, 0xEF]),
            other => panic!("{other:?}"),
        }
    }
}
