//! The flat decoder's work is linear in the depth of a constant.
//!
//! For the decoder without the bound on types ([`Program::from_cbor`]) a constant's type and
//! value can nest as deep as a transaction allows (see `tests/deep_constant_resource_safety.rs`). Decoding one must cost
//! a fixed amount per level. The work is counted, not timed, on the decoding thread, so host
//! load does not change it. Two tallies are kept:
//!
//! - steps ([`super::work`]): every bit read (`read_bit`, `read_bits8`, and through them every
//!   natural, integer, filler and type-atom read), every constant value node, every list
//!   element, every type atom parsed, and every node the type walks `uni_size` and
//!   `collect_type_atoms` visit;
//! - allocation calls (`alloc` and `realloc`).
//!
//! Linear work grows by the same amount for every added level, so the growth from `2d` to
//! `4d` levels is twice the growth from `d` to `2d`. Work that re-walks the depth at every
//! level grows quadratically, and the second step adds about three times as much as the
//! first.
//!
//! Type equality has a tally of its own ([`super::work::type_eq_steps`]): the pairs of type
//! nodes `TypeTag::eq` compares. A decode may compare at most
//! [`MAX_TYPE_COMPARISONS_PER_LEVEL`] pairs per level of its constant. Comparing each level's
//! element type with its parent's walks the depth at every level, and its count grows with
//! the square of the depth.
//!
//! What is NOT counted: `Constant` equality, `TypeTag` and `Constant` drop, the
//! `TypeInterner` lookups, `read_bytestring`'s byte copy, and any other walk that neither
//! calls `step`, compares types, nor allocates per node. A quadratic re-walk through one of
//! those that allocates nothing per node passes every tally. It is caught only by the
//! backstop, [`DECODE_CAP`]: a wall-clock hang guard on each decode, far above the healthy
//! time.

use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::work::{counts, type_eq_steps};
use crate::term::{ConstList, TypeTag};
use crate::{Constant, Program, Term};

/// Deepest constant when the value nests as deep as its type: mainnet
/// `maxBlockBodySize` (90,112 bytes) at 12 bits per level, less 1,024 bits of overhead.
const MAX_VALUE_DEPTH: usize = (90_112 * 8 - 1024) / 12;

/// The smallest stack a thread that runs script work gets in the node (2 MiB).
const NODE_STACK: usize = 2 * 1024 * 1024;

/// How far the growth from `2d` to `4d` levels may stray from twice the growth from `d` to
/// `2d`, in percent of the latter. Measured: 1% for steps (8 steps in 239,956, rounded up)
/// and 0-1% for allocations (they vary by one call between runs). A per-level re-walk that
/// goes through a counted path (`uni_size`) reads 200% on steps; one that allocates per node
/// reads 200% on allocations. A re-walk through an uncounted path that allocates nothing
/// per node is left to [`DECODE_CAP`].
const MAX_SECOND_DIFFERENCE_PERCENT: u64 = 10;

/// Pairs of type nodes one decode may compare, per level of its constant. A decoder that
/// checks a level's type against another's does it once, and equal types share their
/// subtrees, so `TypeTag::eq` stops at the first pair. Re-walking the type at every level
/// compares `depth / 2` pairs per level on average: 468 at [`SMALL_DEPTH`], not 4.
const MAX_TYPE_COMPARISONS_PER_LEVEL: u64 = 4;

/// The backstop for work the tallies do not see: each decode (and the drop of what it built)
/// must finish within this, on the node stack. A single cap, not a ratio. Measured for the
/// deepest decode (59,988 levels, debug build): 0.2-0.3 s idle, at most 1.51 s under 36
/// CPU burners (load 80-230), so the cap is over 10 times that. Comparing each level's
/// element type with its parent's (an uncounted `TypeTag::eq` walk, nothing allocated per
/// node) takes 20 s there idle.
const DECODE_CAP: Duration = Duration::from_secs(16);

/// The depth the counted check runs at first. A quadratic re-walk finishes here in a few
/// seconds, so the tallies, not [`DECODE_CAP`], are what fail it.
const SMALL_DEPTH: usize = MAX_VALUE_DEPTH / 64;

fn run_on_stack<R: Send + 'static>(stack: usize, f: impl FnOnce() -> R + Send + 'static) -> R {
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("the thread must not overflow its stack or panic")
}

/// `[[[...[]...]]]` of type `list^depth integer`.
fn deep_value_constant(depth: usize) -> Constant {
    let mut cur = Constant::ProtoList {
        elem_type: TypeTag::Integer,
        elements: ConstList::default(),
    };
    let mut cur_ty = Rc::new(TypeTag::List(Rc::new(TypeTag::Integer)));
    for _ in 1..depth {
        cur = Constant::ProtoList {
            elem_type: (*cur_ty).clone(),
            elements: vec![cur].into(),
        };
        cur_ty = Rc::new(TypeTag::List(cur_ty));
    }
    cur
}

/// Steps, allocation calls and compared pairs of type nodes of one decode of a `depth`-deep
/// constant, on the node stack, and the wall-clock time of the decode and the drop of the
/// result. Panics if that does not finish within [`DECODE_CAP`].
fn decode_work(depth: usize) -> (u64, u64, u64, Duration) {
    // The fixture is built on a huge stack; it is not what is under test.
    let bytes = run_on_stack(1 << 30, move || {
        Program {
            version: Program::version_triple(1, 0, 0),
            term: Term::Const(deep_value_constant(depth)),
        }
        .to_cbor()
        .expect("encode")
    });
    let (done, finished) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(NODE_STACK)
        .spawn(move || {
            let start = Instant::now();
            let (s0, a0) = counts();
            let e0 = type_eq_steps();
            let program = Program::from_cbor(&bytes).expect("decode");
            let (s1, a1) = counts();
            let e1 = type_eq_steps();
            drop(program);
            let _ = done.send((s1 - s0, a1 - a0, e1 - e0, start.elapsed()));
        })
        .expect("spawn");
    match finished.recv_timeout(DECODE_CAP) {
        Ok(work) => work,
        Err(RecvTimeoutError::Timeout) => panic!(
            "decoding a constant {depth} levels deep did not finish within {DECODE_CAP:?}: \
             work the step and allocation tallies do not count"
        ),
        Err(RecvTimeoutError::Disconnected) => {
            panic!("the decode thread must not overflow its stack or panic")
        }
    }
}

/// How far `x4 - x2` is from `2 * (x2 - x1)`, in percent of `x2 - x1`.
fn second_difference_percent(x1: u64, x2: u64, x4: u64) -> u64 {
    let first = x2 - x1;
    let second = x4 - x2;
    (second.abs_diff(2 * first) * 100).div_ceil(first)
}

/// Decodes at `d`, `2d` and `4d` levels, each within [`DECODE_CAP`], and asserts that the
/// steps and the allocation calls grow linearly, and that no decode compares more than
/// [`MAX_TYPE_COMPARISONS_PER_LEVEL`] pairs of type nodes per level.
fn assert_linear_from(d: usize) {
    let (s1, a1, e1, t1) = decode_work(d);
    let (s2, a2, e2, t2) = decode_work(2 * d);
    let (s4, a4, e4, t4) = decode_work(4 * d);
    let steps = second_difference_percent(s1, s2, s4);
    let allocs = second_difference_percent(a1, a2, a4);
    eprintln!(
        "decode work at depth {d}, {}, {}: steps {s1}, {s2}, {s4} ({steps}%); \
         allocations {a1}, {a2}, {a4} ({allocs}%); type comparisons {e1}, {e2}, {e4}; \
         time {t1:?}, {t2:?}, {t4:?}",
        2 * d,
        4 * d
    );
    for (depth, compared) in [(d, e1), (2 * d, e2), (4 * d, e4)] {
        assert!(
            compared <= MAX_TYPE_COMPARISONS_PER_LEVEL * depth as u64,
            "decoding a constant {depth} levels deep compared {compared} pairs of type nodes: \
             more than {MAX_TYPE_COMPARISONS_PER_LEVEL} per level, the type is walked again \
             at every level"
        );
    }
    assert!(
        steps <= MAX_SECOND_DIFFERENCE_PERCENT,
        "decode steps {s1}, {s2}, {s4} at depth {d}, 2x, 4x: not linear ({steps}%)"
    );
    assert!(
        allocs <= MAX_SECOND_DIFFERENCE_PERCENT,
        "decode allocations {a1}, {a2}, {a4} at depth {d}, 2x, 4x: not linear ({allocs}%)"
    );
}

#[test]
fn decode_work_is_linear_in_the_depth() {
    assert_linear_from(SMALL_DEPTH);
    // Up to the deepest constant a block can carry.
    assert_linear_from(MAX_VALUE_DEPTH / 4);
}

/// `list^depth integer`, as an empty list constant: only its TYPE is deep.
fn deep_type_constant(depth: usize) -> Constant {
    let mut ty = TypeTag::Integer;
    for _ in 1..depth {
        ty = TypeTag::List(Rc::new(ty));
    }
    Constant::ProtoList {
        elem_type: ty,
        elements: ConstList::default(),
    }
}

/// How many pairs of type nodes `TypeTag::eq` compares in `CONSES` matching `mkCons` calls at
/// this type depth. The two heads and the list are three constants of one script, decoded
/// separately and of equal types, as in `tests/deep_constant_resource_safety.rs`; the heads
/// are consed alternately onto the growing list.
fn mkcons_type_comparisons(depth: usize) -> u64 {
    use crate::builtin::denotations::denote;
    use crate::builtin::semantics::SemanticsVariant;
    use crate::machine::value::Value;
    use crate::term::BuiltinId;

    // Encoding and decoding recurse once per level: on a huge stack, as the fixture above.
    run_on_stack(1 << 30, move || {
        let app = |f: Term, x: Term| Term::App(Rc::new(f), Rc::new(x));
        let bytes = Program {
            version: Program::version_triple(1, 0, 0),
            term: app(
                app(
                    Term::Const(deep_type_constant(depth)),
                    Term::Const(deep_type_constant(depth)),
                ),
                Term::Const(Constant::ProtoList {
                    elem_type: deep_type_constant(depth).type_tag(),
                    elements: ConstList::default(),
                }),
            ),
        }
        .to_cbor()
        .expect("encode");
        let program = Program::from_cbor(&bytes).expect("decode");
        let constant = |t: &Term| match t {
            Term::Const(c) => c.clone(),
            other => panic!("a constant was encoded here: {other:?}"),
        };
        let (h1, h2, list) = match &program.term {
            Term::App(f, list) => match &**f {
                Term::App(h1, h2) => (constant(h1), constant(h2), constant(list)),
                other => panic!("an application was encoded here: {other:?}"),
            },
            other => panic!("an application was encoded here: {other:?}"),
        };

        let mut list = Value::Const(list);
        let before = super::work::type_eq_steps();
        for i in 0..MKCONS_CALLS {
            let head = Value::Const(if i % 2 == 0 { h1.clone() } else { h2.clone() });
            list = denote(
                BuiltinId::MkCons,
                vec![head, list],
                None,
                SemanticsVariant::LATEST,
            )
            .expect("the head has the list's element type");
        }
        let compared = super::work::type_eq_steps() - before;
        match &list {
            Value::Const(Constant::ProtoList { elements, .. }) => {
                assert_eq!(elements.len(), MKCONS_CALLS, "every call consed its head");
            }
            other => panic!("mkCons returns a list: {other:?}"),
        }
        compared
    })
}

/// `mkCons` calls per measurement.
const MKCONS_CALLS: usize = 300;

/// `mkCons` checks the head's type against the list's element type on every call. Equal types
/// of one script are pointer-equal below their first node (the decoder hash-conses them), so a
/// matching call compares the same few pairs of nodes whatever the depth, and a script that
/// conses many times does no unbudgeted work per level. A call that walks the types compares
/// one pair per level per call instead: `MKCONS_CALLS * depth` pairs, which grows with the
/// depth.
///
/// Counted, not timed: the tally is `TypeTag::eq`'s own, on this thread. It sees a walk that
/// goes through `TypeTag::eq`, which is how `mkCons` compares. A walk written by hand beside
/// it, calling neither `TypeTag::eq` nor the allocator, is not seen here.
#[test]
fn mkcons_compares_a_matching_type_without_walking_it() {
    let shallow = mkcons_type_comparisons(SMALL_DEPTH);
    let deep = mkcons_type_comparisons(4 * SMALL_DEPTH);
    eprintln!(
        "mkcons_compares_a_matching_type_without_walking_it: {MKCONS_CALLS} calls compare \
         {shallow} pairs of type nodes at depth {SMALL_DEPTH}, {deep} at depth {}",
        4 * SMALL_DEPTH
    );
    assert!(shallow > 0, "the type check must be the counted one");
    assert_eq!(
        shallow, deep,
        "the type check of a matching mkCons must not grow with the type's depth"
    );
    assert!(
        shallow <= 4 * MKCONS_CALLS as u64,
        "{shallow} pairs in {MKCONS_CALLS} calls: more than a few per call"
    );
}
