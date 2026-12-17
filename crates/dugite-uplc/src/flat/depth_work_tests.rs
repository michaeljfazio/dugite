//! The flat decoder's work is linear in the depth of a constant.
//!
//! Below protocol version 11 a constant's type and value can nest as deep as a
//! transaction allows (see `tests/deep_constant_resource_safety.rs`). Decoding one must cost
//! a fixed amount per level. The work is counted, not timed: the decoder's steps (bits
//! read, value nodes, list elements, type atoms, type-walk nodes; see [`super::work`]) and
//! its allocation calls, on the decoding thread. Neither varies with host load.
//!
//! Linear work grows by the same amount for every added level, so the growth from `2d` to
//! `4d` levels is twice the growth from `d` to `2d`. Work that re-walks the depth at every
//! level grows quadratically, and the second step adds about three times as much as the
//! first.

use std::rc::Rc;

use super::work::counts;
use crate::term::{ConstList, TypeTag};
use crate::{Constant, Program, Term};

/// Deepest constant when the value nests as deep as its type: mainnet
/// `maxBlockBodySize` (90,112 bytes) at 12 bits per level, less 1,024 bits of overhead.
const MAX_VALUE_DEPTH: usize = (90_112 * 8 - 1024) / 12;

/// The smallest stack a thread that runs script work gets in the node (2 MiB).
const NODE_STACK: usize = 2 * 1024 * 1024;

/// How far the growth from `2d` to `4d` levels may stray from twice the growth from `d` to
/// `2d`, in percent of the latter. Measured: 1% (rounded up from 8 steps in 239,956) for
/// steps, 0% for allocations. A per-level re-walk of the type makes it 200%, with or
/// without allocating.
const MAX_SECOND_DIFFERENCE_PERCENT: u64 = 10;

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

/// Steps and allocation calls of one decode of a `depth`-deep constant, on the node stack.
fn decode_work(depth: usize) -> (u64, u64) {
    // The fixture is built on a huge stack; it is not what is under test.
    let bytes = run_on_stack(1 << 30, move || {
        Program {
            version: Program::version_triple(1, 0, 0),
            term: Term::Const(deep_value_constant(depth)),
        }
        .to_cbor()
        .expect("encode")
    });
    run_on_stack(NODE_STACK, move || {
        let (s0, a0) = counts();
        let program = Program::from_cbor(&bytes).expect("decode");
        let (s1, a1) = counts();
        drop(program);
        (s1 - s0, a1 - a0)
    })
}

/// How far `x4 - x2` is from `2 * (x2 - x1)`, in percent of `x2 - x1`.
fn second_difference_percent(x1: u64, x2: u64, x4: u64) -> u64 {
    let first = x2 - x1;
    let second = x4 - x2;
    (second.abs_diff(2 * first) * 100).div_ceil(first)
}

#[test]
fn decode_work_is_linear_in_the_depth() {
    let d = MAX_VALUE_DEPTH / 4;
    let (s1, a1) = decode_work(d);
    let (s2, a2) = decode_work(2 * d);
    let (s4, a4) = decode_work(4 * d);
    let steps = second_difference_percent(s1, s2, s4);
    let allocs = second_difference_percent(a1, a2, a4);
    eprintln!(
        "decode work at depth {d}, {}, {}: steps {s1}, {s2}, {s4} ({steps}%); \
         allocations {a1}, {a2}, {a4} ({allocs}%)",
        2 * d,
        4 * d
    );
    assert!(
        steps <= MAX_SECOND_DIFFERENCE_PERCENT,
        "decode steps {s1}, {s2}, {s4} at depth {d}, 2x, 4x: not linear ({steps}%)"
    );
    assert!(
        allocs <= MAX_SECOND_DIFFERENCE_PERCENT,
        "decode allocations {a1}, {a2}, {a4} at depth {d}, 2x, 4x: not linear ({allocs}%)"
    );
}
