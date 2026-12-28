//! What protocol version 12 (Dijkstra) adds to Plutus for every ledger
//! language, and that it adds nothing before.
//!
//! The reference is `IntersectMBO/plutus` 1.73.0.0, which cardano-node 12.0.1
//! builds with:
//!
//! * `plutus-ledger-api/src/PlutusLedgerApi/Common/Versions.hs`:
//!   `builtinsIntroducedIn` gives `batch7` to every language at `dijkstraPV`,
//!   `plcVersionsIntroducedIn` gives `plcVersion120` to every language there,
//!   and PlutusV4 has nothing before it.
//! * `.../Common/SerialisedScript.hs` (`scriptCBORDecoder`): an unavailable
//!   builtin is a phase-1 decoding error, wherever the script stands.
//! * `.../Common/Eval.hs` (`mkTermToEvaluate`): an unavailable program version
//!   is a phase-2 failure only, and the scope check looks into `constr` and
//!   `case` from `dijkstraPV`.
//! * `.../V1/ParamName.hs`, `V2`, `V3`: the cost parameters of the new
//!   builtins, last in each list.
//!
//! The vectors are plutus's own (`plutus-conformance`), see
//! `scripts/regenerate-conformance-corpus/extract-plutus-batch7-vectors.py`.

use std::path::PathBuf;
use std::rc::Rc;

use dugite_uplc::builtin::cost::{BuiltinCosts, CostPair, CostingFun, InteractionXYP, Linear1};
use dugite_uplc::builtin::semantics::{CaserBuiltin, SemanticsVariant};
use dugite_uplc::cost_apply::{apply_v1, apply_v2, apply_v3, AppliedCosts};
use dugite_uplc::cost_models::CostModels;
use dugite_uplc::eval_redeemer::{
    eval_script_bytes_gated, prepare_script_bytes_gated, validate_script_well_formed,
    ProgramEvalError,
};
use dugite_uplc::machine::cost::{BudgetTracker, MachineCosts};
use dugite_uplc::machine::step::evaluate_with_budget;
use dugite_uplc::machine::value::Value;
use dugite_uplc::machine::ExBudget;
use dugite_uplc::redeemer_resolve::ScriptLanguage::{self, *};
use dugite_uplc::term::{BuiltinId, TypeTag};
use dugite_uplc::{Constant, Program, Term, UplcError};

/// The names and flat tags of `batch7` (`Default/Builtins.hs`, `Flat` instance).
const BATCH_7: [(u8, &str); 5] = [
    (101, "multiIndexArray"),
    (102, "policies"),
    (103, "assetCount"),
    (104, "keepPolicies"),
    (105, "dropPolicies"),
];

const LANGUAGES: [ScriptLanguage; 4] = [PlutusV1, PlutusV2, PlutusV3, PlutusV4];

fn builtin(tag: u8) -> BuiltinId {
    BuiltinId::from_u8(tag).unwrap_or_else(|e| panic!("builtin {tag} must be known: {e}"))
}

fn script(version: (u64, u64, u64), term: Term) -> Vec<u8> {
    Program {
        version: Program::version_triple(version.0, version.1, version.2),
        term,
    }
    .to_cbor()
    .expect("encode")
}

fn unit() -> Rc<Term> {
    Rc::new(Term::Const(Constant::Unit))
}

fn models() -> CostModels {
    CostModels {
        plutus_v1: Some(vec![1; 351]),
        plutus_v2: Some(vec![1; 351]),
        plutus_v3: Some(vec![1; 369]),
        plutus_v4: Some(vec![1; 369]),
    }
}

fn budget() -> ExBudget {
    ExBudget {
        cpu: 10_000_000_000_000,
        mem: 14_000_000_000,
    }
}

#[test]
fn the_five_builtins_have_plutus_names_and_tags() {
    for (tag, name) in BATCH_7 {
        assert_eq!(builtin(tag).name(), name);
        assert_eq!(builtin(tag).as_u8(), tag);
    }
    // 105 is the last one of plutus 1.73.
    for tag in 106..=127 {
        assert!(BuiltinId::from_u8(tag).is_err(), "tag {tag} is unassigned");
    }
}

/// `builtinsIntroducedIn` for batch 7, and for PlutusV4, which has no builtin
/// before `dijkstraPV` and all of them from it.
#[test]
fn batch_7_exists_from_version_12_in_every_language() {
    for (tag, name) in BATCH_7 {
        for language in LANGUAGES {
            for pv in 1..=13 {
                assert_eq!(
                    builtin(tag).is_available_in(language, pv),
                    pv >= 12,
                    "{name} as {language:?} at version {pv}"
                );
            }
        }
    }
    for tag in 0..=105 {
        for pv in 1..=13 {
            assert_eq!(
                builtin(tag).is_available_in(PlutusV4, pv),
                pv >= 12,
                "{} as PlutusV4 at version {pv}",
                builtin(tag).name()
            );
        }
    }
}

/// Phase 1 (`deserialiseScript`): a script that only mentions a new builtin,
/// even where the machine would never reach it, is malformed at 11 and well
/// formed at 12.
#[test]
fn a_script_with_a_new_builtin_is_well_formed_from_version_12() {
    for (tag, name) in BATCH_7 {
        let direct = script((1, 0, 0), Term::Builtin(builtin(tag)));
        let hidden = script(
            (1, 0, 0),
            Term::Delay(Rc::new(Term::Lam(Rc::new(Term::Builtin(builtin(tag)))))),
        );
        for bytes in [&direct, &hidden] {
            for language in [PlutusV1, PlutusV2, PlutusV3] {
                let err = validate_script_well_formed(bytes, language, 11)
                    .expect_err(&format!("{name} as {language:?} at 11"));
                assert!(matches!(err, UplcError::FlatDecode(_)), "{err:?}");
                validate_script_well_formed(bytes, language, 12)
                    .unwrap_or_else(|e| panic!("{name} as {language:?} at 12: {e}"));
            }
            validate_script_well_formed(bytes, PlutusV4, 12)
                .unwrap_or_else(|e| panic!("{name} as PlutusV4 at 12: {e}"));
        }
    }
}

/// `plcVersionsIntroducedIn`: 1.2.0 runs from version 12 in every language.
/// Before that it is a phase-2 failure and still well formed in phase 1.
#[test]
fn program_version_1_2_0_runs_from_version_12_in_every_language() {
    let bytes = script((1, 2, 0), Term::Const(Constant::Unit));
    for language in LANGUAGES {
        validate_script_well_formed(&bytes, language, 12).unwrap();
        eval_script_bytes_gated(&bytes, language, 12, &models(), budget())
            .unwrap_or_else(|e| panic!("1.2.0 as {language:?} at 12: {e:?}"));
    }
    for language in [PlutusV1, PlutusV2, PlutusV3] {
        validate_script_well_formed(&bytes, language, 11).unwrap();
        match eval_script_bytes_gated(&bytes, language, 11, &models(), budget()) {
            Err(ProgramEvalError::Decode(UplcError::FlatDecode(m))) => {
                assert!(m.contains("1.2.0"), "{m}")
            }
            other => panic!("1.2.0 as {language:?} at 11: {other:?}"),
        }
    }
    // Neighbours of 1.2.0 exist nowhere.
    for version in [(1, 0, 1), (1, 1, 1), (1, 2, 1), (1, 3, 0), (2, 0, 0)] {
        let bytes = script(version, Term::Const(Constant::Unit));
        for language in LANGUAGES {
            assert!(
                eval_script_bytes_gated(&bytes, language, 12, &models(), budget()).is_err(),
                "{version:?} as {language:?}"
            );
        }
    }
}

/// `case` on `Data` is what 1.2.0 is for: at version 12 it runs in a 1.2.0
/// program and fails in a 1.1.0 one, in every language.
#[test]
fn case_on_data_runs_in_a_1_2_0_program_at_version_12() {
    let term = || Term::Case {
        scrutinee: Rc::new(Term::Const(Constant::Data(Rc::new(
            dugite_uplc::Data::constr(0, vec![]),
        )))),
        branches: vec![Rc::new(Term::Lam(unit()))],
    };
    for language in LANGUAGES {
        let run = |version| {
            eval_script_bytes_gated(&script(version, term()), language, 12, &models(), budget())
        };
        let out = run((1, 2, 0)).unwrap_or_else(|e| panic!("{language:?}: {e:?}"));
        assert!(matches!(out.value, Value::Const(Constant::Unit)));
        assert!(
            matches!(run((1, 1, 0)), Err(ProgramEvalError::Eval { .. })),
            "{language:?}: a 1.1.0 program has no case on Data"
        );
    }
}

/// `checkScope`: `NoCaseConstr` below `dijkstraPV`, `Full` from it.
#[test]
fn the_scope_check_looks_into_constr_and_case_from_version_12() {
    let constr = |v: u64| Term::Constr {
        tag: 0,
        args: vec![unit(), Rc::new(Term::Var(v))],
    };
    let scrutinee = |v: u64| Term::Case {
        scrutinee: Rc::new(Term::Var(v)),
        branches: vec![unit()],
    };
    let branch = |v: u64| Term::Case {
        scrutinee: unit(),
        branches: vec![unit(), Rc::new(Term::Var(v))],
    };
    let cases: [(&str, &dyn Fn(u64) -> Term); 3] = [
        ("constr argument", &constr),
        ("case scrutinee", &scrutinee),
        ("case branch", &branch),
    ];
    let prepare = |term: Term, pv: u32| {
        prepare_script_bytes_gated(&script((1, 1, 0), term), PlutusV3, pv, &models())
    };
    for (what, term) in cases {
        for pv in [9, 10, 11] {
            prepare(term(7), pv).unwrap_or_else(|e| panic!("{what} at {pv}: {e:?}"));
        }
        match prepare(term(7), 12) {
            Err(ProgramEvalError::Scope(UplcError::FreeVariable(7))) => {}
            other => panic!("{what} at 12: {other:?}"),
        }
        // The depth is carried into them: variable 1 is bound under one
        // lambda, variable 2 is not.
        prepare(Term::Lam(Rc::new(term(1))), 12).unwrap_or_else(|e| panic!("{what}, bound: {e:?}"));
        assert!(
            matches!(
                prepare(Term::Lam(Rc::new(term(2))), 12),
                Err(ProgramEvalError::Scope(UplcError::FreeVariable(2)))
            ),
            "{what}, one level out"
        );
    }
}

/// The parameters of the new builtins, by position, in each language. The
/// order is that of `ParamName`, where `assetCount` comes before `policies`.
#[test]
fn the_cost_parameters_of_the_new_builtins_end_each_list() {
    type Apply =
        fn(&[i64], u32) -> Result<AppliedCosts, dugite_uplc::cost_apply::CostModelApplyError>;
    let lists: [(&str, Apply, i64); 3] = [
        ("V1", apply_v1, 332),
        ("V2", apply_v2, 332),
        ("V3", apply_v3, 350),
    ];
    let cost = |a: &AppliedCosts, tag: u8, x: i64, y: i64| {
        let b = a.builtins.cost_for(builtin(tag), x, y, 0);
        (b.cpu, b.mem)
    };
    for (list, apply, first) in lists {
        let p = |k: i64| first + k;
        let params: Vec<i64> = (0..first + 19).collect();
        let a = apply(&params, 12).unwrap();
        // multiIndexArray: cpu c0 + c1*y + c2*y^2, mem intercept + slope*y.
        assert_eq!(
            cost(&a, 101, 1000, 3),
            (p(0) + 3 * p(1) + 9 * p(2), p(3) + 3 * p(4)),
            "{list} multiIndexArray"
        );
        assert_eq!(cost(&a, 103, 9, 9), (p(5), p(6)), "{list} assetCount");
        assert_eq!(
            cost(&a, 102, 3, 1000),
            (p(7) + 3 * p(8), p(9) + 3 * p(10)),
            "{list} policies"
        );
        assert_eq!(
            cost(&a, 104, 3, 5),
            (p(11) + 15 * p(12), p(13) + 15 * p(14)),
            "{list} keepPolicies"
        );
        assert_eq!(
            cost(&a, 105, 3, 5),
            (p(15) + 15 * p(16), p(17) + 15 * p(18)),
            "{list} dropPolicies"
        );

        // A list as long as at version 11 leaves them unaffordable
        // (`tagWithParamNames` fills up with `maxBound`), a longer one is cut.
        let short = apply(&params[..first as usize], 12).unwrap();
        for (tag, name) in BATCH_7 {
            assert_eq!(
                cost(&short, tag, 0, 0),
                (i64::MAX, i64::MAX),
                "{list} {name}"
            );
        }
        let long: Vec<i64> = (0..first + 40).collect();
        let long = apply(&long, 12).unwrap();
        for (tag, name) in BATCH_7 {
            assert_eq!(cost(&long, tag, 2, 2), cost(&a, tag, 2, 2), "{list} {name}");
        }
    }
}

fn vectors() -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/upstream/plutus-batch7-vectors.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("vectors")).expect("json")
}

/// The reference cost model of the new builtins is plutus's `builtinCostModelE`.
#[test]
fn the_reference_costs_of_the_new_builtins_are_plutus_s() {
    let doc = vectors();
    let line = |m: &serde_json::Value, size: i64| {
        let a = &m["arguments"];
        a["intercept"].as_i64().unwrap() + size * a["slope"].as_i64().unwrap()
    };
    for (tag, name) in BATCH_7 {
        let model = &doc["cost_model"][name];
        for (x, y) in [(0i64, 0i64), (1, 1), (3, 5), (200, 7)] {
            let eval = |m: &serde_json::Value| match m["type"].as_str().unwrap() {
                "constant_cost" => m["arguments"].as_i64().unwrap(),
                "linear_in_x" => line(m, x),
                "linear_in_y" => line(m, y),
                "multiplied_sizes" => line(m, x * y),
                "quadratic_in_y" => {
                    let c = |k: &str| m["arguments"][k].as_i64().unwrap();
                    c("c0") + c("c1") * y + c("c2") * y * y
                }
                other => panic!("{name}: {other}"),
            };
            let got = BuiltinCosts::DEFAULT.cost_for(builtin(tag), x, y, 0);
            assert_eq!(
                (got.cpu, got.mem),
                (eval(&model["cpu"]), eval(&model["memory"])),
                "{name} at ({x}, {y})"
            );
        }
    }
}

/// Every conformance vector plutus ships for the new builtins: the result or
/// the failure, and the exact budget.
#[test]
fn plutus_s_conformance_vectors_for_the_new_builtins() {
    let doc = vectors();
    // Two vectors build their value with `unionValue`, whose reference cost is
    // newer than the one dugite's default model holds (that of the pinned
    // 1.71 corpus): run under plutus's own, from the same file.
    let mut builtins = BuiltinCosts::DEFAULT.clone();
    let union = &doc["cost_model"]["unionValue"];
    let c = |k: &str| union["cpu"]["arguments"][k].as_i64().unwrap();
    let m = |k: &str| union["memory"]["arguments"][k].as_i64().unwrap();
    assert_eq!(union["cpu"]["type"], "with_interaction_in_x_and_y");
    assert_eq!(union["memory"]["type"], "added_sizes");
    builtins.set_cost_pair(
        BuiltinId::UnionValue,
        CostPair {
            cpu: CostingFun::WithInteractionXY(InteractionXYP {
                c00: c("c00"),
                c01: c("c01"),
                c10: c("c10"),
                c11: c("c11"),
            }),
            mem: CostingFun::AddedSizes(Linear1 {
                intercept: m("intercept"),
                slope: m("slope"),
            }),
        },
    );
    let costs = AppliedCosts {
        machine: MachineCosts::DEFAULT,
        builtins,
    };
    let (mut results, mut failures) = (0, 0);
    let mut wrong = Vec::new();
    for v in doc["vectors"].as_array().unwrap() {
        let name = v["name"].as_str().unwrap();
        let hex = |k: &str| hex::decode(v[k].as_str().unwrap()).unwrap();
        let expected = hex("expected");
        let budget = v["budget"].as_str().unwrap().trim_end();
        let program = match Program::from_flat(&hex("flat")) {
            Ok(p) => p,
            Err(e) => {
                wrong.push(format!("{name}: does not decode: {e}"));
                continue;
            }
        };
        let mut tracker = BudgetTracker::with_applied(self::budget(), costs.clone());
        let got = evaluate_with_budget(
            program.term,
            &mut tracker,
            None,
            SemanticsVariant::LATEST,
            CaserBuiltin::for_program(12, &program.version),
        );
        if expected == b"evaluation failure" {
            failures += 1;
            assert_eq!(budget, "evaluation failure", "{name}");
            if let Ok(value) = got {
                wrong.push(format!("{name}: must fail, gave {value:?}"));
            }
            continue;
        }
        results += 1;
        let expected = Program::from_flat(&expected).expect(name).term;
        let consumed = tracker.consumed();
        let spent = format!("({{cpu: {}\n| mem: {}}})", consumed.cpu, consumed.mem);
        match got {
            Ok(Value::Const(c)) if Term::Const(c.clone()) == expected => {}
            other => wrong.push(format!("{name}: {other:?}, expected {expected:?}")),
        }
        if spent != budget {
            wrong.push(format!("{name}: budget {spent}, expected {budget}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    assert_eq!(results + failures, 91);
    assert!(results > 0 && failures > 0, "{results} / {failures}");
}

/// A list argument is unlifted by its type (`readKnownConstant` compares the
/// whole type), so an empty list of the wrong element type fails too. No vector
/// covers it.
#[test]
fn an_empty_list_of_the_wrong_type_is_refused() {
    let list = |elem_type: TypeTag| {
        Rc::new(Term::Const(Constant::ProtoList {
            elem_type,
            elements: Vec::new().into(),
        }))
    };
    let array = Rc::new(Term::Const(Constant::Array {
        elem_type: TypeTag::Integer,
        elements: Vec::new().into(),
    }));
    let value = Rc::new(Term::Const(Constant::Value(Default::default())));
    let app = |f: Term, x: &Rc<Term>| Term::App(Rc::new(f), x.clone());
    let run =
        |term| eval_script_bytes_gated(&script((1, 0, 0), term), PlutusV3, 12, &models(), budget());
    let index = |l: TypeTag| {
        let f = Term::Force(Rc::new(Term::Builtin(builtin(101))));
        run(app(app(f, &array), &list(l)))
    };
    index(TypeTag::Integer).expect("no indices");
    assert!(index(TypeTag::ByteString).is_err());
    for tag in [104, 105] {
        let filter = |l: TypeTag| run(app(app(Term::Builtin(builtin(tag)), &list(l)), &value));
        filter(TypeTag::ByteString).expect("no policies");
        assert!(filter(TypeTag::Integer).is_err());
    }
}
