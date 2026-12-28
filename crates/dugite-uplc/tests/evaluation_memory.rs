//! What a script makes the machine allocate is bounded by what it is charged.
//!
//! The machine clones a value on every variable lookup, for a constant charge.
//! The Haskell machine shares it. These tests count allocated bytes (never
//! time), per thread, and run on a stack of 2 MiB, which is what a node's worker
//! threads have: values nest as deep as the budget allows.

#![allow(unsafe_code)] // a counting allocator: measuring heap use needs one

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::rc::Rc;

use dugite_uplc::cost_models::CostModels;
use dugite_uplc::eval_redeemer::{eval_script_bytes_gated, ProgramEvalError};
use dugite_uplc::machine::ExBudget;
use dugite_uplc::redeemer_resolve::ScriptLanguage::{self, PlutusV1, PlutusV3};
use dugite_uplc::term::BuiltinId;
use dugite_uplc::{Constant, Data, Program, Term};

struct Counting;

/// A failure must end before it takes the machine's memory.
const ABORT_AT: usize = 1 << 30;

thread_local! {
    /// Bytes requested on this thread, never decreased.
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCATED.set(ALLOCATED.get() + l.size());
        if ALLOCATED.get() > ABORT_AT {
            return std::ptr::null_mut(); // the process aborts
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Evaluate on a thread with a 2 MiB stack, drop the result there, and
/// return whether the script succeeded and the bytes allocated.
fn run(language: ScriptLanguage, pv: u32, steps: i64, term: Term) -> (bool, usize) {
    let bytes = Program {
        version: Program::version_triple(1, if language == PlutusV3 { 1 } else { 0 }, 0),
        term,
    }
    .to_cbor()
    .expect("encode");
    let job = move || {
        // Every machine step and builtin costs about 1.
        let models = CostModels {
            plutus_v1: Some(vec![1; 332]),
            plutus_v2: None,
            plutus_v3: Some(vec![1; 350]),
            plutus_v4: None,
        };
        let budget = ExBudget {
            cpu: steps,
            mem: steps,
        };
        let before = ALLOCATED.get();
        let ok = match eval_script_bytes_gated(&bytes, language, pv, &models, budget) {
            Ok(outcome) => {
                drop(outcome);
                true
            }
            Err(ProgramEvalError::Eval { .. }) => false,
            Err(other) => panic!("the script did not run: {other:?}"),
        };
        (ok, ALLOCATED.get() - before)
    };
    let thread = std::thread::Builder::new().stack_size(2 << 20);
    thread.spawn(job).expect("spawn").join().expect("no panic")
}

fn var(i: u64) -> Rc<Term> {
    Rc::new(Term::Var(i))
}
fn lam(body: Term) -> Term {
    Term::Lam(Rc::new(body))
}
fn app(f: Term, a: Term) -> Term {
    Term::App(Rc::new(f), Rc::new(a))
}
fn unit() -> Term {
    Term::Const(Constant::Unit)
}

/// Each way to hold the variable `i` in one more value, `n` times over.
fn holders(i: u64, n: usize) -> Vec<(&'static str, ScriptLanguage, u32, Term)> {
    let constr = Term::Constr {
        tag: 0,
        args: vec![var(i); n],
    };
    let choose = Term::Force(Rc::new(Term::Builtin(BuiltinId::ChooseData)));
    let data = Term::Const(Constant::Data(Rc::new(Data::I(1.into()))));
    let partial = (0..n).fold(app(choose, data), |f, _| Term::App(Rc::new(f), var(i)));
    // `[(\a b. BODY) x x]`: what BODY makes captures the value n times.
    let capturing = |body: Term| {
        let binders = (0..n).fold(body, |t, _| lam(t));
        (0..n).fold(binders, |f, _| Term::App(Rc::new(f), var(i)))
    };
    vec![
        ("constr", PlutusV3, 9, constr.clone()),
        ("constr", PlutusV3, 11, constr),
        ("partial builtin", PlutusV1, 5, partial.clone()),
        ("partial builtin", PlutusV3, 11, partial),
        ("closure", PlutusV1, 5, capturing(lam(unit()))),
        (
            "delay",
            PlutusV1,
            5,
            capturing(Term::Delay(Rc::new(unit()))),
        ),
    ]
}

/// 60 levels, each holding the one before in two places (2^60 nodes if the
/// sharing were unfolded), as the result of the script and thrown away.
#[test]
fn a_value_doubled_60_times_costs_60_values() {
    let count = holders(1, 2).len();
    for k in 0..count {
        for keep in [true, false] {
            let (name, language, pv, _) = holders(1, 2).swap_remove(k);
            let doubled = (0..60).fold(unit(), |inner, _| {
                app(lam(holders(1, 2).swap_remove(k).3), inner)
            });
            let term = if keep {
                doubled
            } else {
                app(lam(unit()), doubled)
            };
            let (ok, bytes) = run(language, pv, 1_000_000, term);
            assert!(ok, "{name} {pv}");
            assert!(bytes < 1 << 20, "{name} {pv}: {bytes} bytes");
        }
    }
}

/// `(\s -> s s) (\s x -> s s HOLD(x)) ()`: nests until the budget is spent.
/// What it allocates grows with the steps, not with their square, and the
/// value is freed without recursion.
#[test]
fn a_value_nested_until_the_budget_ends_allocates_per_step() {
    for (name, language, pv, hold) in holders(1, 1) {
        let twice = || Term::App(var(2), var(2));
        let step = lam(lam(app(twice(), hold)));
        let term = app(app(lam(Term::App(var(1), var(1))), step), unit());
        let steps = 1_000_000; // about 100,000 levels
        let (ok, bytes) = run(language, pv, steps, term);
        assert!(!ok, "{name} {pv}: the budget must end it");
        assert!(
            bytes < steps as usize * 200,
            "{name} {pv}: {bytes} bytes for {steps} steps"
        );
    }
}

/// A recursion that does not return keeps a frame per level. What a frame
/// holds of a term or value as wide as the script is a reference to it.
#[test]
fn a_frame_does_not_copy_what_it_waits_on() {
    let wide = |first: Term| {
        let rest = std::iter::repeat_with(|| Rc::new(Term::Error)).take(9_000);
        std::iter::once(Rc::new(first))
            .chain(rest)
            .collect::<Vec<_>>()
    };
    let again = |s: u64| Term::App(var(s), var(s));
    let forever = |step: Term| app(lam(again(1)), lam(step));
    let constr = |args| Term::Constr { tag: 0, args };
    let case = |scrutinee: Term, branches| Term::Case {
        scrutinee: Rc::new(scrutinee),
        branches,
    };
    let units = Term::Constr {
        tag: 0,
        args: (0..9_000).map(|_| Rc::new(unit())).collect(),
    };
    // The branch recurses, so none of the 9,000 fields is ever applied.
    let wide_value = app(
        lam(forever(case(Term::Var(2), vec![Rc::new(again(1))]))),
        units,
    );
    for (name, term) in [
        ("fields of a constr term", forever(constr(wide(again(1))))),
        (
            "branches of a case term",
            forever(case(again(1), wide(unit()))),
        ),
        ("fields of a constr value", wide_value),
    ] {
        let steps = 200_000; // tens of thousands of levels
        let (ok, bytes) = run(PlutusV3, 9, steps, term);
        assert!(!ok, "{name}: the budget must end it");
        assert!(
            bytes < steps as usize * 200,
            "{name}: {bytes} bytes for {steps} steps"
        );
    }
}

/// A script as deep as a transaction can carry is decoded, run and freed on a
/// worker's stack, also when its last part does not decode.
#[test]
fn a_deep_term_is_decoded_and_freed_without_recursion() {
    for levels in [4_000, 32_000] {
        for (name, close) in [("well formed", 0u8), ("malformed", 1)] {
            let encode = move || {
                let deep = (0..levels).fold(Term::Var(1), |t, i| {
                    if i % 2 == 0 {
                        Term::Delay(Rc::new(t))
                    } else {
                        Term::Force(Rc::new(t))
                    }
                });
                let term = lam(app(lam(unit()), lam(deep)));
                let program = Program {
                    version: Program::version_triple(1, 0, 0),
                    term,
                };
                let bytes = program.to_cbor().expect("encode");
                std::mem::forget(program);
                bytes
            };
            let big = std::thread::Builder::new().stack_size(1 << 30);
            let mut bytes = big.spawn(encode).expect("spawn").join().expect("encode");
            if close == 1 {
                let last = bytes.len() - 1;
                bytes[last] = 0;
            }
            let job = move || {
                let models = CostModels {
                    plutus_v1: Some(vec![1; 332]),
                    ..Default::default()
                };
                let budget = ExBudget {
                    cpu: 10_000,
                    mem: 10_000,
                };
                eval_script_bytes_gated(&bytes, PlutusV1, 5, &models, budget).is_ok()
            };
            let thread = std::thread::Builder::new().stack_size(2 << 20);
            let ok = thread.spawn(job).expect("spawn").join().expect("no panic");
            assert_eq!(ok, close == 0, "{levels} {name}");
        }
    }
}
