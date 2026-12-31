//! The bounds on a script's `constr` field count and constant types, which hold at
//! every protocol version, and which versions check a script's scope.
//!
//! Every assertion here goes through the two entry points the node uses on
//! on-chain script bytes: [`validate_script_well_formed`] (the ledger's
//! phase-1 `validScript`, which runs plutus' `deserialiseScript`) and
//! [`eval_script_bytes_gated`] (phase 2: decode, availability rules, scope
//! check, CEK).
//!
//! # The reference
//!
//! * `constr` field count and constant type size: `IntersectMBO/plutus` @
//!   `1.73.0.0` (cardano-node 12.0.1),
//!   `plutus-ledger-api/src/PlutusLedgerApi/Common/Versions.hs` L390-394:
//!
//!   ```haskell
//!   maxHeaderSize = 32
//!   maxConstrFields = 1024
//!   ```
//!
//!   which `scriptCBORDecoder` (`SerialisedScript.hs`) applies whatever the
//!   protocol version is. Before plutus 1.72 (cardano-node 11.2.x) they began
//!   at version 11. The changelog of 1.72.0.0 says no script ever submitted
//!   on-chain exceeds them, so blocks from before version 11 stay valid.
//!
//! * scope: `plutus-core/untyped-plutus-core/src/UntypedPlutusCore/Check/Scope.hs`
//!   @ `1.73.0.0` (cardano-node 12.0.1). `checkScope` recurses through `Var`,
//!   `LamAbs`, `Apply`, `Force` and `Delay`, and into `Constr` and `Case` only
//!   in the `Full` mode, which `mkTermToEvaluate` picks from `dijkstraPV` (12).

use dugite_uplc::cost_models::CostModels;
use dugite_uplc::eval_redeemer::{
    eval_script_bytes_gated, prepare_script_bytes_gated, validate_script_well_formed,
    ProgramEvalError,
};
use dugite_uplc::machine::ExBudget;
use dugite_uplc::redeemer_resolve::ScriptLanguage;
use dugite_uplc::term::TypeTag;
use dugite_uplc::{Constant, Program, Term, UplcError};
use std::rc::Rc;

/// Plutus Core 1.1.0: the first version that has `constr` and `case`.
fn script(term: Term) -> Vec<u8> {
    Program {
        version: Program::version_triple(1, 1, 0),
        term,
    }
    .to_cbor()
    .expect("encode")
}

fn unit() -> Rc<Term> {
    Rc::new(Term::Const(Constant::Unit))
}

fn constr_with_fields(n: usize) -> Vec<u8> {
    script(Term::Constr {
        tag: 0,
        args: (0..n).map(|_| unit()).collect(),
    })
}

fn v3_models() -> CostModels {
    CostModels {
        plutus_v3: Some(vec![1; 350]),
        ..CostModels::default()
    }
}

fn budget() -> ExBudget {
    ExBudget {
        cpu: 10_000_000_000_000,
        mem: 14_000_000_000,
    }
}

fn phase_1_accepts(bytes: &[u8], pv: u32) -> bool {
    validate_script_well_formed(bytes, ScriptLanguage::PlutusV3, pv).is_ok()
}

fn phase_2(bytes: &[u8], pv: u32) -> Result<(), ProgramEvalError> {
    eval_script_bytes_gated(bytes, ScriptLanguage::PlutusV3, pv, &v3_models(), budget()).map(|_| ())
}

/// More than 1024 fields is refused, in phase 1 and again in phase 2, at every
/// protocol version, also those before 11.
#[test]
fn constr_field_count_over_1024_is_refused_at_every_pv() {
    let bytes = constr_with_fields(1025);
    for pv in [9, 10, 11, 12] {
        assert!(
            !phase_1_accepts(&bytes, pv),
            "1025 fields must be ill-formed at PV{pv}"
        );
        match phase_2(&bytes, pv) {
            Err(ProgramEvalError::Decode(UplcError::FlatDecode(msg))) => {
                assert!(msg.contains("1025"), "names the field count: {msg}")
            }
            other => panic!("PV{pv}: expected a decode refusal, got {other:?}"),
        }
    }
}

/// An empty list whose type has size `2 * levels + 1`: `list^levels integer`.
fn constant_with_type_levels(levels: usize) -> Vec<u8> {
    let mut elem_type = TypeTag::Integer;
    for _ in 1..levels {
        elem_type = TypeTag::List(Rc::new(elem_type));
    }
    Program {
        version: Program::version_triple(1, 0, 0),
        term: Term::Const(Constant::ProtoList {
            elem_type,
            elements: vec![].into(),
        }),
    }
    .to_cbor()
    .expect("encode")
}

/// A constant whose type is larger than 32 is refused at every protocol
/// version of every ledger language. Type sizes are odd, so 31 is the largest
/// accepted and 33 the smallest refused.
#[test]
fn constant_type_size_over_32_is_refused_at_every_pv_of_every_language() {
    let at_the_bound = constant_with_type_levels(15);
    let over = constant_with_type_levels(16);
    for (language, introduced) in [
        (ScriptLanguage::PlutusV1, 5),
        (ScriptLanguage::PlutusV2, 7),
        (ScriptLanguage::PlutusV3, 9),
        (ScriptLanguage::PlutusV4, 12),
    ] {
        for pv in introduced..=12 {
            validate_script_well_formed(&at_the_bound, language, pv)
                .unwrap_or_else(|e| panic!("{language:?} PV{pv}, type size 31: {e:?}"));
            match validate_script_well_formed(&over, language, pv) {
                Err(UplcError::FlatDecode(msg)) => {
                    assert!(msg.contains("33"), "names the type size: {msg}")
                }
                other => panic!("{language:?} PV{pv}, type size 33: got {other:?}"),
            }
        }
    }
    for pv in [9, 10, 11, 12] {
        phase_2(&at_the_bound, pv).unwrap_or_else(|e| panic!("PV{pv} phase 2: {e:?}"));
        assert!(
            matches!(phase_2(&over, pv), Err(ProgramEvalError::Decode(_))),
            "PV{pv}: phase 2 must refuse it at the decode"
        );
    }
}

/// The bound is inclusive: exactly 1024 fields stays valid at every PV.
#[test]
fn constr_field_count_of_exactly_1024_is_accepted_at_every_pv() {
    let bytes = constr_with_fields(1024);
    for pv in [9, 10, 11, 12] {
        assert!(phase_1_accepts(&bytes, pv), "PV{pv} phase 1");
        phase_2(&bytes, pv).unwrap_or_else(|e| panic!("PV{pv} phase 2: {e:?}"));
    }
}

/// A free variable that is reachable only through a `constr` or `case` is NOT
/// found by `checkScope` below protocol version 12: the script passes the eager
/// scope check (and would fail only if the machine reached the variable). From
/// 12 it is found (`plutus_at_protocol_version_12.rs` has the details).
#[test]
fn scope_check_traverses_constr_and_case_only_from_pv12() {
    let constr = script(Term::Constr {
        tag: 0,
        args: vec![Rc::new(Term::Var(7))],
    });
    let case = script(Term::Case {
        scrutinee: Rc::new(Term::Var(7)),
        branches: vec![Rc::new(Term::Var(8))],
    });
    for pv in [9, 10, 11] {
        for (what, bytes) in [("constr", &constr), ("case", &case)] {
            prepare_script_bytes_gated(bytes, ScriptLanguage::PlutusV3, pv, &v3_models())
                .unwrap_or_else(|e| {
                    panic!(
                        "a free variable under {what} must pass the scope check at PV{pv}: {e:?}"
                    )
                });
        }
    }
    for (bytes, first_free) in [(&constr, 7), (&case, 7)] {
        match prepare_script_bytes_gated(bytes, ScriptLanguage::PlutusV3, 12, &v3_models()) {
            Err(ProgramEvalError::Scope(UplcError::FreeVariable(v))) => assert_eq!(v, first_free),
            other => panic!("PV12: expected a scope failure, got {other:?}"),
        }
    }
}

/// The spine `checkScope` does traverse (`Var`, `LamAbs`, `Apply`, `Force`,
/// `Delay`) is checked at every protocol version: a free variable under an
/// unforced `delay` is a script failure even though the machine never forces
/// it.
#[test]
fn scope_check_traverses_the_spine_at_every_pv() {
    // (lam x. 1) (delay (var 3)): the delayed term has no binder for index 3.
    let bytes = script(Term::App(
        Rc::new(Term::Lam(unit())),
        Rc::new(Term::Delay(Rc::new(Term::Var(3)))),
    ));
    for pv in [9, 10, 11, 12] {
        match prepare_script_bytes_gated(&bytes, ScriptLanguage::PlutusV3, pv, &v3_models()) {
            Err(ProgramEvalError::Scope(UplcError::FreeVariable(3))) => {}
            other => panic!("PV{pv}: expected a scope failure, got {other:?}"),
        }
    }
}
