//! Stack-safe `Drop`, `Clone`, `PartialEq`, `Debug` and serde for the three
//! recursive on-chain value types: [`PlutusData`], [`TransactionMetadatum`] and
//! [`NativeScript`] (Haskell's `Timelock`, also decoded and evaluated with plain
//! recursion and no depth limit).
//!
//! Haskell decodes both with plain recursion and no depth limit (`decodeMetadatum`,
//! `Cardano.Ledger.Metadata` `Metadata.hs:153`; plutus-core `PlutusCore.Data`
//! `decodeData`); the only bound is the transaction size, so a valid transaction can
//! carry about 16,000 levels of nesting (preview block 4,821,137 does). Rust's
//! derived `Drop`, `Clone`, `PartialEq` and `Debug` recurse once per level, and an
//! 8 MiB main-thread stack, a 2 MiB tokio worker or test thread does not survive
//! that. Capping the depth is not an option, because a cap rejects chain data the
//! reference node accepts.
//!
//! - `Drop` is iterative: children are moved onto a heap work list and freed one at a
//!   time, so dropping a value never recurses more than one level.
//! - `Clone`, `PartialEq`, `Debug` and the serde impls keep their natural recursive
//!   shape but run each level through [`grow`], which switches to a freshly allocated
//!   stack segment when the current one is nearly used up (`stacker`, the same
//!   mechanism the UPLC decoder already uses). The serde wire format is unchanged
//!   from the derived one, which matters because both types are bincode-stored in the
//!   UTxO set.

use crate::transaction::{NativeScript, PlutusData, TransactionMetadatum};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Free space below which a new stack segment is allocated.
const RED_ZONE: usize = 64 * 1024;
/// Size of each extra stack segment.
const SEGMENT: usize = 1024 * 1024;

/// Run `f`, first moving to a fresh heap-allocated stack segment if the current
/// stack is nearly exhausted. Makes a recursion's native stack use constant per
/// 1 MiB of nesting instead of fatal.
#[inline]
pub fn grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(RED_ZONE, SEGMENT, f)
}

/// serde `with` module: run the inner (de)serialisation of a recursive field on a
/// stack that can grow, without changing the encoded form.
pub(crate) mod grow_serde {
    use super::*;

    pub fn serialize<T: Serialize, S: Serializer>(value: &T, s: S) -> Result<S::Ok, S::Error> {
        grow(|| value.serialize(s))
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<T, D::Error> {
        grow(|| T::deserialize(d))
    }
}

// ---------------------------------------------------------------------------
// PlutusData
// ---------------------------------------------------------------------------

impl Drop for PlutusData {
    fn drop(&mut self) {
        fn take_children(node: &mut PlutusData, out: &mut Vec<PlutusData>) {
            match node {
                PlutusData::Constr(_, items) | PlutusData::List(items) => {
                    out.extend(std::mem::take(items));
                }
                PlutusData::Map(entries) => {
                    for (k, v) in std::mem::take(entries) {
                        out.push(k);
                        out.push(v);
                    }
                }
                PlutusData::Integer(_) | PlutusData::Bytes(_) => {}
            }
        }
        let mut work = Vec::new();
        take_children(self, &mut work);
        while let Some(mut node) = work.pop() {
            take_children(&mut node, &mut work);
            // `node` drops here with its children already moved out, so its own
            // `drop` finds nothing to descend into.
        }
    }
}

impl Clone for PlutusData {
    fn clone(&self) -> Self {
        grow(|| match self {
            PlutusData::Constr(tag, items) => PlutusData::Constr(*tag, items.clone()),
            PlutusData::Map(entries) => PlutusData::Map(entries.clone()),
            PlutusData::List(items) => PlutusData::List(items.clone()),
            PlutusData::Integer(n) => PlutusData::Integer(n.clone()),
            PlutusData::Bytes(b) => PlutusData::Bytes(b.clone()),
        })
    }
}

impl PartialEq for PlutusData {
    fn eq(&self, other: &Self) -> bool {
        grow(|| match (self, other) {
            (PlutusData::Constr(a, x), PlutusData::Constr(b, y)) => a == b && x == y,
            (PlutusData::Map(x), PlutusData::Map(y)) => x == y,
            (PlutusData::List(x), PlutusData::List(y)) => x == y,
            (PlutusData::Integer(x), PlutusData::Integer(y)) => x == y,
            (PlutusData::Bytes(x), PlutusData::Bytes(y)) => x == y,
            _ => false,
        })
    }
}

impl Eq for PlutusData {}

impl fmt::Debug for PlutusData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        grow(|| match self {
            PlutusData::Constr(tag, items) => {
                f.debug_tuple("Constr").field(tag).field(items).finish()
            }
            PlutusData::Map(entries) => f.debug_tuple("Map").field(entries).finish(),
            PlutusData::List(items) => f.debug_tuple("List").field(items).finish(),
            PlutusData::Integer(n) => f.debug_tuple("Integer").field(n).finish(),
            PlutusData::Bytes(b) => f.debug_tuple("Bytes").field(b).finish(),
        })
    }
}

// ---------------------------------------------------------------------------
// TransactionMetadatum
// ---------------------------------------------------------------------------

impl Drop for TransactionMetadatum {
    fn drop(&mut self) {
        fn take_children(node: &mut TransactionMetadatum, out: &mut Vec<TransactionMetadatum>) {
            match node {
                TransactionMetadatum::List(items) => out.extend(std::mem::take(items)),
                TransactionMetadatum::Map(entries) => {
                    for (k, v) in std::mem::take(entries) {
                        out.push(k);
                        out.push(v);
                    }
                }
                TransactionMetadatum::Int(_)
                | TransactionMetadatum::Bytes(_)
                | TransactionMetadatum::Text(_) => {}
            }
        }
        let mut work = Vec::new();
        take_children(self, &mut work);
        while let Some(mut node) = work.pop() {
            take_children(&mut node, &mut work);
        }
    }
}

impl Clone for TransactionMetadatum {
    fn clone(&self) -> Self {
        grow(|| match self {
            TransactionMetadatum::Map(entries) => TransactionMetadatum::Map(entries.clone()),
            TransactionMetadatum::List(items) => TransactionMetadatum::List(items.clone()),
            TransactionMetadatum::Int(n) => TransactionMetadatum::Int(*n),
            TransactionMetadatum::Bytes(b) => TransactionMetadatum::Bytes(b.clone()),
            TransactionMetadatum::Text(t) => TransactionMetadatum::Text(t.clone()),
        })
    }
}

impl PartialEq for TransactionMetadatum {
    fn eq(&self, other: &Self) -> bool {
        grow(|| match (self, other) {
            (TransactionMetadatum::Map(x), TransactionMetadatum::Map(y)) => x == y,
            (TransactionMetadatum::List(x), TransactionMetadatum::List(y)) => x == y,
            (TransactionMetadatum::Int(x), TransactionMetadatum::Int(y)) => x == y,
            (TransactionMetadatum::Bytes(x), TransactionMetadatum::Bytes(y)) => x == y,
            (TransactionMetadatum::Text(x), TransactionMetadatum::Text(y)) => x == y,
            _ => false,
        })
    }
}

impl Eq for TransactionMetadatum {}

impl fmt::Debug for TransactionMetadatum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        grow(|| match self {
            TransactionMetadatum::Map(entries) => f.debug_tuple("Map").field(entries).finish(),
            TransactionMetadatum::List(items) => f.debug_tuple("List").field(items).finish(),
            TransactionMetadatum::Int(n) => f.debug_tuple("Int").field(n).finish(),
            TransactionMetadatum::Bytes(b) => f.debug_tuple("Bytes").field(b).finish(),
            TransactionMetadatum::Text(t) => f.debug_tuple("Text").field(t).finish(),
        })
    }
}

// ---------------------------------------------------------------------------
// NativeScript
// ---------------------------------------------------------------------------

impl Drop for NativeScript {
    fn drop(&mut self) {
        fn take_children(node: &mut NativeScript, out: &mut Vec<NativeScript>) {
            match node {
                NativeScript::ScriptAll(items)
                | NativeScript::ScriptAny(items)
                | NativeScript::ScriptNOfK(_, items) => out.extend(std::mem::take(items)),
                NativeScript::ScriptPubkey(_)
                | NativeScript::InvalidBefore(_)
                | NativeScript::InvalidHereafter(_)
                | NativeScript::RequireGuard(_) => {}
            }
        }
        let mut work = Vec::new();
        take_children(self, &mut work);
        while let Some(mut node) = work.pop() {
            take_children(&mut node, &mut work);
        }
    }
}

impl Clone for NativeScript {
    fn clone(&self) -> Self {
        grow(|| match self {
            NativeScript::ScriptPubkey(h) => NativeScript::ScriptPubkey(*h),
            NativeScript::ScriptAll(items) => NativeScript::ScriptAll(items.clone()),
            NativeScript::ScriptAny(items) => NativeScript::ScriptAny(items.clone()),
            NativeScript::ScriptNOfK(n, items) => NativeScript::ScriptNOfK(*n, items.clone()),
            NativeScript::InvalidBefore(s) => NativeScript::InvalidBefore(*s),
            NativeScript::InvalidHereafter(s) => NativeScript::InvalidHereafter(*s),
            NativeScript::RequireGuard(c) => NativeScript::RequireGuard(c.clone()),
        })
    }
}

impl PartialEq for NativeScript {
    fn eq(&self, other: &Self) -> bool {
        grow(|| match (self, other) {
            (NativeScript::ScriptPubkey(a), NativeScript::ScriptPubkey(b)) => a == b,
            (NativeScript::ScriptAll(a), NativeScript::ScriptAll(b)) => a == b,
            (NativeScript::ScriptAny(a), NativeScript::ScriptAny(b)) => a == b,
            (NativeScript::ScriptNOfK(n, a), NativeScript::ScriptNOfK(m, b)) => n == m && a == b,
            (NativeScript::InvalidBefore(a), NativeScript::InvalidBefore(b)) => a == b,
            (NativeScript::InvalidHereafter(a), NativeScript::InvalidHereafter(b)) => a == b,
            (NativeScript::RequireGuard(a), NativeScript::RequireGuard(b)) => a == b,
            _ => false,
        })
    }
}

impl Eq for NativeScript {}

impl fmt::Debug for NativeScript {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        grow(|| match self {
            NativeScript::ScriptPubkey(h) => f.debug_tuple("ScriptPubkey").field(h).finish(),
            NativeScript::ScriptAll(items) => f.debug_tuple("ScriptAll").field(items).finish(),
            NativeScript::ScriptAny(items) => f.debug_tuple("ScriptAny").field(items).finish(),
            NativeScript::ScriptNOfK(n, items) => {
                f.debug_tuple("ScriptNOfK").field(n).field(items).finish()
            }
            NativeScript::InvalidBefore(s) => f.debug_tuple("InvalidBefore").field(s).finish(),
            NativeScript::InvalidHereafter(s) => {
                f.debug_tuple("InvalidHereafter").field(s).finish()
            }
            NativeScript::RequireGuard(c) => f.debug_tuple("RequireGuard").field(c).finish(),
        })
    }
}
