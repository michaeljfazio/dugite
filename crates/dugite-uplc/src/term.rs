//! UPLC term and constant AST.
//!
//! This module defines the in-memory representation of Untyped Plutus Core
//! programs after they have been decoded from flat-encoded bytes. The
//! design follows the Haskell reference (`Plutus.Core.Term`) but is
//! adapted to idiomatic Rust:
//!
//!  - Binders use **De Bruijn indices** end-to-end (no `Name`-based
//!    variant). The flat decoder produces `DeBruijn` directly and the
//!    CEK machine consumes it directly; we never carry symbolic names
//!    through the evaluator. This avoids the `NamedDeBruijn` /
//!    `FakeNamedDeBruijn` shuffling that aiken-uplc has to do.
//!
//!  - Sub-terms are `Rc<Term>`: the machine shares them. `Term` is NOT
//!    `Send + Sync`, but CEK evaluation is single-threaded by design.
//!
//!  - The `Constant` enum carries discriminants in the order the Haskell
//!    reference's `DefaultUni` enum uses, so flat-tag decoding is a
//!    direct table lookup.
//!
//! Bit-for-bit compatibility with the Haskell reference is required for
//! every variant — round-trip property tests are in
//! `tests/term_roundtrip.rs` (to be added with the flat decoder).

use crate::data::Data;
use crate::redeemer_resolve::ScriptLanguage;
use crate::shared::{ByteString, Garbage, Integer, List, Text};
use crate::value_map::ValueMap;
use std::rc::Rc;

/// A UPLC term — a single AST node.
///
/// Sub-terms are `Rc<Term>`, and the CEK machine refers to terms through `Rc`
/// only: it never copies a node, because a `constr` or `case` node can be as
/// wide as the script. `Term::clone()` copies one node.
///
/// A term nests as deep as a transaction allows, so nothing here recurses once
/// per level: the machine has an explicit continuation stack, `Drop` and
/// `PartialEq` use a work list and `Debug` is bounded.
#[derive(Clone)]
pub enum Term {
    /// `Var i` — a variable referring to the binder at De Bruijn index
    /// `i` (with `1` being the innermost binder, matching the Haskell
    /// convention).
    Var(u64),

    /// `Lam body` — a lambda abstraction. The body is open under one
    /// additional binder. `Rc<Term>` so that cloning a lambda closure
    /// (e.g. on env lookup) is a refcount bump rather than a deep copy.
    Lam(Rc<Term>),

    /// `App fun arg` — function application. Both sub-terms are `Rc`
    /// so that pushing the argument into a continuation frame is O(1).
    App(Rc<Term>, Rc<Term>),

    /// `Constant c` — a primitive value lifted into a term.
    Const(Constant),

    /// `Delay t` — wraps `t` into a thunk; reduced only by `Force`.
    /// `Rc<Term>` so that cloning a delay thunk is a refcount bump.
    Delay(Rc<Term>),

    /// `Force t` — forces a `Delay`-wrapped thunk.
    Force(Rc<Term>),

    /// `Error` — script failure (the CEK machine raises
    /// [`UplcError::ScriptError`](crate::UplcError::ScriptError)).
    Error,

    /// `Builtin id` — a reference to one of the Plutus-Core builtin
    /// functions, identified by its [`BuiltinId`].
    Builtin(BuiltinId),

    /// `Constr tag args` — Plutus-Core SOP constructor (introduced for
    /// PlutusV3; CIP-0085). Args are `Rc<Term>` so the pending-arg Vec
    /// in the Constr frame can be filled with O(1) refcount bumps.
    Constr { tag: u64, args: Vec<Rc<Term>> },

    /// `Case scrutinee branches` — Plutus-Core SOP case expression
    /// (introduced for PlutusV3; CIP-0085). `Rc` so that picking a
    /// branch from the Cases frame is an O(1) refcount bump.
    Case {
        scrutinee: Rc<Term>,
        branches: Vec<Rc<Term>>,
    },
}

impl Drop for Term {
    fn drop(&mut self) {
        thread_local! {
            /// What a detached child is replaced with.
            static LEAF: Rc<Term> = Rc::new(Term::Error);
        }
        /// Move the children this term is the last owner of to `out`. A shared
        /// child is left to its last owner.
        fn detach(t: &mut Term, out: &mut Vec<Term>) {
            fn own(child: Rc<Term>, out: &mut Vec<Term>) {
                if let Ok(owned) = Rc::try_unwrap(child) {
                    if !owned.is_leaf() {
                        out.push(owned);
                    }
                }
            }
            fn take(x: &mut Rc<Term>, out: &mut Vec<Term>) {
                // `try_with`: a term can be dropped while the thread's locals
                // are being destroyed, when the shared leaf is gone.
                let leaf = LEAF
                    .try_with(Rc::clone)
                    .unwrap_or_else(|_| Rc::new(Term::Error));
                own(std::mem::replace(x, leaf), out);
            }
            match t {
                Term::Var(_) | Term::Const(_) | Term::Error | Term::Builtin(_) => {}
                Term::Lam(x) | Term::Delay(x) | Term::Force(x) => take(x, out),
                Term::App(x, y) => {
                    take(x, out);
                    take(y, out);
                }
                Term::Constr { args, .. } => {
                    for x in std::mem::take(args) {
                        own(x, out);
                    }
                }
                Term::Case {
                    scrutinee,
                    branches,
                } => {
                    take(scrutinee, out);
                    for x in std::mem::take(branches) {
                        own(x, out);
                    }
                }
            }
        }
        if self.is_leaf() {
            return;
        }
        let mut pending: Vec<Term> = Vec::new();
        detach(self, &mut pending);
        while let Some(mut t) = pending.pop() {
            detach(&mut t, &mut pending);
        }
    }
}

impl Term {
    /// A term with no sub-terms.
    fn is_leaf(&self) -> bool {
        matches!(
            self,
            Term::Var(_) | Term::Const(_) | Term::Error | Term::Builtin(_)
        )
    }
}

impl PartialEq for Term {
    fn eq(&self, other: &Self) -> bool {
        let mut pending: Vec<(&Term, &Term)> = vec![(self, other)];
        while let Some((a, b)) = pending.pop() {
            let mut child = |x, y| {
                let (x, y): (&Rc<Term>, &Rc<Term>) = (x, y);
                if !Rc::ptr_eq(x, y) {
                    pending.push((&**x, &**y));
                }
            };
            match (a, b) {
                (Term::Var(x), Term::Var(y)) if x == y => {}
                (Term::Const(x), Term::Const(y)) if x == y => {}
                (Term::Builtin(x), Term::Builtin(y)) if x == y => {}
                (Term::Error, Term::Error) => {}
                (Term::Lam(x), Term::Lam(y))
                | (Term::Delay(x), Term::Delay(y))
                | (Term::Force(x), Term::Force(y)) => child(x, y),
                (Term::App(f, x), Term::App(g, y)) => {
                    child(f, g);
                    child(x, y);
                }
                (Term::Constr { tag: s, args: x }, Term::Constr { tag: t, args: y })
                    if s == t && x.len() == y.len() =>
                {
                    x.iter().zip(y).for_each(|(x, y)| child(x, y));
                }
                (
                    Term::Case {
                        scrutinee: s,
                        branches: x,
                    },
                    Term::Case {
                        scrutinee: t,
                        branches: y,
                    },
                ) if x.len() == y.len() => {
                    child(s, t);
                    x.iter().zip(y).for_each(|(x, y)| child(x, y));
                }
                _ => return false,
            }
        }
        true
    }
}

impl Eq for Term {}

impl std::fmt::Debug for Term {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(_scope) = DebugScope::enter() else {
            return f.write_str("…");
        };
        match self {
            Term::Var(i) => f.debug_tuple("Var").field(i).finish(),
            Term::Lam(x) => f.debug_tuple("Lam").field(x).finish(),
            Term::App(x, y) => f.debug_tuple("App").field(x).field(y).finish(),
            Term::Const(c) => f.debug_tuple("Const").field(c).finish(),
            Term::Delay(x) => f.debug_tuple("Delay").field(x).finish(),
            Term::Force(x) => f.debug_tuple("Force").field(x).finish(),
            Term::Error => f.write_str("Error"),
            Term::Builtin(id) => f.debug_tuple("Builtin").field(id).finish(),
            Term::Constr { tag, args } => f
                .debug_struct("Constr")
                .field("tag", tag)
                .field("args", args)
                .finish(),
            Term::Case {
                scrutinee,
                branches,
            } => f
                .debug_struct("Case")
                .field("scrutinee", scrutinee)
                .field("branches", branches)
                .finish(),
        }
    }
}

/// Primitive constants, in the exact discriminant order used by the
/// Haskell `DefaultUni` enum so flat-tag decoding is a direct mapping.
///
/// The flat encoding tags these via the universe-tag bit sequence
/// described in `crates/dugite-uplc/DESIGN.md` §3.2. New variants for
/// future Plutus versions are appended; we do not reorder.
#[derive(Debug, Clone)]
#[allow(non_camel_case_types)]
pub enum Constant {
    /// Arbitrary-precision integer.
    Integer(Integer),
    /// Byte string, a range of a shared buffer like Haskell's `ByteString`.
    ByteString(ByteString),
    /// UTF-8 string. Decoding rejects non-UTF-8 sequences.
    String(Text),
    /// The unit value `()`.
    Unit,
    /// Boolean.
    Bool(bool),
    /// `ProtoList element_type elements` — a flat-encoded list whose
    /// element type is recorded for type-checking at evaluation time.
    ///
    /// We store both the element-type sequence (`TypeTag`) and the
    /// elements together so the CEK machine can type-check builtin
    /// applications without re-parsing the wire bytes.
    ProtoList {
        elem_type: TypeTag,
        elements: ConstList,
    },
    /// `ProtoPair t1 t2 a b` — a flat-encoded pair, parameterised by
    /// the static types of its components.
    ProtoPair {
        a_type: TypeTag,
        b_type: TypeTag,
        a: ConstBox,
        b: ConstBox,
    },
    /// PlutusData — recursive sum type used by the script context.
    ///
    /// Cloning it, taking it apart and putting it together copies nothing,
    /// matching Haskell's by-reference values: see [`crate::shared`].
    Data(Rc<Data>),
    /// BLS12-381 G1 element. Stored compressed (48 bytes) for canonical
    /// equality — the decompressed point is NOT part of this value; it
    /// is memoized separately, out-of-band, in a capped thread-local
    /// cache keyed by these bytes (`builtin::bls::G1_DECOMPRESS_CACHE`,
    /// #839), so equality/`Clone`/hashing of this `Constant` variant are
    /// unaffected by whether a given point has been decompressed yet.
    /// Shared, which also keeps the `Constant` enum compact.
    Bls12_381G1Element(Rc<[u8; 48]>),
    /// BLS12-381 G2 element. Stored compressed (96 bytes). Shared.
    Bls12_381G2Element(Rc<[u8; 96]>),
    /// BLS12-381 GT (Miller-loop result). The on-chain representation
    /// is canonical-compressed (576 bytes after `final_exponentiation`).
    /// Shared — the variant would otherwise dominate the enum size.
    Bls12_381MlResult(Rc<[u8; 576]>),
    /// PV1.1.0 `(array T)` — an immutable indexed array.  Elements are
    /// all of the same type (recorded in `elem_type` for type-checking).
    Array {
        elem_type: TypeTag,
        elements: ConstList,
    },
    /// PV1.1.0 `value` — a Cardano multi-asset value
    /// `Map<PolicyId, Map<TokenName, Integer>>` (policy IDs and token
    /// names are byte strings, amounts are i128).
    ///
    /// Canonical form requirements (enforced at parse time, matching
    /// the Haskell reference):
    ///   - Outer and inner maps are lexicographically sorted by key.
    ///   - Entries with a zero amount are removed.
    ///   - Empty inner maps (no tokens for a policy) are removed.
    ///   - Duplicate keys: amounts are summed; if the result is zero the
    ///     entry is removed.
    ///   - Policy IDs and token names must be ≤ 32 bytes.
    Value(ValueMap),
}

/// Structural equality. `check_types` is false for the elements of a list or
/// array and the components of a pair: their static types are fixed by the
/// type of the container (decoding builds them from it and `mkCons` checks the
/// head against it), and the container's own types have been compared, so
/// comparing each nested constant's type again would walk a type of depth `k`
/// at nesting level `k` — quadratic in the depth of a nested constant.
///
/// INVARIANT this relies on: every element of a list or array has the type the
/// container records, and each component of a pair the type the pair records.
/// The flat decoder builds constants from the container's type, `mkCons`
/// refuses a head of another type, and the other builtins build lists from
/// elements of the list they were given, so a `Constant` that did not satisfy
/// it could only be built by hand (a test). It is deliberately not checked
/// here: checking is exactly the walk this avoids, and a `debug_assert` would
/// make debug builds quadratic again.
fn constant_eq(a: &Constant, b: &Constant, check_types: bool) -> bool {
    use Constant as C;
    match (a, b) {
        (C::Integer(x), C::Integer(y)) => x == y,
        (C::ByteString(x), C::ByteString(y)) => x == y,
        (C::String(x), C::String(y)) => x == y,
        (C::Unit, C::Unit) => true,
        (C::Bool(x), C::Bool(y)) => x == y,
        (
            C::ProtoList {
                elem_type: t1,
                elements: e1,
            },
            C::ProtoList {
                elem_type: t2,
                elements: e2,
            },
        )
        | (
            C::Array {
                elem_type: t1,
                elements: e1,
            },
            C::Array {
                elem_type: t2,
                elements: e2,
            },
        ) => (!check_types || t1 == t2) && e1 == e2,
        (
            C::ProtoPair {
                a_type: at1,
                b_type: bt1,
                a: a1,
                b: b1,
            },
            C::ProtoPair {
                a_type: at2,
                b_type: bt2,
                a: a2,
                b: b2,
            },
        ) => (!check_types || (at1 == at2 && bt1 == bt2)) && a1 == a2 && b1 == b2,
        (C::Data(x), C::Data(y)) => x == y,
        (C::Bls12_381G1Element(x), C::Bls12_381G1Element(y)) => x == y,
        (C::Bls12_381G2Element(x), C::Bls12_381G2Element(y)) => x == y,
        (C::Bls12_381MlResult(x), C::Bls12_381MlResult(y)) => x == y,
        (C::Value(x), C::Value(y)) => x == y,
        _ => false,
    }
}

impl PartialEq for Constant {
    fn eq(&self, other: &Self) -> bool {
        constant_eq(self, other, true)
    }
}

impl Eq for Constant {}

impl Constant {
    /// A list, array or pair: the variants whose payload holds further
    /// constants.
    pub fn is_container(&self) -> bool {
        matches!(
            self,
            Constant::ProtoList { .. } | Constant::ProtoPair { .. } | Constant::Array { .. }
        )
    }

    /// Static [`TypeTag`] describing this constant's value type.
    /// Used by builtin denotations that need to enforce type matching
    /// at the value level (e.g. `mkCons` must reject a head whose type
    /// disagrees with the list's element type — see #603).
    pub fn type_tag(&self) -> TypeTag {
        match self {
            Constant::Integer(_) => TypeTag::Integer,
            Constant::ByteString(_) => TypeTag::ByteString,
            Constant::String(_) => TypeTag::String,
            Constant::Unit => TypeTag::Unit,
            Constant::Bool(_) => TypeTag::Bool,
            Constant::ProtoList { elem_type, .. } => TypeTag::List(Rc::new(elem_type.clone())),
            Constant::ProtoPair { a_type, b_type, .. } => {
                TypeTag::Pair(Rc::new(a_type.clone()), Rc::new(b_type.clone()))
            }
            Constant::Data(_) => TypeTag::Data,
            Constant::Bls12_381G1Element(_) => TypeTag::Bls12_381G1Element,
            Constant::Bls12_381G2Element(_) => TypeTag::Bls12_381G2Element,
            Constant::Bls12_381MlResult(_) => TypeTag::Bls12_381MlResult,
            Constant::Array { elem_type, .. } => TypeTag::Array(Rc::new(elem_type.clone())),
            Constant::Value(_) => TypeTag::Value,
        }
    }
}

/// Static type-tags for `ProtoList` / `ProtoPair` element types.
///
/// Flat-encoded universe tags are a *bit sequence* (Haskell:
/// `Encoding`-of-`DefaultUni`), but at the term level we only ever
/// inspect the top-level type, so a flat enum here is sufficient.
/// Nested universes (lists of lists, pairs of pairs) are still
/// representable because the constants themselves recurse.
///
/// A constant's type is as deep as its script allows (plutus bounds it only
/// from protocol version 11, and a transaction can carry tens of thousands of
/// levels), so the representation and every operation on it must stay safe at
/// that depth:
///
/// - Children are `Rc`-shared, so `Clone` is a refcount bump and a type is
///   materialised ONCE per constant (the flat decoder also hash-conses equal
///   subtrees, so equal types are pointer-equal and compare in O(1)).
/// - `PartialEq` and `Drop` are written with explicit work stacks, and `Debug`
///   is depth- and size-bounded, so none of them recurses once per level.
#[allow(non_camel_case_types)]
#[derive(Clone)]
pub enum TypeTag {
    Integer,
    ByteString,
    String,
    Unit,
    Bool,
    Data,
    List(Rc<TypeTag>),
    Pair(Rc<TypeTag>, Rc<TypeTag>),
    Bls12_381G1Element,
    Bls12_381G2Element,
    Bls12_381MlResult,
    /// PV1.1.0 immutable array type.
    Array(Rc<TypeTag>),
    /// PV1.1.0 multi-asset value type.
    Value,
}

impl TypeTag {
    /// A type with no type arguments.
    fn is_leaf(&self) -> bool {
        !matches!(
            self,
            TypeTag::List(_) | TypeTag::Pair(..) | TypeTag::Array(_)
        )
    }
}

impl PartialEq for TypeTag {
    fn eq(&self, other: &Self) -> bool {
        let mut pending: Vec<(&TypeTag, &TypeTag)> = vec![(self, other)];
        while let Some((a, b)) = pending.pop() {
            // Counted in this crate's unit tests only; nothing in any other build.
            crate::flat::work::type_eq_step();
            match (a, b) {
                (TypeTag::List(x), TypeTag::List(y)) | (TypeTag::Array(x), TypeTag::Array(y)) => {
                    // Equal pointers are equal types: the common case, since
                    // the types of one decoded constant share their subtrees.
                    if !Rc::ptr_eq(x, y) {
                        pending.push((x, y));
                    }
                }
                (TypeTag::Pair(x1, x2), TypeTag::Pair(y1, y2)) => {
                    if !Rc::ptr_eq(x1, y1) {
                        pending.push((x1, y1));
                    }
                    if !Rc::ptr_eq(x2, y2) {
                        pending.push((x2, y2));
                    }
                }
                _ if a.is_leaf()
                    && b.is_leaf()
                    && std::mem::discriminant(a) == std::mem::discriminant(b) => {}
                _ => return false,
            }
        }
        true
    }
}

impl Eq for TypeTag {}

impl Drop for TypeTag {
    fn drop(&mut self) {
        // Detach the children this value is the LAST owner of into a work list
        // and drop them one at a time, so dropping a deeply nested type never
        // recurses. A shared child is only decremented; its last owner does
        // the same.
        if self.is_leaf() {
            return;
        }
        thread_local! {
            /// What a detached child is replaced with: one shared leaf per
            /// thread, so dropping a type allocates nothing per node.
            static LEAF: Rc<TypeTag> = Rc::new(TypeTag::Unit);
        }
        fn detach(t: &mut TypeTag, out: &mut Vec<TypeTag>) {
            let mut take = |x: &mut Rc<TypeTag>| {
                // `try_with`: a type can be dropped while the thread's locals
                // are being destroyed, when the shared leaf is gone.
                let leaf = LEAF
                    .try_with(Rc::clone)
                    .unwrap_or_else(|_| Rc::new(TypeTag::Unit));
                let child = std::mem::replace(x, leaf);
                if let Ok(owned) = Rc::try_unwrap(child) {
                    out.push(owned);
                }
            };
            match t {
                TypeTag::List(x) | TypeTag::Array(x) => take(x),
                TypeTag::Pair(x, y) => {
                    take(x);
                    take(y);
                }
                _ => {}
            }
        }
        let mut pending: Vec<TypeTag> = Vec::new();
        detach(self, &mut pending);
        while let Some(mut t) = pending.pop() {
            detach(&mut t, &mut pending);
        }
    }
}

/// Bounded `Debug` state: types and constants nest as deep as a script allows
/// and can share subtrees, so an unbounded rendering is both a stack hazard
/// and, on a shared tree, exponentially large. Error paths format types and
/// constants eagerly (`{ty:?}`), so every `Debug` of a type or a nested
/// constant stops at [`DEBUG_MAX_DEPTH`] levels and [`DEBUG_MAX_NODES`] nodes
/// and prints an ellipsis beyond. A type of up to 32 atoms (the protocol
/// version 11 limit) is printed in full.
const DEBUG_MAX_DEPTH: u32 = 64;
const DEBUG_MAX_NODES: u32 = 4096;

thread_local! {
    static DEBUG_STATE: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// Entered by one nested `Debug` call; `None` means "print an ellipsis".
pub(crate) struct DebugScope;

impl DebugScope {
    pub(crate) fn enter() -> Option<DebugScope> {
        DEBUG_STATE.with(|c| {
            let (mut depth, mut budget) = c.get();
            if depth == 0 {
                budget = DEBUG_MAX_NODES;
            }
            if depth >= DEBUG_MAX_DEPTH || budget == 0 {
                return None;
            }
            depth += 1;
            budget -= 1;
            c.set((depth, budget));
            Some(DebugScope)
        })
    }
}

impl Drop for DebugScope {
    fn drop(&mut self) {
        DEBUG_STATE.with(|c| {
            let (depth, budget) = c.get();
            c.set((depth.saturating_sub(1), budget));
        });
    }
}

impl std::fmt::Debug for TypeTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(_scope) = DebugScope::enter() else {
            return f.write_str("…");
        };
        match self {
            TypeTag::Integer => f.write_str("Integer"),
            TypeTag::ByteString => f.write_str("ByteString"),
            TypeTag::String => f.write_str("String"),
            TypeTag::Unit => f.write_str("Unit"),
            TypeTag::Bool => f.write_str("Bool"),
            TypeTag::Data => f.write_str("Data"),
            TypeTag::List(x) => f.debug_tuple("List").field(x).finish(),
            TypeTag::Pair(x, y) => f.debug_tuple("Pair").field(x).field(y).finish(),
            TypeTag::Bls12_381G1Element => f.write_str("Bls12_381G1Element"),
            TypeTag::Bls12_381G2Element => f.write_str("Bls12_381G2Element"),
            TypeTag::Bls12_381MlResult => f.write_str("Bls12_381MlResult"),
            TypeTag::Array(x) => f.debug_tuple("Array").field(x).finish(),
            TypeTag::Value => f.write_str("Value"),
        }
    }
}

/// Run `f` on a stack that is grown if the remaining one is nearly used up.
/// The recursion of nested constants (`Clone` is shared and freeing does not
/// recurse, but `PartialEq` walks the value) goes through this once per nested
/// container level, so a value as deep as a transaction allows cannot overflow
/// the thread's stack. Same parameters as the flat decoder's term recursion.
#[inline]
pub(crate) fn on_grown_stack<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(128 * 1024, 1024 * 1024, f)
}

/// The elements of a list or array constant: an immutable [`List`], so that
/// what costs a constant in Haskell (a clone, the tail, a new head) copies
/// nothing here.
///
/// The elements of a `list data` are held as `Data`, and those of a
/// `list (pair data data)` as pairs of `Data`: `listData`, `unConstrData`,
/// `mapData` and the like then refer to the list they are given, as Haskell's
/// `List`, `Constr` and `Map` do.
///
/// `PartialEq` recurses once per nested level and so runs on a grown stack
/// ([`on_grown_stack`]); `Debug` is bounded.
#[derive(Clone)]
pub struct ConstList(Elements);

/// The representation follows from the elements; the empty list has any.
#[derive(Clone)]
enum Elements {
    Constants(List<Constant>),
    Data(List<Data>),
    Pairs(List<(Data, Data)>),
}

/// The two sides of a `pair data data`.
fn data_pair(c: &Constant) -> Option<(Data, Data)> {
    match c {
        Constant::ProtoPair { a, b, .. } => match (&**a, &**b) {
            (Constant::Data(a), Constant::Data(b)) => Some(((**a).clone(), (**b).clone())),
            _ => None,
        },
        _ => None,
    }
}

fn data_constant(d: &Data) -> Constant {
    Constant::Data(Rc::new(d.clone()))
}

fn pair_constant((a, b): &(Data, Data)) -> Constant {
    Constant::ProtoPair {
        a_type: TypeTag::Data,
        b_type: TypeTag::Data,
        a: ConstBox::new(data_constant(a)),
        b: ConstBox::new(data_constant(b)),
    }
}

impl ConstList {
    pub fn new(v: Vec<Constant>) -> Self {
        ConstList(match v.first() {
            Some(Constant::Data(_)) => {
                let data = v.iter().map(|c| match c {
                    Constant::Data(d) => Some((**d).clone()),
                    _ => None,
                });
                match data.collect::<Option<Vec<Data>>>() {
                    Some(data) => Elements::Data(data.into()),
                    None => Elements::Constants(v.into()),
                }
            }
            Some(Constant::ProtoPair { .. }) => {
                match v.iter().map(data_pair).collect::<Option<Vec<_>>>() {
                    Some(pairs) => Elements::Pairs(pairs.into()),
                    None => Elements::Constants(v.into()),
                }
            }
            _ => Elements::Constants(v.into()),
        })
    }

    pub fn len(&self) -> usize {
        match &self.0 {
            Elements::Constants(l) => l.len(),
            Elements::Data(l) => l.len(),
            Elements::Pairs(l) => l.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match &self.0 {
            Elements::Constants(l) => l.is_empty(),
            Elements::Data(l) => l.is_empty(),
            Elements::Pairs(l) => l.is_empty(),
        }
    }

    pub fn get(&self, index: usize) -> Option<Constant> {
        match &self.0 {
            Elements::Constants(l) => l.get(index).cloned(),
            Elements::Data(l) => l.get(index).map(data_constant),
            Elements::Pairs(l) => l.get(index).map(pair_constant),
        }
    }

    pub fn first(&self) -> Option<Constant> {
        self.get(0)
    }

    /// The list without its first `n` elements.
    pub fn skip(&self, n: usize) -> ConstList {
        ConstList(match &self.0 {
            Elements::Constants(l) => Elements::Constants(l.skip(n)),
            Elements::Data(l) => Elements::Data(l.skip(n)),
            Elements::Pairs(l) => Elements::Pairs(l.skip(n)),
        })
    }

    /// The first element and the others.
    pub fn uncons(&self) -> Option<(Constant, ConstList)> {
        Some((self.first()?, self.skip(1)))
    }

    /// The list with `head` before it. The caller has checked that `head` has
    /// the type of the elements.
    pub fn cons(&self, head: Constant) -> ConstList {
        if let Constant::Data(d) = &head {
            if let Some(list) = self.data() {
                return List::cons((**d).clone(), list).into();
            }
        }
        if let Some(pair) = data_pair(&head) {
            if let Some(list) = self.pairs() {
                return List::cons(pair, list).into();
            }
        }
        ConstList(Elements::Constants(match &self.0 {
            Elements::Constants(l) => List::cons(head, l.clone()),
            // Elements of another type than the head.
            _ => std::iter::once(head).chain(self.iter()).collect(),
        }))
    }

    /// The elements of a `list data`.
    pub fn data(&self) -> Option<List<Data>> {
        match &self.0 {
            Elements::Data(l) => Some(l.clone()),
            _ => self.is_empty().then(List::new),
        }
    }

    /// The elements of a `list (pair data data)`.
    pub fn pairs(&self) -> Option<List<(Data, Data)>> {
        match &self.0 {
            Elements::Pairs(l) => Some(l.clone()),
            _ => self.is_empty().then(List::new),
        }
    }

    /// The same elements where [`Self::get`] is constant time: an array.
    pub fn contiguous(&self) -> ConstList {
        ConstList(match &self.0 {
            Elements::Constants(l) => Elements::Constants(l.contiguous()),
            Elements::Data(l) => Elements::Data(l.contiguous()),
            Elements::Pairs(l) => Elements::Pairs(l.contiguous()),
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = Constant> + '_ {
        let (constants, data, pairs) = match &self.0 {
            Elements::Constants(l) => (Some(l), None, None),
            Elements::Data(l) => (None, Some(l), None),
            Elements::Pairs(l) => (None, None, Some(l)),
        };
        let constants = constants.into_iter().flatten().cloned();
        let data = data.into_iter().flatten().map(data_constant);
        let pairs = pairs.into_iter().flatten().map(pair_constant);
        constants.chain(data).chain(pairs)
    }

    pub fn into_vec(self) -> Vec<Constant> {
        self.iter().collect()
    }

    /// The representation, for measuring what it holds
    /// ([`crate::retained::retained_bytes`]).
    pub(crate) fn parts(&self) -> ListParts<'_> {
        match &self.0 {
            Elements::Constants(l) => ListParts::Constants(l),
            Elements::Data(l) => ListParts::Data(l),
            Elements::Pairs(l) => ListParts::Pairs(l),
        }
    }
}

pub(crate) enum ListParts<'a> {
    Constants(&'a List<Constant>),
    Data(&'a List<Data>),
    Pairs(&'a List<(Data, Data)>),
}

impl Default for ConstList {
    fn default() -> Self {
        ConstList(Elements::Constants(List::new()))
    }
}

impl From<Vec<Constant>> for ConstList {
    fn from(v: Vec<Constant>) -> Self {
        ConstList::new(v)
    }
}

impl From<List<Data>> for ConstList {
    fn from(l: List<Data>) -> Self {
        ConstList(Elements::Data(l))
    }
}

impl From<List<(Data, Data)>> for ConstList {
    fn from(l: List<(Data, Data)>) -> Self {
        ConstList(Elements::Pairs(l))
    }
}

impl FromIterator<Constant> for ConstList {
    fn from_iter<I: IntoIterator<Item = Constant>>(iter: I) -> Self {
        ConstList::new(iter.into_iter().collect())
    }
}

impl PartialEq for ConstList {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Elements::Constants(a), Elements::Constants(b)) => {
                let compare = || {
                    a.iter()
                        .zip(b.iter())
                        .all(|(a, b)| constant_eq(a, b, false))
                };
                a.same(b)
                    || (a.len() == b.len()
                        && if a.iter().any(Constant::is_container) {
                            on_grown_stack(compare)
                        } else {
                            compare()
                        })
            }
            (Elements::Data(a), Elements::Data(b)) => a == b,
            (Elements::Pairs(a), Elements::Pairs(b)) => a == b,
            _ => self.is_empty() && other.is_empty(),
        }
    }
}

impl Eq for ConstList {}

impl std::fmt::Debug for ConstList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Elements::Constants(l) => l.fmt(f),
            Elements::Data(l) => l.fmt(f),
            Elements::Pairs(l) => l.fmt(f),
        }
    }
}

/// One component of a pair constant: a shared, immutable [`Constant`] (see
/// [`ConstList`] for why).
#[derive(Clone)]
pub struct ConstBox(Rc<Constant>);

impl ConstBox {
    pub fn new(c: Constant) -> Self {
        ConstBox(Rc::new(c))
    }

    /// The shared constant, for measuring what it holds
    /// ([`crate::retained::retained_bytes`]).
    pub(crate) fn as_rc(&self) -> &Rc<Constant> {
        &self.0
    }

    /// The component as an owned constant (a shallow copy if it is shared).
    pub fn into_inner(mut self) -> Constant {
        let rc = std::mem::replace(&mut self.0, Rc::new(Constant::Unit));
        Rc::try_unwrap(rc).unwrap_or_else(|shared| (*shared).clone())
    }
}

impl From<Constant> for ConstBox {
    fn from(c: Constant) -> Self {
        ConstBox::new(c)
    }
}

impl std::ops::Deref for ConstBox {
    type Target = Constant;
    fn deref(&self) -> &Constant {
        &self.0
    }
}

impl PartialEq for ConstBox {
    fn eq(&self, other: &Self) -> bool {
        if Rc::ptr_eq(&self.0, &other.0) {
            return true;
        }
        if self.0.is_container() {
            on_grown_stack(|| constant_eq(&self.0, &other.0, false))
        } else {
            constant_eq(&self.0, &other.0, false)
        }
    }
}

impl Eq for ConstBox {}

impl std::fmt::Debug for ConstBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(_scope) = DebugScope::enter() else {
            return f.write_str("…");
        };
        std::fmt::Debug::fmt(&*self.0, f)
    }
}

impl Drop for ConstBox {
    fn drop(&mut self) {
        if let Some(c) = Rc::get_mut(&mut self.0) {
            if c.is_container() {
                Garbage::constant(std::mem::replace(c, Constant::Unit)).free();
            }
        }
    }
}

/// All Plutus Core builtin function identifiers.
///
/// The discriminants match the Haskell `DefaultFun` enum order verbatim
/// — that ordering is **normative** because the flat encoding stores
/// the builtin as a raw `u8` discriminant. Reordering would break wire
/// compatibility with cardano-node. See the formal spec
/// (plutus-core/docs/) for the authoritative list per Plutus version.
///
/// Additions follow protocol-version gating in cardano-ledger:
///
/// - PV1..  : 0–27 (Plutus V1)
/// - PV6..  : 28..52 (V2 additions; CIP-0033)
/// - PV9..  : V3 additions (CIP-0035 — keccak_256, blake2b_224, BLS12-381
///   ops, integerToByteString, byteStringToInteger, andByteString,
///   orByteString, xorByteString, complementByteString, readBit,
///   writeBits, replicateByte, shiftByteString, rotateByteString,
///   countSetBits, findFirstSetBit, ripemd_160, expModInteger, plus the
///   SOP constructors)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
// Variant names mirror the Haskell `DefaultFun` spelling 1:1 (which
// uses `Bls12_381_G1_Add`, `Sha2_256`, etc. — underscore-separated by
// design). Suppressing the lint here keeps the spec-aligned spelling.
#[allow(non_camel_case_types)]
pub enum BuiltinId {
    AddInteger = 0,
    SubtractInteger = 1,
    MultiplyInteger = 2,
    DivideInteger = 3,
    QuotientInteger = 4,
    RemainderInteger = 5,
    ModInteger = 6,
    EqualsInteger = 7,
    LessThanInteger = 8,
    LessThanEqualsInteger = 9,
    AppendByteString = 10,
    ConsByteString = 11,
    SliceByteString = 12,
    LengthOfByteString = 13,
    IndexByteString = 14,
    EqualsByteString = 15,
    LessThanByteString = 16,
    LessThanEqualsByteString = 17,
    Sha2_256 = 18,
    Sha3_256 = 19,
    Blake2b_256 = 20,
    VerifyEd25519Signature = 21,
    AppendString = 22,
    EqualsString = 23,
    EncodeUtf8 = 24,
    DecodeUtf8 = 25,
    IfThenElse = 26,
    ChooseUnit = 27,
    Trace = 28,
    FstPair = 29,
    SndPair = 30,
    ChooseList = 31,
    MkCons = 32,
    HeadList = 33,
    TailList = 34,
    NullList = 35,
    ChooseData = 36,
    ConstrData = 37,
    MapData = 38,
    ListData = 39,
    IData = 40,
    BData = 41,
    UnConstrData = 42,
    UnMapData = 43,
    UnListData = 44,
    UnIData = 45,
    UnBData = 46,
    EqualsData = 47,
    MkPairData = 48,
    MkNilData = 49,
    MkNilPairData = 50,
    SerialiseData = 51,
    VerifyEcdsaSecp256k1Signature = 52,
    VerifySchnorrSecp256k1Signature = 53,
    // ── PlutusV3 additions ──────────────────────────────────────────
    Bls12_381_G1_Add = 54,
    Bls12_381_G1_Neg = 55,
    Bls12_381_G1_ScalarMul = 56,
    Bls12_381_G1_Equal = 57,
    Bls12_381_G1_Compress = 58,
    Bls12_381_G1_Uncompress = 59,
    Bls12_381_G1_HashToGroup = 60,
    Bls12_381_G2_Add = 61,
    Bls12_381_G2_Neg = 62,
    Bls12_381_G2_ScalarMul = 63,
    Bls12_381_G2_Equal = 64,
    Bls12_381_G2_Compress = 65,
    Bls12_381_G2_Uncompress = 66,
    Bls12_381_G2_HashToGroup = 67,
    Bls12_381_MillerLoop = 68,
    Bls12_381_MulMlResult = 69,
    Bls12_381_FinalVerify = 70,
    Keccak_256 = 71,
    Blake2b_224 = 72,
    // SOP / case-on-Constr (PlutusV3).
    IntegerToByteString = 73,
    ByteStringToInteger = 74,
    AndByteString = 75,
    OrByteString = 76,
    XorByteString = 77,
    ComplementByteString = 78,
    ReadBit = 79,
    WriteBits = 80,
    ReplicateByte = 81,
    ShiftByteString = 82,
    RotateByteString = 83,
    CountSetBits = 84,
    FindFirstSetBit = 85,
    Ripemd_160 = 86,
    ExpModInteger = 87,
    // ── PV1.1.0 additions ───────────────────────────────────────────────
    // Wire IDs 88-100 per IntersectMBO/plutus DefaultFun ordering
    // (explicit hand-written Flat instance in Builtins.hs, NOT toEnum order).
    /// `dropList : (Integer, list T) -> list T` (PV1.1.0). Wire ID 88.
    DropList = 88,
    /// `lengthOfArray : (array T) -> Integer` (PV1.1.0). Wire ID 89.
    LengthOfArray = 89,
    /// `listToArray : (list T) -> (array T)` (PV1.1.0). Wire ID 90.
    ListToArray = 90,
    /// `indexArray : (array T, Integer) -> T` (PV1.1.0). Wire ID 91.
    IndexArray = 91,
    /// `bls12_381_G1_multiScalarMul : (list Integer) -> (list G1) -> G1` (PV1.1.0). Wire ID 92.
    Bls12_381_G1_MultiScalarMul = 92,
    /// `bls12_381_G2_multiScalarMul : (list Integer) -> (list G2) -> G2` (PV1.1.0). Wire ID 93.
    Bls12_381_G2_MultiScalarMul = 93,
    /// `insertCoin : ByteString -> ByteString -> Integer -> Value -> Value` (PV1.1.0). Wire ID 94.
    InsertCoin = 94,
    /// `lookupCoin : ByteString -> ByteString -> Value -> Integer` (PV1.1.0). Wire ID 95.
    LookupCoin = 95,
    /// `unionValue : Value -> Value -> Value` (PV1.1.0). Wire ID 96.
    UnionValue = 96,
    /// `valueContains : Value -> Value -> Bool` (PV1.1.0). Wire ID 97.
    ValueContains = 97,
    /// `valueData : Value -> Data` (PV1.1.0). Wire ID 98.
    ValueData = 98,
    /// `unValueData : Data -> Value` (PV1.1.0). Wire ID 99.
    UnValueData = 99,
    /// `scaleValue : Integer -> Value -> Value` (PV1.1.0). Wire ID 100.
    ScaleValue = 100,
}

impl BuiltinId {
    /// Parse a builtin id from the raw 7-bit wire discriminant.
    ///
    /// Unknown discriminants are an error rather than a panic — the
    /// flat decoder calls this on every `Term::Builtin` we see and
    /// must reject adversarial inputs cleanly. The table is
    /// authoritative against the Haskell `DefaultFun` enum order in
    /// `IntersectMBO/plutus:plutus-core/.../Default/Builtins.hs`.
    pub fn from_u8(raw: u8) -> Result<Self, crate::UplcError> {
        match raw {
            0 => Ok(BuiltinId::AddInteger),
            1 => Ok(BuiltinId::SubtractInteger),
            2 => Ok(BuiltinId::MultiplyInteger),
            3 => Ok(BuiltinId::DivideInteger),
            4 => Ok(BuiltinId::QuotientInteger),
            5 => Ok(BuiltinId::RemainderInteger),
            6 => Ok(BuiltinId::ModInteger),
            7 => Ok(BuiltinId::EqualsInteger),
            8 => Ok(BuiltinId::LessThanInteger),
            9 => Ok(BuiltinId::LessThanEqualsInteger),
            10 => Ok(BuiltinId::AppendByteString),
            11 => Ok(BuiltinId::ConsByteString),
            12 => Ok(BuiltinId::SliceByteString),
            13 => Ok(BuiltinId::LengthOfByteString),
            14 => Ok(BuiltinId::IndexByteString),
            15 => Ok(BuiltinId::EqualsByteString),
            16 => Ok(BuiltinId::LessThanByteString),
            17 => Ok(BuiltinId::LessThanEqualsByteString),
            18 => Ok(BuiltinId::Sha2_256),
            19 => Ok(BuiltinId::Sha3_256),
            20 => Ok(BuiltinId::Blake2b_256),
            21 => Ok(BuiltinId::VerifyEd25519Signature),
            22 => Ok(BuiltinId::AppendString),
            23 => Ok(BuiltinId::EqualsString),
            24 => Ok(BuiltinId::EncodeUtf8),
            25 => Ok(BuiltinId::DecodeUtf8),
            26 => Ok(BuiltinId::IfThenElse),
            27 => Ok(BuiltinId::ChooseUnit),
            28 => Ok(BuiltinId::Trace),
            29 => Ok(BuiltinId::FstPair),
            30 => Ok(BuiltinId::SndPair),
            31 => Ok(BuiltinId::ChooseList),
            32 => Ok(BuiltinId::MkCons),
            33 => Ok(BuiltinId::HeadList),
            34 => Ok(BuiltinId::TailList),
            35 => Ok(BuiltinId::NullList),
            36 => Ok(BuiltinId::ChooseData),
            37 => Ok(BuiltinId::ConstrData),
            38 => Ok(BuiltinId::MapData),
            39 => Ok(BuiltinId::ListData),
            40 => Ok(BuiltinId::IData),
            41 => Ok(BuiltinId::BData),
            42 => Ok(BuiltinId::UnConstrData),
            43 => Ok(BuiltinId::UnMapData),
            44 => Ok(BuiltinId::UnListData),
            45 => Ok(BuiltinId::UnIData),
            46 => Ok(BuiltinId::UnBData),
            47 => Ok(BuiltinId::EqualsData),
            48 => Ok(BuiltinId::MkPairData),
            49 => Ok(BuiltinId::MkNilData),
            50 => Ok(BuiltinId::MkNilPairData),
            51 => Ok(BuiltinId::SerialiseData),
            52 => Ok(BuiltinId::VerifyEcdsaSecp256k1Signature),
            53 => Ok(BuiltinId::VerifySchnorrSecp256k1Signature),
            54 => Ok(BuiltinId::Bls12_381_G1_Add),
            55 => Ok(BuiltinId::Bls12_381_G1_Neg),
            56 => Ok(BuiltinId::Bls12_381_G1_ScalarMul),
            57 => Ok(BuiltinId::Bls12_381_G1_Equal),
            58 => Ok(BuiltinId::Bls12_381_G1_Compress),
            59 => Ok(BuiltinId::Bls12_381_G1_Uncompress),
            60 => Ok(BuiltinId::Bls12_381_G1_HashToGroup),
            61 => Ok(BuiltinId::Bls12_381_G2_Add),
            62 => Ok(BuiltinId::Bls12_381_G2_Neg),
            63 => Ok(BuiltinId::Bls12_381_G2_ScalarMul),
            64 => Ok(BuiltinId::Bls12_381_G2_Equal),
            65 => Ok(BuiltinId::Bls12_381_G2_Compress),
            66 => Ok(BuiltinId::Bls12_381_G2_Uncompress),
            67 => Ok(BuiltinId::Bls12_381_G2_HashToGroup),
            68 => Ok(BuiltinId::Bls12_381_MillerLoop),
            69 => Ok(BuiltinId::Bls12_381_MulMlResult),
            70 => Ok(BuiltinId::Bls12_381_FinalVerify),
            71 => Ok(BuiltinId::Keccak_256),
            72 => Ok(BuiltinId::Blake2b_224),
            73 => Ok(BuiltinId::IntegerToByteString),
            74 => Ok(BuiltinId::ByteStringToInteger),
            75 => Ok(BuiltinId::AndByteString),
            76 => Ok(BuiltinId::OrByteString),
            77 => Ok(BuiltinId::XorByteString),
            78 => Ok(BuiltinId::ComplementByteString),
            79 => Ok(BuiltinId::ReadBit),
            80 => Ok(BuiltinId::WriteBits),
            81 => Ok(BuiltinId::ReplicateByte),
            82 => Ok(BuiltinId::ShiftByteString),
            83 => Ok(BuiltinId::RotateByteString),
            84 => Ok(BuiltinId::CountSetBits),
            85 => Ok(BuiltinId::FindFirstSetBit),
            86 => Ok(BuiltinId::Ripemd_160),
            87 => Ok(BuiltinId::ExpModInteger),
            88 => Ok(BuiltinId::DropList),
            89 => Ok(BuiltinId::LengthOfArray),
            90 => Ok(BuiltinId::ListToArray),
            91 => Ok(BuiltinId::IndexArray),
            92 => Ok(BuiltinId::Bls12_381_G1_MultiScalarMul),
            93 => Ok(BuiltinId::Bls12_381_G2_MultiScalarMul),
            94 => Ok(BuiltinId::InsertCoin),
            95 => Ok(BuiltinId::LookupCoin),
            96 => Ok(BuiltinId::UnionValue),
            97 => Ok(BuiltinId::ValueContains),
            98 => Ok(BuiltinId::ValueData),
            99 => Ok(BuiltinId::UnValueData),
            100 => Ok(BuiltinId::ScaleValue),
            _ => Err(crate::UplcError::FlatDecode(format!(
                "unknown builtin id {raw} (max recognised: 100)"
            ))),
        }
    }

    /// Wire-discriminant byte for flat encoding (7-bit field). Inverse
    /// of [`Self::from_u8`].
    pub fn as_u8(&self) -> u8 {
        // `#[repr(u8)]` on the enum makes the discriminant accessible
        // via a single cast — no match expression required.
        *self as u8
    }

    /// Whether this builtin is *available* (exists at all, independent of
    /// its cost/denotation) for `(language, major_pv)`.
    ///
    /// Mirrors Haskell `builtinsAvailableIn :: PlutusLedgerLanguage ->
    /// MajorProtocolVersion -> Set.Set DefaultFun`
    /// (`plutus-ledger-api/src/PlutusLedgerApi/Common/Versions.hs`), which
    /// folds `builtinsIntroducedIn` up to and including `major_pv`. This is
    /// a **distinct axis** from [`crate::builtin::semantics::SemanticsVariant`]
    /// (which governs the *denotation/costing* of a builtin that is already
    /// available) — a builtin can be unavailable (this check fails, decode
    /// must reject) or available-but-differently-costed (semantics variant
    /// applies once evaluation proceeds).
    ///
    /// The six wire-ID batches below are contiguous ranges by construction
    /// (`BuiltinId`'s discriminants are assigned in Haskell `DefaultFun`
    /// declaration order, which is itself batch-ordered), so matching on
    /// `as_u8()` ranges reproduces the authoritative table exactly. Batch
    /// boundaries and the "earliest (language, PV)" cells are verified
    /// against IntersectMBO/plutus tag `1.65.0.0`
    /// (`.claude/agent-memory/cardano-haskell-oracle/plutus-builtin-availability-gate.md`,
    /// section 4's compact table):
    ///
    /// | batch | wire IDs | V1 from | V2 from | V3 from |
    /// |---|---|---|---|---|
    /// | 1 (Alonzo base set)                     | 0–50   | PV5  | PV7  | PV9  |
    /// | 2 (`serialiseData`)                     | 51     | PV11 | PV7  | PV9  |
    /// | 3 (ECDSA/Schnorr secp256k1)              | 52–53  | PV11 | PV8  | PV9  |
    /// | 4a (BLS12-381, `keccak_256`,`blake2b_224`)| 54–72 | PV11 | PV11 | PV9  |
    /// | 4b (`integerToByteString`/`byteStringToInteger`) | 73–74 | PV11 | PV10 | PV9 |
    /// | 5 (bitwise ops, `ripemd_160`)            | 75–86  | PV11 | PV11 | PV10 |
    /// | 6 (`expModInteger`, `dropList`, array/value ops) | 87–100 | PV11 | PV11 | PV11 |
    ///
    /// Notably PlutusV1 is **not** frozen at the Alonzo base set forever:
    /// from PV11 (`vanRossemPV`) a V1 script may reference every later
    /// batch (2 through 6) at once — Haskell's `builtinsIntroducedIn
    /// PlutusV1` has exactly two map entries (`alonzoPV`, `vanRossemPV`).
    ///
    /// ## PlutusV4 (Dijkstra)
    ///
    /// `IntersectMBO/plutus`'s `PlutusLedgerLanguage` sum type has no `V4`
    /// constructor at all (still-open `plutus#7342`) — there is no
    /// V4-specific `DefaultFun` availability table to diverge from V3's,
    /// and cardano-ledger's `PlutusV4` wraps V3's evaluation context
    /// verbatim. Every V4 arm below therefore mirrors its V3 sibling
    /// exactly. See `ScriptLanguage`'s doc comment
    /// (`dugite-uplc/src/redeemer_resolve.rs`) for the full citation.
    pub fn is_available_in(self, language: ScriptLanguage, major_pv: u32) -> bool {
        let earliest_pv: u32 = match self.as_u8() {
            // batch1: Alonzo-era arithmetic/bytestring/string/data/list/pair.
            0..=50 => match language {
                ScriptLanguage::PlutusV1 => 5,
                ScriptLanguage::PlutusV2 => 7,
                ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => 9,
            },
            // batch2: SerialiseData.
            51 => match language {
                ScriptLanguage::PlutusV1 => 11,
                ScriptLanguage::PlutusV2 => 7,
                ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => 9,
            },
            // batch3: VerifyEcdsaSecp256k1Signature, VerifySchnorrSecp256k1Signature.
            52..=53 => match language {
                ScriptLanguage::PlutusV1 => 11,
                ScriptLanguage::PlutusV2 => 8,
                ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => 9,
            },
            // batch4a: BLS12-381 G1/G2/pairing ops, Keccak_256, Blake2b_224.
            54..=72 => match language {
                ScriptLanguage::PlutusV1 => 11,
                ScriptLanguage::PlutusV2 => 11,
                ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => 9,
            },
            // batch4b: IntegerToByteString, ByteStringToInteger.
            73..=74 => match language {
                ScriptLanguage::PlutusV1 => 11,
                ScriptLanguage::PlutusV2 => 10,
                ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => 9,
            },
            // batch5: bitwise ops, Ripemd_160.
            75..=86 => match language {
                ScriptLanguage::PlutusV1 => 11,
                ScriptLanguage::PlutusV2 => 11,
                ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => 10,
            },
            // batch6 (87..=100, and any future addition defaults here too):
            // ExpModInteger, DropList, array ops, value ops.
            _ => match language {
                ScriptLanguage::PlutusV1 => 11,
                ScriptLanguage::PlutusV2 => 11,
                ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => 11,
            },
        };
        major_pv >= earliest_pv
    }

    /// Lowercase identifier used in the Plutus textual syntax and in
    /// error messages. Names mirror Haskell `DefaultFun` show output
    /// (camelCase) since that's the canonical form quoted in
    /// cardano-node error logs and trace output.
    pub fn name(&self) -> &'static str {
        match self {
            BuiltinId::AddInteger => "addInteger",
            BuiltinId::SubtractInteger => "subtractInteger",
            BuiltinId::MultiplyInteger => "multiplyInteger",
            BuiltinId::DivideInteger => "divideInteger",
            BuiltinId::QuotientInteger => "quotientInteger",
            BuiltinId::RemainderInteger => "remainderInteger",
            BuiltinId::ModInteger => "modInteger",
            BuiltinId::EqualsInteger => "equalsInteger",
            BuiltinId::LessThanInteger => "lessThanInteger",
            BuiltinId::LessThanEqualsInteger => "lessThanEqualsInteger",
            BuiltinId::AppendByteString => "appendByteString",
            BuiltinId::ConsByteString => "consByteString",
            BuiltinId::SliceByteString => "sliceByteString",
            BuiltinId::LengthOfByteString => "lengthOfByteString",
            BuiltinId::IndexByteString => "indexByteString",
            BuiltinId::EqualsByteString => "equalsByteString",
            BuiltinId::LessThanByteString => "lessThanByteString",
            BuiltinId::LessThanEqualsByteString => "lessThanEqualsByteString",
            BuiltinId::Sha2_256 => "sha2_256",
            BuiltinId::Sha3_256 => "sha3_256",
            BuiltinId::Blake2b_256 => "blake2b_256",
            BuiltinId::VerifyEd25519Signature => "verifyEd25519Signature",
            BuiltinId::AppendString => "appendString",
            BuiltinId::EqualsString => "equalsString",
            BuiltinId::EncodeUtf8 => "encodeUtf8",
            BuiltinId::DecodeUtf8 => "decodeUtf8",
            BuiltinId::IfThenElse => "ifThenElse",
            BuiltinId::ChooseUnit => "chooseUnit",
            BuiltinId::Trace => "trace",
            BuiltinId::FstPair => "fstPair",
            BuiltinId::SndPair => "sndPair",
            BuiltinId::ChooseList => "chooseList",
            BuiltinId::MkCons => "mkCons",
            BuiltinId::HeadList => "headList",
            BuiltinId::TailList => "tailList",
            BuiltinId::NullList => "nullList",
            BuiltinId::ChooseData => "chooseData",
            BuiltinId::ConstrData => "constrData",
            BuiltinId::MapData => "mapData",
            BuiltinId::ListData => "listData",
            BuiltinId::IData => "iData",
            BuiltinId::BData => "bData",
            BuiltinId::UnConstrData => "unConstrData",
            BuiltinId::UnMapData => "unMapData",
            BuiltinId::UnListData => "unListData",
            BuiltinId::UnIData => "unIData",
            BuiltinId::UnBData => "unBData",
            BuiltinId::EqualsData => "equalsData",
            BuiltinId::MkPairData => "mkPairData",
            BuiltinId::MkNilData => "mkNilData",
            BuiltinId::MkNilPairData => "mkNilPairData",
            BuiltinId::SerialiseData => "serialiseData",
            BuiltinId::VerifyEcdsaSecp256k1Signature => "verifyEcdsaSecp256k1Signature",
            BuiltinId::VerifySchnorrSecp256k1Signature => "verifySchnorrSecp256k1Signature",
            BuiltinId::Bls12_381_G1_Add => "bls12_381_G1_add",
            BuiltinId::Bls12_381_G1_Neg => "bls12_381_G1_neg",
            BuiltinId::Bls12_381_G1_ScalarMul => "bls12_381_G1_scalarMul",
            BuiltinId::Bls12_381_G1_Equal => "bls12_381_G1_equal",
            BuiltinId::Bls12_381_G1_HashToGroup => "bls12_381_G1_hashToGroup",
            BuiltinId::Bls12_381_G1_Compress => "bls12_381_G1_compress",
            BuiltinId::Bls12_381_G1_Uncompress => "bls12_381_G1_uncompress",
            BuiltinId::Bls12_381_G2_Add => "bls12_381_G2_add",
            BuiltinId::Bls12_381_G2_Neg => "bls12_381_G2_neg",
            BuiltinId::Bls12_381_G2_ScalarMul => "bls12_381_G2_scalarMul",
            BuiltinId::Bls12_381_G2_Equal => "bls12_381_G2_equal",
            BuiltinId::Bls12_381_G2_HashToGroup => "bls12_381_G2_hashToGroup",
            BuiltinId::Bls12_381_G2_Compress => "bls12_381_G2_compress",
            BuiltinId::Bls12_381_G2_Uncompress => "bls12_381_G2_uncompress",
            BuiltinId::Bls12_381_MillerLoop => "bls12_381_millerLoop",
            BuiltinId::Bls12_381_MulMlResult => "bls12_381_mulMlResult",
            BuiltinId::Bls12_381_FinalVerify => "bls12_381_finalVerify",
            BuiltinId::Keccak_256 => "keccak_256",
            BuiltinId::Blake2b_224 => "blake2b_224",
            BuiltinId::IntegerToByteString => "integerToByteString",
            BuiltinId::ByteStringToInteger => "byteStringToInteger",
            BuiltinId::AndByteString => "andByteString",
            BuiltinId::OrByteString => "orByteString",
            BuiltinId::XorByteString => "xorByteString",
            BuiltinId::ComplementByteString => "complementByteString",
            BuiltinId::ReadBit => "readBit",
            BuiltinId::WriteBits => "writeBits",
            BuiltinId::ReplicateByte => "replicateByte",
            BuiltinId::ShiftByteString => "shiftByteString",
            BuiltinId::RotateByteString => "rotateByteString",
            BuiltinId::CountSetBits => "countSetBits",
            BuiltinId::FindFirstSetBit => "findFirstSetBit",
            BuiltinId::Ripemd_160 => "ripemd_160",
            BuiltinId::ExpModInteger => "expModInteger",
            BuiltinId::DropList => "dropList",
            BuiltinId::IndexArray => "indexArray",
            BuiltinId::LengthOfArray => "lengthOfArray",
            BuiltinId::ListToArray => "listToArray",
            BuiltinId::InsertCoin => "insertCoin",
            BuiltinId::LookupCoin => "lookupCoin",
            BuiltinId::ScaleValue => "scaleValue",
            BuiltinId::UnValueData => "unValueData",
            BuiltinId::ValueData => "valueData",
            BuiltinId::ValueContains => "valueContains",
            BuiltinId::UnionValue => "unionValue",
            BuiltinId::Bls12_381_G1_MultiScalarMul => "bls12_381_G1_multiScalarMul",
            BuiltinId::Bls12_381_G2_MultiScalarMul => "bls12_381_G2_multiScalarMul",
        }
    }
}

#[cfg(test)]
mod tests {
    //! Regression tests for the placeholder behaviour of `BuiltinId`.
    //! These stubs are scheduled to be replaced when UPLC-4 lands the
    //! builtin dispatch table; until then the tests guard the
    //! placeholder contract so callers see a typed error rather than
    //! a panic from any half-wired API.
    use super::*;
    use crate::UplcError;

    #[test]
    fn from_u8_round_trip_full_table() {
        // Every defined discriminant must round-trip through
        // `from_u8` → `as_u8`. Anything past 87 must error rather
        // than wrap or panic.
        for raw in 0u8..=100 {
            let id = BuiltinId::from_u8(raw).unwrap_or_else(|e| {
                panic!("from_u8({raw}) failed: {e}");
            });
            assert_eq!(id.as_u8(), raw, "as_u8 round-trip for raw={raw}");
        }
        for raw in [101u8, 127] {
            let err = BuiltinId::from_u8(raw).unwrap_err();
            assert!(
                matches!(err, UplcError::FlatDecode(_)),
                "expected FlatDecode for raw={raw}; got {err:?}"
            );
        }
    }

    #[test]
    fn name_table_complete_and_distinct() {
        // Every variant gets a stable Haskell-style name and no two
        // names collide.
        let mut seen = std::collections::HashSet::new();
        for raw in 0u8..=100 {
            let id = BuiltinId::from_u8(raw).expect("from_u8");
            let name = id.name();
            assert!(!name.is_empty(), "empty name for raw={raw}");
            assert!(
                !name.starts_with('<'),
                "placeholder name for raw={raw}: {name:?}"
            );
            assert!(seen.insert(name), "duplicate name {name:?} at raw={raw}");
        }
    }

    #[test]
    fn is_available_in_batch1_base_set_per_language() {
        // batch1 (wire 0-50): V1@5, V2@7, V3@9.
        let id = BuiltinId::AddInteger;
        assert!(!id.is_available_in(ScriptLanguage::PlutusV1, 4));
        assert!(id.is_available_in(ScriptLanguage::PlutusV1, 5));
        assert!(!id.is_available_in(ScriptLanguage::PlutusV2, 6));
        assert!(id.is_available_in(ScriptLanguage::PlutusV2, 7));
        assert!(!id.is_available_in(ScriptLanguage::PlutusV3, 8));
        assert!(id.is_available_in(ScriptLanguage::PlutusV3, 9));
    }

    #[test]
    fn is_available_in_batch2_serialise_data() {
        // batch2 (wire 51): V1@11, V2@7 (bundled with batch1), V3@9.
        let id = BuiltinId::SerialiseData;
        assert!(!id.is_available_in(ScriptLanguage::PlutusV1, 10));
        assert!(id.is_available_in(ScriptLanguage::PlutusV1, 11));
        assert!(!id.is_available_in(ScriptLanguage::PlutusV2, 6));
        assert!(id.is_available_in(ScriptLanguage::PlutusV2, 7));
        assert!(!id.is_available_in(ScriptLanguage::PlutusV3, 8));
        assert!(id.is_available_in(ScriptLanguage::PlutusV3, 9));
    }

    #[test]
    fn is_available_in_batch3_ecdsa_schnorr() {
        // batch3 (wire 52-53): V1@11, V2@8 (valentine intra-Babbage HF), V3@9.
        for id in [
            BuiltinId::VerifyEcdsaSecp256k1Signature,
            BuiltinId::VerifySchnorrSecp256k1Signature,
        ] {
            assert!(!id.is_available_in(ScriptLanguage::PlutusV1, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV1, 11));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV2, 7));
            assert!(id.is_available_in(ScriptLanguage::PlutusV2, 8));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV3, 8));
            assert!(id.is_available_in(ScriptLanguage::PlutusV3, 9));
        }
    }

    #[test]
    fn is_available_in_batch4a_bls_keccak_blake2b224() {
        // batch4a (wire 54-72): V1@11, V2@11, V3@9 — a V1/V2 script referencing
        // BLS12-381 before PV11 must be rejected (this is the #821 headline case).
        for id in [
            BuiltinId::Bls12_381_G1_Add,
            BuiltinId::Bls12_381_G2_HashToGroup,
            BuiltinId::Bls12_381_FinalVerify,
            BuiltinId::Keccak_256,
            BuiltinId::Blake2b_224,
        ] {
            assert!(!id.is_available_in(ScriptLanguage::PlutusV1, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV1, 11));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV2, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV2, 11));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV3, 8));
            assert!(id.is_available_in(ScriptLanguage::PlutusV3, 9));
        }
    }

    #[test]
    fn is_available_in_batch4b_integer_bytestring_conversions() {
        // batch4b (wire 73-74): V1@11, V2@10 (plomin — earlier than the rest of
        // batch4), V3@9.
        for id in [
            BuiltinId::IntegerToByteString,
            BuiltinId::ByteStringToInteger,
        ] {
            assert!(!id.is_available_in(ScriptLanguage::PlutusV1, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV1, 11));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV2, 9));
            assert!(id.is_available_in(ScriptLanguage::PlutusV2, 10));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV3, 8));
            assert!(id.is_available_in(ScriptLanguage::PlutusV3, 9));
        }
    }

    #[test]
    fn is_available_in_batch5_bitwise_and_ripemd160() {
        // batch5 (wire 75-86): V1@11, V2@11, V3@10.
        for id in [BuiltinId::AndByteString, BuiltinId::Ripemd_160] {
            assert!(!id.is_available_in(ScriptLanguage::PlutusV1, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV1, 11));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV2, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV2, 11));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV3, 9));
            assert!(id.is_available_in(ScriptLanguage::PlutusV3, 10));
        }
    }

    #[test]
    fn is_available_in_batch6_expmod_droplist_array_value_ops() {
        // batch6 (wire 87-100): all languages @11 — still-open batch, so the
        // catch-all `_` arm of `is_available_in` covers it.
        for id in [
            BuiltinId::ExpModInteger,
            BuiltinId::DropList,
            BuiltinId::LengthOfArray,
            BuiltinId::UnionValue,
            BuiltinId::ScaleValue,
        ] {
            assert!(!id.is_available_in(ScriptLanguage::PlutusV1, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV1, 11));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV2, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV2, 11));
            assert!(!id.is_available_in(ScriptLanguage::PlutusV3, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV3, 11));
        }
    }

    #[test]
    fn is_available_in_v1_gains_every_later_batch_at_pv11_at_once() {
        // PlutusV1 has exactly two `builtinsIntroducedIn` map entries
        // (alonzoPV, vanRossemPV) — everything from batch2 onward becomes
        // available simultaneously at PV11, not staggered like V2/V3.
        for id in [
            BuiltinId::SerialiseData,
            BuiltinId::VerifyEcdsaSecp256k1Signature,
            BuiltinId::Bls12_381_G1_Add,
            BuiltinId::IntegerToByteString,
            BuiltinId::AndByteString,
            BuiltinId::ExpModInteger,
        ] {
            assert!(!id.is_available_in(ScriptLanguage::PlutusV1, 10));
            assert!(id.is_available_in(ScriptLanguage::PlutusV1, 11));
        }
    }

    /// Issue #1000 (PlutusV4/Dijkstra): `is_available_in(PlutusV4, pv)` must
    /// equal `is_available_in(PlutusV3, pv)` for EVERY builtin at EVERY pv —
    /// oracle-verified that `IntersectMBO/plutus`'s own `PlutusLedgerLanguage`
    /// has no `V4` constructor at all (`plutus#7342`, still open), so V4
    /// cannot have a distinct availability table. This is a property test
    /// over the full wire-ID range + a spread of PVs, not just spot checks —
    /// exactly the kind of "same table, new tag" claim a single spot check
    /// could miss a batch boundary on.
    #[test]
    fn is_available_in_v4_mirrors_v3_exactly_for_every_builtin_and_pv() {
        for raw in 0u8..=100 {
            let id = BuiltinId::from_u8(raw).expect("from_u8");
            for pv in 0u32..=13 {
                assert_eq!(
                    id.is_available_in(ScriptLanguage::PlutusV3, pv),
                    id.is_available_in(ScriptLanguage::PlutusV4, pv),
                    "builtin {:?} (raw={raw}) diverges between V3 and V4 at pv={pv}",
                    id.name()
                );
            }
        }
    }

    #[test]
    fn name_spot_checks_match_haskell() {
        // Hand-picked names from Haskell's `DefaultFun` show output to
        // protect against transcription drift.
        assert_eq!(BuiltinId::AddInteger.name(), "addInteger");
        assert_eq!(BuiltinId::Sha2_256.name(), "sha2_256");
        assert_eq!(
            BuiltinId::VerifyEd25519Signature.name(),
            "verifyEd25519Signature"
        );
        assert_eq!(
            BuiltinId::Bls12_381_FinalVerify.name(),
            "bls12_381_finalVerify"
        );
        assert_eq!(BuiltinId::Keccak_256.name(), "keccak_256");
        assert_eq!(BuiltinId::Ripemd_160.name(), "ripemd_160");
        assert_eq!(BuiltinId::IntegerToByteString.name(), "integerToByteString");
    }

    /// A term is equal to itself built anew, and to no term that differs from
    /// it in one place.
    #[test]
    fn terms_that_differ_in_one_place_are_not_equal() {
        let int = |n: i32| Constant::Integer(n.into());
        let list = |last: i32| Constant::ProtoList {
            elem_type: TypeTag::Integer,
            elements: vec![int(1), int(last)].into(),
        };
        let c = |n: i32| Rc::new(Term::Const(int(n)));
        let constr = |tag, args: Vec<Rc<Term>>| Term::Constr { tag, args };
        let case = |s, branches: Vec<Rc<Term>>| Term::Case {
            scrutinee: c(s),
            branches,
        };
        let all = || {
            vec![
                Term::Error,
                Term::Var(1),
                Term::Var(2),
                Term::Const(int(1)),
                Term::Const(int(2)),
                Term::Const(list(2)),
                Term::Const(list(3)),
                Term::Builtin(BuiltinId::AddInteger),
                Term::Builtin(BuiltinId::HeadList),
                Term::Lam(c(1)),
                Term::Lam(c(2)),
                Term::Delay(c(1)),
                Term::Force(c(1)),
                Term::App(c(1), c(2)),
                Term::App(c(2), c(2)),
                Term::App(c(1), c(1)),
                constr(0, vec![c(1), c(2)]),
                constr(1, vec![c(1), c(2)]),
                constr(0, vec![c(1), c(3)]),
                constr(0, vec![c(1)]),
                case(1, vec![c(1), c(2)]),
                case(2, vec![c(1), c(2)]),
                case(1, vec![c(1), c(3)]),
                case(1, vec![c(1)]),
            ]
        };
        for (i, a) in all().iter().enumerate() {
            for (j, b) in all().iter().enumerate() {
                assert_eq!(a == b, i == j, "{a:?} and {b:?}");
            }
        }
    }

    #[test]
    fn deep_pairs_are_freed_without_recursion() {
        let job = || {
            let pair = |inner| Constant::ProtoPair {
                a_type: TypeTag::Unit,
                b_type: TypeTag::Unit,
                a: ConstBox::new(inner),
                b: ConstBox::new(Constant::Unit),
            };
            drop((0..1_000_000).fold(Constant::Unit, |inner, _| pair(inner)));
        };
        let thread = std::thread::Builder::new().stack_size(2 << 20);
        thread.spawn(job).unwrap().join().unwrap();
    }
}
