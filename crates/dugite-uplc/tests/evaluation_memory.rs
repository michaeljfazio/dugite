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
use dugite_uplc::term::{BuiltinId, TypeTag};
use dugite_uplc::{Constant, Data, Integer, Program, Term, UplcError};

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
            Err(ProgramEvalError::Eval {
                error: UplcError::BudgetExhausted { .. },
                ..
            }) => false,
            Err(other) => panic!("not ended by the budget: {other:?}"),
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
    // A `constr` has at most 1,024 fields; the branches of a `case` have no bound.
    const FIELDS: usize = 1_024;
    let wide = |first: Term, n: usize| {
        let rest = std::iter::repeat_with(|| Rc::new(Term::Error)).take(n - 1);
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
        args: (0..FIELDS).map(|_| Rc::new(unit())).collect(),
    };
    // The branch recurses, so none of the fields is ever applied.
    let wide_value = app(
        lam(forever(case(Term::Var(2), vec![Rc::new(again(1))]))),
        units,
    );
    for (name, term) in [
        (
            "fields of a constr term",
            forever(constr(wide(again(1), FIELDS))),
        ),
        (
            "branches of a case term",
            forever(case(again(1), wide(unit(), 9_000))),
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

fn int(n: i64) -> Constant {
    Constant::Integer(n.into())
}
fn bytes(n: usize) -> Constant {
    Constant::ByteString(vec![0x61; n].into())
}
fn data(d: Data) -> Constant {
    Constant::Data(Rc::new(d))
}
fn list(elem_type: TypeTag, elements: Vec<Constant>) -> Constant {
    Constant::ProtoList {
        elem_type,
        elements: elements.into(),
    }
}
fn data_pair() -> TypeTag {
    TypeTag::Pair(Rc::new(TypeTag::Data), Rc::new(TypeTag::Data))
}
/// Apply a builtin that takes `forces` types.
fn call(id: BuiltinId, forces: usize, args: Vec<Term>) -> Term {
    let f = (0..forces).fold(Term::Builtin(id), |f, _| Term::Force(Rc::new(f)));
    args.into_iter().fold(f, app)
}

/// Everything whose cost does not depend on the size of its argument, over an
/// argument about as large as a script can carry. The result refers to the
/// argument, as in Haskell: whether the script keeps every result or none, it
/// allocates per step and not per byte of the argument.
#[test]
fn what_costs_a_constant_copies_nothing() {
    use BuiltinId::*;
    let x = || Term::Var(1);
    let small = |c: Constant| Term::Const(c);
    let fields = || (0..5_000).map(|_| Data::I(1.into())).collect::<Vec<_>>();
    let entry = || (Data::I(1.into()), Data::I(2.into()));
    let entries = || (0..2_500).map(|_| entry()).collect::<Vec<_>>();
    let ints = || list(TypeTag::Integer, (0..7_000).map(int).collect());
    let datas = || list(TypeTag::Data, fields().into_iter().map(data).collect());
    let pairs = || {
        let pair = |(a, b): (Data, Data)| Constant::ProtoPair {
            a_type: TypeTag::Data,
            b_type: TypeTag::Data,
            a: data(a).into(),
            b: data(b).into(),
        };
        list(data_pair(), entries().into_iter().map(pair).collect())
    };
    let pair_of = |a_type, a: Constant, b_type, b: Constant| Constant::ProtoPair {
        a_type,
        b_type,
        a: a.into(),
        b: b.into(),
    };
    let huge = || Integer::from(num_bigint::BigInt::from(1) << 100_000);
    let array = || Constant::Array {
        elem_type: TypeTag::ByteString,
        elements: std::iter::once(bytes(7_000))
            .chain((0..2_000).map(|_| bytes(1)))
            .collect::<Vec<_>>()
            .into(),
    };
    let text = || Constant::String("a".repeat(14_000).into());
    let value = || {
        let tokens = (0..3_000u32).map(|t| (t.to_be_bytes().to_vec(), 1i128));
        let policies = (0..3_000u32).map(|p| {
            let tokens = std::iter::once((Vec::new(), 1i128)).collect();
            (p.to_be_bytes().to_vec(), tokens)
        });
        let wide = std::iter::once((vec![1], tokens.collect()));
        let map: std::collections::BTreeMap<_, _> = wide.chain(policies).collect();
        Constant::Value(map.into())
    };
    let of = |id, forces, before: Vec<Term>| {
        let args = before.into_iter().chain([Term::Var(1)]).collect();
        call(id, forces, args)
    };
    let case = |branches: Vec<Term>| Term::Case {
        scrutinee: var(1),
        branches: branches.into_iter().map(Rc::new).collect(),
    };
    let choose = |id, forces, others: usize| {
        let args = std::iter::once(Term::Var(1)).chain((0..others).map(|_| unit()));
        call(id, forces, args.collect())
    };
    let cases: Vec<(&str, Constant, Term)> = vec![
        ("lookup bytes", bytes(14_000), x()),
        ("lookup integer", Constant::Integer(huge()), x()),
        ("lookup string", text(), x()),
        ("lookup list", ints(), x()),
        ("lookup data", data(Data::List(fields().into())), x()),
        ("lookup value", value(), x()),
        ("constant term", int(0), small(bytes(14_000))),
        ("headList", datas(), of(HeadList, 1, vec![])),
        ("tailList", ints(), of(TailList, 1, vec![])),
        ("tailList data", datas(), of(TailList, 1, vec![])),
        ("tailList pairs", pairs(), of(TailList, 1, vec![])),
        ("dropList", ints(), of(DropList, 1, vec![small(int(2))])),
        ("mkCons", ints(), of(MkCons, 1, vec![small(int(2))])),
        (
            "mkCons data",
            datas(),
            of(MkCons, 1, vec![small(data(Data::I(1.into())))]),
        ),
        ("chooseList", ints(), choose(ChooseList, 2, 2)),
        ("nullList", ints(), of(NullList, 1, vec![])),
        (
            "case list",
            ints(),
            case(vec![lam(lam(Term::Var(1))), unit()]),
        ),
        (
            "case pair",
            pair_of(
                TypeTag::ByteString,
                bytes(14_000),
                TypeTag::Unit,
                Constant::Unit,
            ),
            case(vec![lam(lam(Term::Var(2)))]),
        ),
        (
            "fstPair",
            pair_of(
                TypeTag::ByteString,
                bytes(14_000),
                TypeTag::Unit,
                Constant::Unit,
            ),
            of(FstPair, 2, vec![]),
        ),
        (
            "sndPair",
            pair_of(
                TypeTag::Unit,
                Constant::Unit,
                TypeTag::List(Rc::new(TypeTag::Integer)),
                ints(),
            ),
            of(SndPair, 2, vec![]),
        ),
        ("listData", datas(), of(ListData, 0, vec![])),
        (
            "constrData",
            datas(),
            of(ConstrData, 0, vec![small(int(0))]),
        ),
        ("mapData", pairs(), of(MapData, 0, vec![])),
        ("bData", bytes(14_000), of(BData, 0, vec![])),
        ("iData", Constant::Integer(huge()), of(IData, 0, vec![])),
        (
            "unListData",
            data(Data::List(fields().into())),
            of(UnListData, 0, vec![]),
        ),
        (
            "unConstrData",
            data(Data::constr(0, fields())),
            of(UnConstrData, 0, vec![]),
        ),
        (
            "unMapData",
            data(Data::Map(entries().into())),
            of(UnMapData, 0, vec![]),
        ),
        (
            "unBData",
            data(Data::B(vec![0; 14_000].into())),
            of(UnBData, 0, vec![]),
        ),
        ("unIData", data(Data::I(huge())), of(UnIData, 0, vec![])),
        (
            "mkPairData",
            data(Data::constr(0, fields())),
            of(MkPairData, 0, vec![Term::Var(1)]),
        ),
        (
            "chooseData",
            data(Data::constr(0, fields())),
            choose(ChooseData, 1, 5),
        ),
        (
            "ifThenElse",
            bytes(14_000),
            call(IfThenElse, 1, vec![small(Constant::Bool(true)), x(), x()]),
        ),
        ("chooseUnit", bytes(14_000), of(ChooseUnit, 1, vec![unit()])),
        ("trace", text(), call(Trace, 1, vec![x(), unit()])),
        (
            "sliceByteString",
            bytes(14_000),
            of(SliceByteString, 0, vec![small(int(1)), small(int(100_000))]),
        ),
        (
            "readBit",
            bytes(14_000),
            call(ReadBit, 0, vec![x(), small(int(1))]),
        ),
        ("lookup array", array(), x()),
        (
            "indexArray",
            array(),
            call(IndexArray, 1, vec![x(), small(int(1))]),
        ),
        ("lengthOfArray", array(), of(LengthOfArray, 1, vec![])),
        (
            "lengthOfByteString",
            bytes(14_000),
            of(LengthOfByteString, 0, vec![]),
        ),
        (
            "indexByteString",
            bytes(14_000),
            call(IndexByteString, 0, vec![x(), small(int(1))]),
        ),
        (
            "insertCoin",
            value(),
            of(
                InsertCoin,
                0,
                vec![small(bytes(1)), small(bytes(1)), small(int(5))],
            ),
        ),
        (
            "insertCoin zero",
            value(),
            of(
                InsertCoin,
                0,
                vec![
                    small(Constant::ByteString(vec![1].into())),
                    small(Constant::ByteString(vec![0; 4].into())),
                    small(int(0)),
                ],
            ),
        ),
        (
            "lookupCoin",
            value(),
            of(LookupCoin, 0, vec![small(bytes(1)), small(bytes(1))]),
        ),
    ];
    let steps = 300_000; // about 20,000 rounds
    for keep in [true, false] {
        for (name, argument, op) in &cases {
            // (\s x -> (\v -> s s x [v]) OP), applied to itself and the argument.
            let round = app(Term::App(var(3), var(3)), Term::Var(2));
            let round = if keep {
                Term::App(Rc::new(round), var(1))
            } else {
                round
            };
            let step = lam(lam(app(lam(round), op.clone())));
            let term = app(
                app(lam(Term::App(var(1), var(1))), step),
                Term::Const(argument.clone()),
            );
            let (ok, bytes) = run(PlutusV3, 11, steps, term);
            assert!(!ok, "{name}: the budget must end it");
            // What decoding the script takes is the constant part.
            assert!(
                bytes < steps as usize * 150 + (8 << 20),
                "{name}, kept: {keep}: {bytes} bytes for {steps} steps"
            );
        }
    }
}

/// Below protocol version 11 dividing a number by a larger one costs PlutusV1
/// a constant, whatever their sizes: the remainder is the dividend itself and
/// not a copy.
#[test]
fn dividing_by_a_larger_number_copies_nothing() {
    use BuiltinId::*;
    let integer = |n: i32, bits: u32| -> Term {
        Term::Const(Constant::Integer(
            (num_bigint::BigInt::from(n) << bits).into(),
        ))
    };
    let steps = 300_000;
    for id in [RemainderInteger, ModInteger, QuotientInteger, DivideInteger] {
        for sign in [1, -1] {
            // `mod` with two signs is a new number, in Haskell too.
            if id == ModInteger && sign < 0 {
                continue;
            }
            for keep in [true, false] {
                let round = app(Term::App(var(3), var(3)), Term::Var(2));
                let round = if keep {
                    Term::App(Rc::new(round), var(1))
                } else {
                    round
                };
                let op = call(id, 0, vec![Term::Var(1), integer(1, 50_100)]);
                let step = lam(lam(app(lam(round), op)));
                let start = app(lam(Term::App(var(1), var(1))), step);
                let (ok, bytes) = run(PlutusV1, 10, steps, app(start, integer(sign, 50_000)));
                assert!(!ok, "{id:?}: the budget must end it");
                assert!(
                    bytes < steps as usize * 150 + (8 << 20),
                    "{id:?} {sign}, kept: {keep}: {bytes} bytes for {steps} steps"
                );
            }
        }
    }
}

/// `Data` that holds the `Data` before twice, 60 times over, is as large as
/// the steps that built it, also where a builtin that costs a constant takes
/// it as an argument; what costs its size ends the script instead of walking
/// it.
#[test]
fn data_doubled_60_times_is_never_unfolded() {
    use BuiltinId::*;
    let d = || Term::Var(1);
    let cons = |x, l| call(MkCons, 1, vec![x, l]);
    let two = || {
        let nil = Term::Const(list(TypeTag::Data, vec![]));
        cons(d(), cons(d(), nil))
    };
    let pair = || {
        let nil = Term::Const(list(data_pair(), vec![]));
        cons(call(MkPairData, 0, vec![d(), d()]), nil)
    };
    let builds = [
        ("listData", call(ListData, 0, vec![two()])),
        (
            "constrData",
            call(ConstrData, 0, vec![Term::Const(int(0)), two()]),
        ),
        ("mapData", call(MapData, 0, vec![pair()])),
    ];
    let uses = [
        ("kept", d(), true),
        ("thrown away", unit(), true),
        ("mkPairData", call(MkPairData, 0, vec![d(), d()]), true),
        ("equalsData", call(EqualsData, 0, vec![d(), d()]), false),
        ("serialiseData", call(SerialiseData, 0, vec![d()]), false),
        ("unValueData", call(UnValueData, 0, vec![d()]), false),
    ];
    for (build, step) in &builds {
        for (name, body, succeeds) in &uses {
            let leaf = Term::Const(data(Data::I(1.into())));
            let doubled = (0..60).fold(leaf, |inner, _| app(lam(step.clone()), inner));
            let term = app(lam(body.clone()), doubled);
            // As V1, whose result may be anything.
            let (ok, bytes) = run(PlutusV1, 11, 1_000_000, term);
            assert_eq!(ok, *succeeds, "{build} {name}");
            assert!(bytes < 1 << 20, "{build} {name}: {bytes} bytes");
        }
    }
}

/// `Data` and constants nested until the budget is spent are freed on a
/// worker's stack.
#[test]
fn deep_data_is_freed_without_recursion() {
    use BuiltinId::*;
    let nil = |t| Term::Const(list(t, vec![]));
    let cons = |x, l| call(MkCons, 1, vec![x, l]);
    let x = || Term::Var(1);
    for (name, step) in [
        (
            "list",
            call(ListData, 0, vec![cons(x(), nil(TypeTag::Data))]),
        ),
        (
            "constr",
            call(
                ConstrData,
                0,
                vec![Term::Const(int(0)), cons(x(), nil(TypeTag::Data))],
            ),
        ),
        (
            "map",
            call(
                MapData,
                0,
                vec![cons(call(MkPairData, 0, vec![x(), x()]), nil(data_pair()))],
            ),
        ),
    ] {
        let again = app(Term::App(var(2), var(2)), step);
        let start = Term::Const(data(Data::I(1.into())));
        let term = app(app(lam(Term::App(var(1), var(1))), lam(lam(again))), start);
        let steps = 2_000_000; // about 100,000 levels
        let (ok, bytes) = run(PlutusV1, 11, steps, term);
        assert!(!ok, "{name}: the budget must end it");
        assert!(bytes < steps as usize * 200, "{name}: {bytes} bytes");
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
