//! The heap a decoded program holds, measured by walking it.
//!
//! The script decode cache keeps decoded programs alive for the life of a
//! thread, so it has to know what each one holds. Counting while decoding
//! misses whatever a counter was not added for (a type node, a `data` tree, a
//! vector's spare capacity); this walk instead visits every allocation the
//! program owns, with exhaustive matches, so a new variant does not compile
//! until it is weighed.
//!
//! Sizes are the allocation sizes the global allocator is asked for
//! (`Layout::size()`): an `Rc<T>` is two counts plus `T`, a `Vec<T>` is its
//! capacity times `size_of::<T>()`. An `Rc` reached more than once (types are
//! interned, the value of an all-unit type is shared) counts once.

use std::collections::{BTreeMap, HashSet};
use std::mem::size_of;
use std::rc::Rc;

use crate::data::Data;
use crate::term::{Constant, Term, TypeTag};

/// The heap a decoded program holds, split by what holds it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeWeight {
    /// Everything the constants hold: their elements, types, `data` trees,
    /// integer digits and byte payloads.
    pub constant_bytes: usize,
    /// The term nodes (each an `Rc<Term>`) and the argument vectors of
    /// `constr` and `case`.
    pub term_bytes: usize,
}

impl DecodeWeight {
    /// Constants and terms together.
    pub fn total(&self) -> usize {
        self.constant_bytes.saturating_add(self.term_bytes)
    }
}

/// Heap bytes of the allocation behind an `Rc<T>`: the strong and weak counts
/// and the value.
const fn rc_bytes<T>() -> usize {
    2 * size_of::<usize>() + size_of::<T>()
}

/// Heap bytes of a big integer's digits. num-bigint does not expose the
/// capacity of its digit vector, and the decoder grows it by pushing, so the
/// digit count is rounded up to a power of two (an upper bound for a vector
/// grown by doubling, at most twice the digits).
fn bigint_bytes(n: &num_bigint::BigInt) -> usize {
    let digits = (n.bits() as usize).div_ceil(64);
    if digits == 0 {
        0
    } else {
        digits.next_power_of_two() * size_of::<u64>()
    }
}

/// An upper bound on the heap of a std `BTreeMap<K, V>` holding `len`
/// entries. The map allocates whole nodes: a leaf node is a parent pointer,
/// two `u16`s and room for `CAPACITY = 11` keys and 11 values; an internal
/// node adds 12 child pointers. Every node but the root holds at least
/// `B - 1 = 5` entries, so there are at most `1 + (len - 1) / 5` nodes, and
/// every internal node but the root has at least 6 children. A map of one
/// entry is a whole leaf (464 bytes for `<Vec<u8>, i128>`).
fn btree_bytes<K, V>(len: usize) -> usize {
    const CAPACITY: usize = 11;
    if len == 0 {
        return 0;
    }
    let align = std::mem::align_of::<K>()
        .max(std::mem::align_of::<V>())
        .max(std::mem::align_of::<usize>());
    let keys_end = 2 * size_of::<usize>() + CAPACITY * size_of::<K>();
    let vals_start = keys_end.next_multiple_of(std::mem::align_of::<V>());
    let leaf = (vals_start + CAPACITY * size_of::<V>()).next_multiple_of(align);
    let internal = leaf + (CAPACITY + 1) * size_of::<usize>();
    let nodes = 1 + (len - 1) / 5;
    let internals = if nodes > 1 { 1 + nodes / 6 } else { 0 };
    nodes * leaf + internals * (internal - leaf)
}

/// Heap bytes of an unsigned big integer's digits, as [`bigint_bytes`].
fn biguint_bytes(n: &num_bigint::BigUint) -> usize {
    let digits = (n.bits() as usize).div_ceil(64);
    if digits == 0 {
        0
    } else {
        digits.next_power_of_two() * size_of::<u64>()
    }
}

/// The heap held by a decoded program: [`retained_bytes`] of its term, plus
/// the digits of its version numbers (counted with the terms, at the same
/// capacity bound as [`bigint_bytes`]).
pub fn program_retained_bytes(program: &crate::Program) -> DecodeWeight {
    let mut w = retained_bytes(&program.term);
    let (a, b, c) = &program.version;
    for v in [a, b, c] {
        w.term_bytes += biguint_bytes(v);
    }
    w
}

enum Item<'a> {
    Term(&'a Term),
    Constant(&'a Constant),
    Type(&'a TypeTag),
    Data(&'a Data),
}

/// The heap held by a decoded term: its own `Term` nodes (and the argument
/// vectors of `constr` and `case`) as `term_bytes`, and everything its
/// constants hold (their types, elements, `data` trees, payloads) as
/// `constant_bytes`. The root `Term` itself is not counted; it lives in the
/// `Program`.
pub fn retained_bytes(root: &Term) -> DecodeWeight {
    let mut w = DecodeWeight::default();
    // Addresses of shared `Rc`s already counted. A uniquely held `Rc` cannot
    // be reached twice, so only shared ones go in here.
    let mut seen: HashSet<usize> = HashSet::new();
    let mut first = |ptr: usize, strong: usize| strong == 1 || seen.insert(ptr);
    let mut stack: Vec<Item<'_>> = vec![Item::Term(root)];

    while let Some(item) = stack.pop() {
        match item {
            Item::Term(t) => match t {
                Term::Var(_) | Term::Error | Term::Builtin(_) => {}
                Term::Lam(b) | Term::Delay(b) | Term::Force(b) => {
                    if first(Rc::as_ptr(b) as usize, Rc::strong_count(b)) {
                        w.term_bytes += rc_bytes::<Term>();
                        stack.push(Item::Term(b));
                    }
                }
                Term::App(f, a) => {
                    for b in [f, a] {
                        if first(Rc::as_ptr(b) as usize, Rc::strong_count(b)) {
                            w.term_bytes += rc_bytes::<Term>();
                            stack.push(Item::Term(b));
                        }
                    }
                }
                Term::Const(c) => stack.push(Item::Constant(c)),
                Term::Constr { tag: _, args } => {
                    w.term_bytes += args.capacity() * size_of::<Rc<Term>>();
                    for b in args {
                        if first(Rc::as_ptr(b) as usize, Rc::strong_count(b)) {
                            w.term_bytes += rc_bytes::<Term>();
                            stack.push(Item::Term(b));
                        }
                    }
                }
                Term::Case {
                    scrutinee,
                    branches,
                } => {
                    w.term_bytes += branches.capacity() * size_of::<Rc<Term>>();
                    for b in std::iter::once(scrutinee).chain(branches) {
                        if first(Rc::as_ptr(b) as usize, Rc::strong_count(b)) {
                            w.term_bytes += rc_bytes::<Term>();
                            stack.push(Item::Term(b));
                        }
                    }
                }
            },
            Item::Constant(c) => match c {
                Constant::Unit | Constant::Bool(_) => {}
                Constant::Integer(n) => w.constant_bytes += bigint_bytes(n),
                Constant::ByteString(b) => w.constant_bytes += b.capacity(),
                Constant::String(s) => w.constant_bytes += s.capacity(),
                Constant::ProtoList {
                    elem_type,
                    elements,
                }
                | Constant::Array {
                    elem_type,
                    elements,
                } => {
                    stack.push(Item::Type(elem_type));
                    let rc = elements.as_rc();
                    if first(Rc::as_ptr(rc) as usize, Rc::strong_count(rc)) {
                        w.constant_bytes += rc_bytes::<Vec<Constant>>()
                            + elements.capacity() * size_of::<Constant>();
                        stack.extend(elements.iter().map(Item::Constant));
                    }
                }
                Constant::ProtoPair {
                    a_type,
                    b_type,
                    a,
                    b,
                } => {
                    stack.push(Item::Type(a_type));
                    stack.push(Item::Type(b_type));
                    for side in [a, b] {
                        let rc = side.as_rc();
                        if first(Rc::as_ptr(rc) as usize, Rc::strong_count(rc)) {
                            w.constant_bytes += rc_bytes::<Constant>();
                            stack.push(Item::Constant(rc));
                        }
                    }
                }
                Constant::Data(d) => {
                    if first(Rc::as_ptr(d) as usize, Rc::strong_count(d)) {
                        w.constant_bytes += rc_bytes::<Data>();
                        stack.push(Item::Data(d));
                    }
                }
                Constant::Bls12_381G1Element(_) => w.constant_bytes += 48,
                Constant::Bls12_381G2Element(_) => w.constant_bytes += 96,
                Constant::Bls12_381MlResult(_) => w.constant_bytes += 576,
                Constant::Value(m) => {
                    w.constant_bytes += btree_bytes::<Vec<u8>, BTreeMap<Vec<u8>, i128>>(m.len());
                    for (policy, tokens) in m {
                        w.constant_bytes +=
                            policy.capacity() + btree_bytes::<Vec<u8>, i128>(tokens.len());
                        w.constant_bytes += tokens.keys().map(Vec::capacity).sum::<usize>();
                    }
                }
            },
            Item::Type(t) => match t {
                TypeTag::Integer
                | TypeTag::ByteString
                | TypeTag::String
                | TypeTag::Unit
                | TypeTag::Bool
                | TypeTag::Data
                | TypeTag::Bls12_381G1Element
                | TypeTag::Bls12_381G2Element
                | TypeTag::Bls12_381MlResult
                | TypeTag::Value => {}
                TypeTag::List(x) | TypeTag::Array(x) => {
                    if first(Rc::as_ptr(x) as usize, Rc::strong_count(x)) {
                        w.constant_bytes += rc_bytes::<TypeTag>();
                        stack.push(Item::Type(x));
                    }
                }
                TypeTag::Pair(x, y) => {
                    for s in [x, y] {
                        if first(Rc::as_ptr(s) as usize, Rc::strong_count(s)) {
                            w.constant_bytes += rc_bytes::<TypeTag>();
                            stack.push(Item::Type(s));
                        }
                    }
                }
            },
            Item::Data(d) => match d {
                Data::Constr(tag, fields) => {
                    w.constant_bytes += bigint_bytes(tag) + fields.capacity() * size_of::<Data>();
                    stack.extend(fields.iter().map(Item::Data));
                }
                Data::Map(entries) => {
                    w.constant_bytes += entries.capacity() * size_of::<(Data, Data)>();
                    for (k, v) in entries {
                        stack.push(Item::Data(k));
                        stack.push(Item::Data(v));
                    }
                }
                Data::List(items) => {
                    w.constant_bytes += items.capacity() * size_of::<Data>();
                    stack.extend(items.iter().map(Item::Data));
                }
                Data::I(n) => w.constant_bytes += bigint_bytes(n),
                Data::B(b) => w.constant_bytes += b.capacity(),
            },
        }
    }
    w
}
