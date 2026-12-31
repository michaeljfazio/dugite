//! Resource safety of constants as deep as a transaction can carry.
//!
//! Plutus refuses a script with a constant type larger than 32 at every
//! protocol version, so no accepted script holds such a constant. But bytes
//! with one can be sent to a node, and the plain decoder ([`Program::from_cbor`],
//! which has no bound) and the machine take them. dugite must refuse them on
//! the node's paths, and otherwise decode, evaluate, clone, compare, print and
//! drop them, without overflowing a thread's stack and in linear time, on the
//! smallest stack the node runs script work on.
//!
//! The depths come from the largest script a transaction can carry. The block
//! body (mainnet `maxBlockBodySize`, 90,112 bytes) bounds what one block can
//! hold, which is the outer limit used here; a single transaction is further
//! limited by `maxTxSize` (mainnet 16,384 bytes), so a mainnet transaction
//! reaches about 13,000 levels of type and 10,900 of type and value. Each
//! nested level costs, in the flat encoding, 10 bits of type (`Apply`,
//! `ProtoList`, each a 1-bit continuation plus a 4-bit atom) and 2 bits of
//! value (a continuation bit and a terminator bit).

use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use dugite_uplc::builtin::semantics::{CaserBuiltin, SemanticsVariant};
use dugite_uplc::cost_models::CostModels;
use dugite_uplc::eval_redeemer::{eval_script_bytes_gated, validate_script_well_formed};
use dugite_uplc::machine::cost::BudgetTracker;
use dugite_uplc::machine::step::evaluate_with_budget;
use dugite_uplc::machine::ExBudget;
use dugite_uplc::redeemer_resolve::ScriptLanguage;
use dugite_uplc::term::{BuiltinId, ConstList, TypeTag};
use dugite_uplc::{Constant, Program, Term, UplcError};

/// Mainnet `maxBlockBodySize`: the outer bound on any script (a transaction
/// is limited further, by `maxTxSize` of 16,384 bytes).
const MAX_TX_BYTES: usize = 90_112;
const TYPE_BITS_PER_LEVEL: usize = 10;
const TYPE_AND_VALUE_BITS_PER_LEVEL: usize = 12;
/// Room for the script's CBOR/flat header and the rest of the transaction.
const OVERHEAD_BITS: usize = 1024;

/// Deepest constant TYPE (empty value) a transaction can carry.
const MAX_TYPE_DEPTH: usize = (MAX_TX_BYTES * 8 - OVERHEAD_BITS) / TYPE_BITS_PER_LEVEL;
/// Deepest constant when the VALUE nests as deep as its type.
const MAX_VALUE_DEPTH: usize = (MAX_TX_BYTES * 8 - OVERHEAD_BITS) / TYPE_AND_VALUE_BITS_PER_LEVEL;

/// The smallest stack a thread that runs script work gets: a tokio worker and
/// a rayon thread both use the 2 MiB `std::thread` default (the node
/// configures neither). Debug frames are several times larger than release
/// ones, so this is stricter than production.
const NODE_STACK: usize = 2 * 1024 * 1024;

/// The stack the node-path threads in these tests get. `DEEP_CONSTANT_STACK_KB`
/// lowers it, to measure how much stack the work really needs.
fn node_stack() -> usize {
    std::env::var("DEEP_CONSTANT_STACK_KB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map_or(NODE_STACK, |kb| kb * 1024)
}
/// A hang guard on the node-path work of each test below (a single cap, not a
/// ratio), so CPU load on the host cannot fail it.
///
/// The runaway it exists to catch: work that re-walks a deep type or value at
/// every level through a path the decoder's step and allocation tallies do not
/// count (`TypeTag` or `Constant` equality or drop, see
/// `src/flat/depth_work_tests.rs`). Comparing each value level's element type
/// with its parent's takes about 20 s per decode at the deepest value, and this
/// test decodes it three times; comparing each type level with its child does
/// the same to the deepest type. Both fail this guard. Measured, debug build:
/// the deepest value 0.9 s idle and at most 7.4 s under 36 CPU burners (load
/// 46-58), the deepest type 0.4 s and 4.4 s.
///
/// What it does not catch: a per-level re-walk that is quadratic but cheap (one
/// that re-walked the type at every level took 3.6 s at the maximum depth); the
/// decoder's counted work is what bounds that. Unbounded recursion overflows the
/// 2 MiB stack and aborts the test process instead of being slow, so the stack
/// these tests run on, not this guard, is what catches it.
const HANG_GUARD: Duration = Duration::from_secs(30);

fn run_on_stack<R: Send + 'static>(stack: usize, f: impl FnOnce() -> R + Send + 'static) -> R {
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("the thread must not overflow its stack or panic")
}

/// [`run_on_stack`] under [`HANG_GUARD`]: fails the test if `f` does not finish in time.
fn run_on_stack_within<R: Send + 'static>(
    stack: usize,
    what: &str,
    f: impl FnOnce() -> R + Send + 'static,
) -> R {
    let (done, finished) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || {
            let _ = done.send(f());
        })
        .expect("spawn");
    match finished.recv_timeout(HANG_GUARD) {
        Ok(r) => r,
        Err(RecvTimeoutError::Timeout) => {
            panic!("{what}: did not finish within the {HANG_GUARD:?} hang guard")
        }
        Err(RecvTimeoutError::Disconnected) => {
            panic!("{what}: the thread must not overflow its stack or panic")
        }
    }
}

/// `list^depth integer`, with every level shared.
fn deep_type(depth: usize) -> TypeTag {
    let mut t = Rc::new(TypeTag::Integer);
    for _ in 1..depth {
        t = Rc::new(TypeTag::List(t));
    }
    TypeTag::List(t)
}

/// A constant whose type is `list^depth integer` and whose value is empty.
fn deep_type_constant(depth: usize) -> Constant {
    match deep_type(depth) {
        TypeTag::List(ref elem) => Constant::ProtoList {
            elem_type: (**elem).clone(),
            elements: ConstList::default(),
        },
        _ => unreachable!(),
    }
}

/// A constant nested `depth` levels deep in both type and value:
/// `[[[...[]...]]]` of type `list^depth integer`.
fn deep_value_constant(depth: usize) -> Constant {
    let mut cur = Constant::ProtoList {
        elem_type: TypeTag::Integer,
        elements: ConstList::default(),
    };
    // The type of `cur`: `list integer`.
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

/// Build the script bytes on a thread with a huge stack (the test fixture is
/// not what is under test), then drop everything there too.
fn script_bytes(build: impl FnOnce() -> Term + Send + 'static) -> Vec<u8> {
    run_on_stack(1 << 30, move || {
        Program {
            version: Program::version_triple(1, 0, 0),
            term: build(),
        }
        .to_cbor()
        .expect("encode")
    })
}

fn v2_models() -> CostModels {
    CostModels {
        plutus_v2: Some(vec![1; 332]),
        ..CostModels::default()
    }
}

fn big_budget() -> ExBudget {
    ExBudget {
        cpu: 10_000_000_000_000,
        mem: 14_000_000_000,
    }
}

/// Decode with no type bound and run the machine as at PV10. The gated entry
/// points refuse these scripts.
fn run_without_the_bound(bytes: &[u8]) -> Result<(), UplcError> {
    let program = Program::from_cbor(bytes).expect("decode");
    let caser = CaserBuiltin::for_program(10, &program.version);
    let mut tracker = BudgetTracker::new_counting();
    evaluate_with_budget(program.term, &mut tracker, None, SemanticsVariant::B, caser).map(|_| ())
}

/// Everything the node does with a decoded script, in the order it does it:
/// phase-1 well-formedness and phase 2 at PV10 and PV11 (refused: far over the
/// size bound), a plain decode, clone, compare, bounded print, a run of the
/// machine without the bound, and drops, all within [`HANG_GUARD`].
fn exercise_script(bytes: Vec<u8>, what: &'static str) {
    let elapsed = run_on_stack_within(node_stack(), what, move || {
        let start = Instant::now();
        for pv in [10, 11] {
            assert!(
                validate_script_well_formed(&bytes, ScriptLanguage::PlutusV2, pv).is_err(),
                "{what}: phase 1 at PV{pv} must refuse a type this large"
            );
            assert!(
                eval_script_bytes_gated(
                    &bytes,
                    ScriptLanguage::PlutusV2,
                    pv,
                    &v2_models(),
                    big_budget(),
                )
                .is_err(),
                "{what}: phase 2 at PV{pv} must refuse a type this large"
            );
        }
        let program = Program::from_cbor(&bytes).expect("decode");
        let copy = program.clone();
        assert!(
            program.term == copy.term,
            "{what}: a clone equals its source"
        );
        // A second, independent decode shares nothing with the first, so this
        // comparison walks the whole constant and the whole type.
        let again = Program::from_cbor(&bytes).expect("decode again");
        assert!(program.term == again.term, "{what}: decodes are equal");
        if let Term::Const(c) = &program.term {
            let deep_copy = c.clone();
            assert!(deep_copy == *c);
        }
        drop(again);
        let shown = format!("{:?}", program.term);
        assert!(
            shown.len() < 1_000_000,
            "{what}: Debug must be bounded, got {} bytes",
            shown.len()
        );
        drop(copy);
        drop(program);
        let outcome = run_without_the_bound(&bytes);
        assert!(outcome.is_ok(), "{what}: the machine: {outcome:?}");
        drop(outcome);
        start.elapsed()
    });
    eprintln!("{what}: decode+validate+clone+eq+print+evaluate+drop in {elapsed:?}");
}

#[test]
fn deepest_possible_constant_type_is_safe_on_the_node_stack() {
    let depth = MAX_TYPE_DEPTH;
    assert!(depth > 70_000, "the computed depth is {depth}");
    let bytes = script_bytes(move || Term::Const(deep_type_constant(depth)));
    assert!(
        bytes.len() <= MAX_TX_BYTES,
        "the fixture must fit in a transaction ({} bytes)",
        bytes.len()
    );
    exercise_script(bytes, "deepest type");
}

#[test]
fn deepest_possible_constant_value_is_safe_on_the_node_stack() {
    let depth = MAX_VALUE_DEPTH;
    assert!(depth > 58_000, "the computed depth is {depth}");
    let bytes = script_bytes(move || Term::Const(deep_value_constant(depth)));
    assert!(
        bytes.len() <= MAX_TX_BYTES,
        "the fixture must fit in a transaction ({} bytes)",
        bytes.len()
    );
    exercise_script(bytes, "deepest value");
}

// That decoding is linear in the depth is checked by counting the decoder's work, in
// `src/flat/depth_work_tests.rs` (`decode_work_is_linear_in_the_depth`): the counter is
// compiled into the crate's own unit tests only, which a test in this directory cannot see.

/// `mkCons` compares the head's type with the list's element type on every
/// call. At deep types a mismatch must fail safely with a BOUNDED message (the
/// error is formatted eagerly), and a match must be answered without walking
/// the type, so a script that conses many times is not charged unbudgeted work
/// per call. The two heads are separate constants (decoded separately, equal
/// types), consed alternately onto a list of the same element type.
#[test]
fn mkcons_on_deep_types_is_safe_and_not_charged_per_depth() {
    // Three constants of this depth must fit in one transaction.
    let depth = MAX_TYPE_DEPTH / 4;
    assert!(3 * depth * TYPE_BITS_PER_LEVEL / 8 < MAX_TX_BYTES);

    // `list (list^depth integer)`: the element type of the list.
    let list_of = move || Constant::ProtoList {
        elem_type: deep_type(depth),
        elements: ConstList::default(),
    };
    let lam = |body: Term| Term::Lam(Rc::new(body));
    let app = |f: Term, x: Term| Term::App(Rc::new(f), Rc::new(x));
    let cons = move |head: Term, list: Term| {
        app(
            app(Term::Force(Rc::new(Term::Builtin(BuiltinId::MkCons))), head),
            list,
        )
    };

    // (lam h1 (lam h2 (lam l <300 conses of h1, h2, ... onto l>))) head1 head2 list
    let matching = script_bytes(move || {
        let (h1, h2, l) = (Term::Var(3), Term::Var(2), Term::Var(1));
        let mut body = l;
        for i in 0..300 {
            body = cons(if i % 2 == 0 { h1.clone() } else { h2.clone() }, body);
        }
        app(
            app(
                app(lam(lam(lam(body))), Term::Const(deep_type_constant(depth))),
                Term::Const(deep_type_constant(depth)),
            ),
            Term::Const(list_of()),
        )
    });
    // Under the hang guard. A per-call walk of the type is NOT what it catches:
    // 300 walks of this depth cost well under a second (59 ms in all, measured),
    // and whether a call walks the type is not checked here. A call that stalls
    // is: 200 ms per call fails it. Measured: 34 ms idle, at most 0.35 s under 36
    // CPU burners.
    let started = Instant::now();
    run_on_stack_within(node_stack(), "300 matching mkCons", move || {
        let out = run_without_the_bound(&matching);
        assert!(out.is_ok(), "300 matching conses: {out:?}");
    });
    eprintln!(
        "300 matching mkCons at depth {depth}: {:?}",
        started.elapsed()
    );

    // Mismatch: the head's type differs from the list's element type only at
    // the very bottom (Bool instead of Integer).
    let mismatching = script_bytes(move || {
        let mut ty = Rc::new(TypeTag::Bool);
        for _ in 1..depth {
            ty = Rc::new(TypeTag::List(ty));
        }
        let head = Constant::ProtoList {
            elem_type: (*ty).clone(),
            elements: ConstList::default(),
        };
        cons(Term::Const(head), Term::Const(list_of()))
    });
    run_on_stack(node_stack(), move || {
        let out = run_without_the_bound(&mismatching);
        let err = format!("{:?}", out.expect_err("the types disagree"));
        assert!(
            err.len() < 100_000,
            "the failure message must be bounded, got {} bytes",
            err.len()
        );
    });
}
