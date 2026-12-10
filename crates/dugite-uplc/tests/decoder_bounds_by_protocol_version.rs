//! Which protocol versions bound a script's `constr` field count, and which
//! check a script's scope, in the plutus that cardano-node 11.2.x ships.
//!
//! Every assertion here goes through the two entry points the node uses on
//! on-chain script bytes: [`validate_script_well_formed`] (the ledger's
//! phase-1 `validScript`, which runs plutus' `deserialiseScript`) and
//! [`eval_script_bytes_gated`] (phase 2: decode, availability rules, scope
//! check, CEK).
//!
//! # The reference
//!
//! `IntersectMBO/plutus` @ `1.71.0.0` (the plutus-core that cardano-node
//! 11.2.3 ships; cardano-ledger rev `95b369053fd3`).
//!
//! * `plutus-ledger-api/src/PlutusLedgerApi/Common/Versions.hs` L397-402:
//!
//!   ```haskell
//!   maxBoundsByPV :: MajorProtocolVersion -> MaxBounds
//!   maxBoundsByPV pv =
//!     if pv >= vanRossemPV
//!       then MaxBounds {mbHeader = 32, mbConstr = 1024}
//!       else MaxBounds {mbHeader = maxBound, mbConstr = maxBound}
//!   ```
//!
//!   `SerialisedScript.hs` L201-205 and L227-234 feed those into the flat
//!   decoder (`checkConstr n | n <= maxBoundConstr = Nothing`), so the field
//!   count is bounded from PV11 and from no earlier protocol version. In
//!   plutus `1.72.0.0` the same two numbers are unconditional constants
//!   (`maxHeaderSize`, `maxConstrFields`); that is NOT what cardano-node
//!   11.2.x runs.
//!
//! * `plutus-core/untyped-plutus-core/src/UntypedPlutusCore/Check/Scope.hs`
//!   L28-56: `checkScope` takes no protocol version and no mode. It recurses
//!   through `Var`, `LamAbs`, `Apply`, `Force` and `Delay` and ends in
//!   `_ -> pure ()`, so `Constr` and `Case` are not traversed. `Eval.hs`
//!   L131 calls it with no gate: `through (liftEither . first DeBruijnError
//!   . UPLC.checkScope) appliedT`. In `1.72.0.0` it gains a `ScopeCheckMode`
//!   and traverses `Constr`/`Case` from `dijkstraPV` (12); again not what
//!   11.2.x runs.
//!
//! A divergence in either direction is a consensus split, so these tests pin
//! the 1.71.0.0 behaviour at every protocol version the node can see.

use dugite_uplc::cost_models::CostModels;
use dugite_uplc::eval_redeemer::{
    eval_script_bytes_gated, prepare_script_bytes_gated, validate_script_well_formed,
    ProgramEvalError,
};
use dugite_uplc::machine::ExBudget;
use dugite_uplc::redeemer_resolve::ScriptLanguage;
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

/// No protocol version below 11 bounds the field count: 1025 fields (and far
/// more) are well-formed and evaluate. This is the case a 1.72-style
/// unconditional bound would break on every PV9 and PV10 block that carries
/// such a script.
#[test]
fn constr_field_count_is_unbounded_below_pv11() {
    for n in [1025, 4096] {
        let bytes = constr_with_fields(n);
        for pv in [9, 10] {
            assert!(
                phase_1_accepts(&bytes, pv),
                "{n} fields must be well-formed at PV{pv}"
            );
            phase_2(&bytes, pv)
                .unwrap_or_else(|e| panic!("{n} fields must evaluate at PV{pv}: {e:?}"));
        }
    }
}

/// From PV11 more than 1024 fields is refused, in phase 1 and again in phase
/// 2, at every protocol version at and above 11 (1.71.0.0 has no further
/// change at 12).
#[test]
fn constr_field_count_over_1024_is_refused_from_pv11() {
    let bytes = constr_with_fields(1025);
    for pv in [11, 12] {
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
/// found by `checkScope` in 1.71.0.0, at any protocol version: the script
/// passes the eager scope check (and would fail only if the machine reached
/// the variable). Traversing them is the 1.72 `Full` mode, which plutus
/// applies only from PV12 and which cardano-node 11.2.x does not run.
#[test]
fn scope_check_does_not_traverse_constr_or_case_at_any_pv() {
    let constr = script(Term::Constr {
        tag: 0,
        args: vec![Rc::new(Term::Var(7))],
    });
    let case = script(Term::Case {
        scrutinee: Rc::new(Term::Var(7)),
        branches: vec![Rc::new(Term::Var(8))],
    });
    for pv in [9, 10, 11, 12] {
        for (what, bytes) in [("constr", &constr), ("case", &case)] {
            prepare_script_bytes_gated(bytes, ScriptLanguage::PlutusV3, pv, &v3_models())
                .unwrap_or_else(|e| {
                    panic!(
                        "a free variable under {what} must pass the scope check at PV{pv}: {e:?}"
                    )
                });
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
