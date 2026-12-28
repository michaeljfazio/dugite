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

use std::collections::HashSet;
use std::mem::size_of;
use std::rc::Rc;

use crate::data::Data;
use crate::shared::{ByteString, Integer, List};
use crate::term::{Constant, ListParts, Term, TypeTag};
use crate::value_map::Tokens;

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

/// Heap bytes of a shared integer, if this is the first reference to it.
fn integer_bytes(n: &Integer, first: &mut impl FnMut(usize, usize) -> bool) -> usize {
    let rc = n.as_rc();
    if first(Rc::as_ptr(rc) as usize, Rc::strong_count(rc)) {
        rc_bytes::<num_bigint::BigInt>() + bigint_bytes(n)
    } else {
        0
    }
}

/// Heap bytes of the buffer of a byte string, if this is the first reference
/// to it.
fn byte_string_bytes(b: &ByteString, first: &mut impl FnMut(usize, usize) -> bool) -> usize {
    let rc = b.as_rc();
    if first(Rc::as_ptr(rc) as usize, Rc::strong_count(rc)) {
        rc_bytes::<Vec<u8>>() + rc.capacity()
    } else {
        0
    }
}

/// An upper bound on the heap of an `imbl::OrdMap<K, V>` holding `len`
/// entries: a B-tree of shared nodes. A leaf has room for 16 entries, a branch
/// for 16 keys and 17 children, and either has a header of at most 6 words.
/// Every leaf but a root holds at least 5 entries, and a branch at least 5
/// children.
fn ord_map_bytes<K, V>(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let header = 6 * size_of::<usize>();
    let leaf = header + 16 * size_of::<(K, V)>();
    let branch = header + 16 * size_of::<K>() + 17 * size_of::<usize>();
    let leaves = 1 + (len - 1) / 5;
    let branches = if leaves > 1 { 1 + leaves / 4 } else { 0 };
    leaves * leaf + branches * branch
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
    Datas(&'a List<Data>),
    Pairs(&'a List<(Data, Data)>),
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
                Constant::Integer(n) => {
                    w.constant_bytes += integer_bytes(n, &mut first);
                }
                Constant::ByteString(b) => {
                    w.constant_bytes += byte_string_bytes(b, &mut first);
                }
                Constant::String(s) => {
                    let rc = s.as_rc();
                    if first(Rc::as_ptr(rc) as *const u8 as usize, Rc::strong_count(rc)) {
                        w.constant_bytes += 2 * size_of::<usize>() + s.len();
                    }
                }
                Constant::ProtoList {
                    elem_type,
                    elements,
                }
                | Constant::Array {
                    elem_type,
                    elements,
                } => {
                    stack.push(Item::Type(elem_type));
                    match elements.parts() {
                        ListParts::Constants(l) => {
                            for (ptr, strong, bytes, items) in l.nodes() {
                                if first(ptr, strong) {
                                    w.constant_bytes += bytes;
                                    stack.extend(items.iter().map(Item::Constant));
                                }
                            }
                        }
                        ListParts::Data(l) => stack.push(Item::Datas(l)),
                        ListParts::Pairs(l) => stack.push(Item::Pairs(l)),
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
                // Only a builtin makes one, so no decoded program holds any.
                Constant::Bls12_381G1Element(_) => w.constant_bytes += rc_bytes::<[u8; 48]>(),
                Constant::Bls12_381G2Element(_) => w.constant_bytes += rc_bytes::<[u8; 96]>(),
                Constant::Bls12_381MlResult(_) => w.constant_bytes += rc_bytes::<[u8; 576]>(),
                Constant::Value(m) => {
                    w.constant_bytes += ord_map_bytes::<ByteString, Tokens>(m.len());
                    // The counts of tokens a policy has: at most one each.
                    w.constant_bytes += ord_map_bytes::<usize, usize>(m.len());
                    // The policies with a negative amount.
                    w.constant_bytes += ord_map_bytes::<ByteString, usize>(m.len());
                    for (policy, tokens) in m.iter() {
                        w.constant_bytes += byte_string_bytes(policy, &mut first)
                            + ord_map_bytes::<ByteString, i128>(tokens.len());
                        for token in tokens.keys() {
                            w.constant_bytes += byte_string_bytes(token, &mut first);
                        }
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
            Item::Datas(l) => {
                for (ptr, strong, bytes, items) in l.nodes() {
                    if first(ptr, strong) {
                        w.constant_bytes += bytes;
                        stack.extend(items.iter().map(Item::Data));
                    }
                }
            }
            Item::Pairs(l) => {
                for (ptr, strong, bytes, items) in l.nodes() {
                    if first(ptr, strong) {
                        w.constant_bytes += bytes;
                        stack.extend(
                            items
                                .iter()
                                .flat_map(|(k, v)| [Item::Data(k), Item::Data(v)]),
                        );
                    }
                }
            }
            Item::Data(d) => match d {
                Data::Constr(tag, fields) => {
                    w.constant_bytes += integer_bytes(tag, &mut first);
                    stack.push(Item::Datas(fields));
                }
                Data::Map(entries) => stack.push(Item::Pairs(entries)),
                Data::List(items) => stack.push(Item::Datas(items)),
                Data::I(n) => w.constant_bytes += integer_bytes(n, &mut first),
                Data::B(b) => w.constant_bytes += byte_string_bytes(b, &mut first),
            },
        }
    }
    w
}
