//! CEK step driver — minimal subset of UPLC-3.

use crate::builtin::semantics::{CaserBuiltin, SemanticsVariant};
use crate::machine::context::{Frame, Kont};
use crate::machine::env::Env;
use crate::machine::value::{rc_into_term, Args, Value};
use crate::term::Term;
use crate::UplcError;
use std::rc::Rc;

#[derive(Debug)]
pub enum State {
    Compute { term: Term, env: Env, kont: Kont },
    Return { value: Value, kont: Kont },
    Done(Value),
}

pub fn evaluate(term: Term) -> Result<Value, UplcError> {
    let mut state = State::Compute {
        term,
        env: Env::new(),
        kont: Kont::new(),
    };
    loop {
        // No `(language, pv)` context here (budget-free harness / unit
        // tests), so default to the STRICT / latest semantics variant and
        // the caser cardano-node 11.2.x runs (`caseBuiltinNoData`, PV 11).
        state = step(
            state,
            None,
            None,
            SemanticsVariant::LATEST,
            CaserBuiltin::NoData,
        )?;
        if let State::Done(v) = state {
            return Ok(v);
        }
    }
}

/// Evaluate with explicit budget tracking. Charges the per-term-type
/// CEK machine cost on each `Compute` transition (mirroring the
/// Haskell reference's `enterComputeCek`) and the per-builtin cost at
/// each saturated builtin application; `Return` transitions are
/// otherwise free.  Startup cost is charged once by
/// `BudgetTracker::new`.  On success, `tracker.consumed()` reports the
/// budget actually used.
///
/// `trace_log`, when `Some`, receives every string emitted by the
/// `Trace` builtin during evaluation, in emission order (FIFO). This
/// mirrors the Haskell CEK `emit` mechanism. Pass `None` to discard
/// trace output (e.g. when running the conformance suite without log
/// capture).
///
/// `variant` is the script's [`SemanticsVariant`] — computed once by the
/// caller from `(language, major_pv)` and forwarded to the builtin
/// denotations that change their result across protocol versions
/// (`consByteString`). Callers with no `(language, pv)` context (the UPLC
/// conformance harness, standalone tools) pass [`SemanticsVariant::LATEST`].
///
/// `caser` is what `case` does on a constant scrutinee — Haskell's
/// `MachineParameters` caser, chosen by `defaultCaserBuiltinFor` from the
/// protocol version and the program's declared version; see
/// [`CaserBuiltin::for_program`].
pub fn evaluate_with_budget(
    term: Term,
    tracker: &mut crate::machine::cost::BudgetTracker,
    mut trace_log: Option<&mut Vec<String>>,
    variant: SemanticsVariant,
    caser: CaserBuiltin,
) -> Result<Value, UplcError> {
    let mut state = State::Compute {
        term,
        env: Env::new(),
        kont: Kont::new(),
    };
    loop {
        if let State::Compute { ref term, .. } = state {
            tracker.compute_step(term)?;
        }
        state = step(
            state,
            Some(&mut *tracker),
            trace_log.as_deref_mut(),
            variant,
            caser,
        )?;
        if let State::Done(v) = state {
            tracker.flush()?;
            return Ok(v);
        }
    }
}

fn step(
    state: State,
    tracker: Option<&mut crate::machine::cost::BudgetTracker>,
    trace_log: Option<&mut Vec<String>>,
    variant: SemanticsVariant,
    caser: CaserBuiltin,
) -> Result<State, UplcError> {
    match state {
        State::Compute { term, env, kont } => compute(term, env, kont),
        State::Return { value, kont } => {
            return_compute(value, kont, tracker, trace_log, variant, caser)
        }
        State::Done(_) => Err(UplcError::Internal("step called on Done state".into())),
    }
}

fn compute(term: Term, env: Env, mut kont: Kont) -> Result<State, UplcError> {
    match term {
        Term::Var(i) => {
            let v = env.lookup(i)?.clone();
            Ok(State::Return { value: v, kont })
        }
        Term::Lam(body) => {
            // body is already Rc<Term> (iter5: Term sub-terms are Rc-wrapped).
            // Clone the Rc (O(1) refcount bump) to put the body into the
            // Lambda value; no allocation or copy of the term tree.
            let v = Value::Lambda {
                body: Rc::clone(&body),
                env,
            };
            Ok(State::Return { value: v, kont })
        }
        Term::App(fun, arg) => {
            // fun and arg are Rc<Term>; cloning each is O(1) (refcount bump).
            // Frame::AwaitFunTerm holds Rc<Term>, and compute needs Term.
            // rc_into_term on an Rc<Term> where the Term's sub-terms are ALSO Rc
            // is O(1): the fallback clone copies only the discriminant + inner Rc
            // pointers (no recursive heap allocation).
            kont.push(Frame::AwaitFunTerm {
                argument: Rc::clone(&arg),
                env: env.clone(),
            });
            Ok(State::Compute {
                term: rc_into_term(fun),
                env,
                kont,
            })
        }
        Term::Const(c) => Ok(State::Return {
            value: Value::Const(c),
            kont,
        }),
        Term::Delay(body) => Ok(State::Return {
            // body is already Rc<Term>; clone is O(1).
            value: Value::Delay {
                body: Rc::clone(&body),
                env,
            },
            kont,
        }),
        Term::Force(body) => {
            // rc_into_term: if sole owner (refcount=1), moves term out for free;
            // otherwise clones the Term — but since sub-terms are Rc, the clone
            // is O(1) (only enum discriminant + Rc pointer copies, no recursion).
            kont.push(Frame::Force);
            Ok(State::Compute {
                term: rc_into_term(body),
                env,
                kont,
            })
        }
        Term::Error => Err(UplcError::ScriptError),
        Term::Builtin(id) => {
            // Emit a partially-applied builtin value; the dispatcher
            // accumulates forces / args as subsequent `Force`s and
            // `Apply`s occur, then fires the denotation when the
            // builtin's arity is satisfied. A zero-force / zero-arity
            // builtin would fire immediately, but no such builtin
            // exists on the wire.
            let (required_forces, required_arity) = crate::builtin::arity::arity_of(id);
            let v = Value::Builtin {
                id,
                forces: 0,
                args: Args::default(),
            };
            // Defensive check: a zero-force, zero-arity builtin would
            // be a value already and should fire its denotation here.
            // No such on-chain builtin exists, but we surface the
            // hypothetical via a typed error rather than skipping.
            if required_forces == 0 && required_arity == 0 {
                return Err(UplcError::Internal(format!(
                    "builtin {} has zero forces+arity; no on-chain \
                     denotation should match this shape",
                    id.name()
                )));
            }
            Ok(State::Return { value: v, kont })
        }
        Term::Constr { tag, args } => {
            // No args: short-circuit to a fully-evaluated Constr value.
            if args.is_empty() {
                return Ok(State::Return {
                    value: Value::Constr {
                        tag,
                        args: Args::default(),
                    },
                    kont,
                });
            }
            // Otherwise: push a Constr frame and evaluate the first arg.
            // args is Vec<Rc<Term>>; rev().collect() is O(n) pointer copies.
            let mut pending: Vec<Rc<Term>> = args.into_iter().rev().collect();
            // SAFETY: just confirmed args.is_empty() == false, so pop
            // is Some. Surfaced as Internal for the no-panic invariant.
            let first_rc = pending.pop().ok_or_else(|| {
                UplcError::Internal("Constr args empty after non-empty check".into())
            })?;
            kont.push(Frame::Constr {
                tag,
                pending,
                evaluated: Vec::new(),
                env: env.clone(),
            });
            Ok(State::Compute {
                // rc_into_term: O(1) if sole owner; O(1) clone otherwise
                // (sub-terms are Rc, so clone is shallow).
                term: rc_into_term(first_rc),
                env,
                kont,
            })
        }
        Term::Case {
            scrutinee,
            branches,
        } => {
            // Evaluate the scrutinee; save the branches for the
            // `Cases` frame to dispatch on once the scrutinee value
            // (a `Constr`) lands.
            // branches: Vec<Rc<Term>> — moved into frame for free (Rc pointers).
            kont.push(Frame::Cases {
                branches,
                env: env.clone(),
            });
            Ok(State::Compute {
                // rc_into_term: O(1) if sole owner; O(1) clone otherwise.
                term: rc_into_term(scrutinee),
                env,
                kont,
            })
        }
    }
}

fn return_compute(
    value: Value,
    mut kont: Kont,
    tracker: Option<&mut crate::machine::cost::BudgetTracker>,
    trace_log: Option<&mut Vec<String>>,
    variant: SemanticsVariant,
    caser: CaserBuiltin,
) -> Result<State, UplcError> {
    let frame = match kont.pop() {
        None => return Ok(State::Done(value)),
        Some(f) => f,
    };
    match frame {
        Frame::AwaitFunTerm { argument, env } => {
            kont.push(Frame::AwaitArg {
                function: value,
                env: env.clone(),
            });
            Ok(State::Compute {
                // argument is Rc<Term>; rc_into_term is O(1) since sub-terms
                // are Rc (fallback clone is shallow even if refcount > 1).
                term: rc_into_term(argument),
                env,
                kont,
            })
        }
        Frame::AwaitArg { function, .. } => {
            apply(function, value, kont, tracker, trace_log, variant)
        }
        Frame::Force => force_value(value, kont, tracker, trace_log, variant),
        Frame::ApplyValue { argument } => apply(value, argument, kont, tracker, trace_log, variant),
        Frame::Constr {
            tag,
            mut pending,
            mut evaluated,
            env,
        } => {
            // We just got an evaluated arg. Append it; if more args
            // remain, evaluate the next one; else emit the Constr
            // value.
            evaluated.push(value);
            if let Some(next_rc) = pending.pop() {
                kont.push(Frame::Constr {
                    tag,
                    pending,
                    evaluated,
                    env: env.clone(),
                });
                Ok(State::Compute {
                    // rc_into_term: O(1) since sub-terms are Rc.
                    term: rc_into_term(next_rc),
                    env,
                    kont,
                })
            } else {
                Ok(State::Return {
                    value: Value::Constr {
                        tag,
                        args: evaluated.into(),
                    },
                    kont,
                })
            }
        }
        Frame::Cases { branches, env } => {
            // Plutus 1.1.0 `case` accepts a SOP `Constr` (CIP-0085) or
            // a small set of enumerable `Constant` scrutinees — see
            // the formal spec.  For constants, the scrutinee is
            // re-projected to a `(tag, args)` shape and the matching
            // branch is invoked with `args` applied in order.
            // Plutus 1.1.0 `case`-on-Constant requires the branch
            // count to match the scrutinee's constructor count
            // exactly (or be in-range for Integer).  Mismatched
            // branch counts surface as `ScriptError` per the spec's
            // `MissingCaseBranch` / extra-branch semantics.
            let branch_count = branches.len();
            // For constant scrutinees, `max_branches` caps the
            // branch list length to the number of constructors in
            // the scrutinee's type — extra branches are a script
            // error.  `None` ⇒ no cap (Constr; Integer-indexed).
            let (tag, payload, max_branches): (
                u64,
                Vec<crate::machine::value::Value>,
                Option<usize>,
            ) = match value {
                crate::machine::value::Value::Constr { tag, args } => (tag, args.into_vec(), None),
                crate::machine::value::Value::Const(c) => {
                    // PLC 1.1.0 `case`-on-Constant (the "caser builtin") is
                    // gated behind `vanRossemPV` (PV11): below PV11
                    // Haskell's `unCaserBuiltin` is
                    // `unavailableCaserBuiltin`, so ANY `case` whose
                    // scrutinee reduces to a plain constant fails with
                    // `CekCaseBuiltinError` — before the constant is ever
                    // projected into a (tag, args) shape below (#824,
                    // oracle-confirmed). `case` on a `Value::Constr`
                    // scrutinee (the arm above) is unaffected — it has been
                    // available since PlutusV3's PV9 introduction.
                    if !caser.case_on_constant_available() {
                        return Err(UplcError::ScriptError);
                    }
                    use crate::term::Constant;
                    match c {
                        // Bool: False = 0, True = 1.  Exactly 2 branches.
                        Constant::Bool(false) => (0, Vec::new(), Some(2)),
                        Constant::Bool(true) => (1, Vec::new(), Some(2)),
                        // Unit: single branch.
                        Constant::Unit => (0, Vec::new(), Some(1)),
                        // List: branch 0 = Cons (head, tail), branch 1 = Nil.
                        // Exactly 2 branches.
                        Constant::ProtoList {
                            elem_type,
                            elements,
                        } => {
                            if elements.is_empty() {
                                (1, Vec::new(), Some(2))
                            } else {
                                let mut iter = elements.into_iter();
                                let head = iter.next().ok_or_else(|| {
                                    UplcError::Internal("list empty after non-empty check".into())
                                })?;
                                let tail: Vec<Constant> = iter.collect();
                                (
                                    0,
                                    vec![
                                        crate::machine::value::Value::Const(head),
                                        crate::machine::value::Value::Const(Constant::ProtoList {
                                            elem_type,
                                            elements: tail.into(),
                                        }),
                                    ],
                                    Some(2),
                                )
                            }
                        }
                        // Pair: single branch with `(a, b)` payload.
                        Constant::ProtoPair { a, b, .. } => (
                            0,
                            vec![
                                crate::machine::value::Value::Const(a.into_inner()),
                                crate::machine::value::Value::Const(b.into_inner()),
                            ],
                            Some(1),
                        ),
                        // Integer: scrutinee value indexes into the
                        // branches list (must be in `0..len`).  Out
                        // of range → ScriptError.
                        Constant::Integer(n) => {
                            use num_traits::ToPrimitive;
                            let idx = n
                                .to_u64()
                                .filter(|i| usize::try_from(*i).is_ok_and(|i| i < branch_count))
                                .ok_or(UplcError::ScriptError)?;
                            // No required-count constraint — any
                            // non-empty branch list whose length
                            // covers the index is fine.
                            (idx, Vec::new(), None)
                        }
                        // Data: `caseBuiltinData` (plutus 1.71.0.0,
                        // `plutus-core/src/PlutusCore/Default/Universe.hs`
                        // L1035-1050), only under the full `caseBuiltin`
                        // (PV >= 12 and program version >= 1.2.0):
                        //
                        //   Data.Constr tag fields
                        //     | 0 <= tag && tag < len ->
                        //         headSpine (branches ! tag)
                        //           [someValueOf (DefaultUniList DefaultUniData) fields]
                        //     | otherwise -> HeadError (outOfBoundsErr ..)
                        //   _ -> HeadError "Casing on data only supports Data.Constr values"
                        //
                        // So the selected branch is applied to ONE argument,
                        // the field list as a `list data` constant. Any
                        // number of branches is allowed as long as the tag
                        // indexes one. Under `caseBuiltinNoData` (L1027-1032)
                        // every Data scrutinee is a `HeadError`. All three
                        // errors are `CekCaseBuiltinError`, an evaluation
                        // failure; the step cost of `case` itself was
                        // already charged when the term was entered, and
                        // Haskell charges nothing further for casing.
                        Constant::Data(d) if caser.case_on_data_available() => match &*d {
                            crate::data::Data::Constr(tag, fields) => {
                                use num_traits::ToPrimitive;
                                let idx = tag
                                    .to_u64()
                                    .filter(|i| usize::try_from(*i).is_ok_and(|i| i < branch_count))
                                    .ok_or(UplcError::ScriptError)?;
                                let fields: crate::term::ConstList = fields
                                    .iter()
                                    .map(|f| Constant::Data(Rc::new(f.clone())))
                                    .collect();
                                (
                                    idx,
                                    vec![crate::machine::value::Value::Const(
                                        Constant::ProtoList {
                                            elem_type: crate::term::TypeTag::Data,
                                            elements: fields,
                                        },
                                    )],
                                    None,
                                )
                            }
                            _ => return Err(UplcError::ScriptError),
                        },
                        // Other constants (ByteString, String, BLS, and Data
                        // under `caseBuiltinNoData`): not enumerable, `case` fails. Adversary-
                        // reachable (a gossiped script can freely construct
                        // a `case` whose scrutinee reduces to one of
                        // these) — a script/machine failure, not a
                        // dugite-uplc bug (#840).
                        other => {
                            return Err(UplcError::MachineError(format!(
                                "case on non-enumerable constant: {:?}",
                                std::mem::discriminant(&other)
                            )));
                        }
                    }
                }
                // Adversary-reachable: the scrutinee can reduce to a
                // Lambda or Delay value, which `case` cannot dispatch on
                // (#840, Haskell `NonConstrScrutinizedMachineError`).
                other => {
                    return Err(UplcError::MachineError(format!(
                        "Case scrutinee must reduce to Constr or enumerable Constant, got {:?}",
                        std::mem::discriminant(&other)
                    )));
                }
            };
            if let Some(max) = max_branches {
                if branch_count > max {
                    return Err(UplcError::ScriptError);
                }
            }
            // Pick the branch term by tag. Mismatched tag = script
            // error (Haskell `MissingCaseBranch`).
            // Clone the selected branch Rc — O(1) refcount bump regardless
            // of the branch term's size (sub-terms are Rc).
            // A term's tag is a Word64: never truncate it on a 32-bit target.
            let branch_rc = usize::try_from(tag)
                .ok()
                .and_then(|i| branches.get(i))
                .ok_or(UplcError::ScriptError)?
                .clone();
            // Apply `branch` to each payload value in order. Push
            // ApplyValue frames in REVERSE so the first arg ends up
            // on top of the stack and is popped (applied) first.
            for arg in payload.into_iter().rev() {
                kont.push(Frame::ApplyValue { argument: arg });
            }
            Ok(State::Compute {
                // rc_into_term: O(1) move if sole owner, O(1) shallow clone otherwise.
                term: rc_into_term(branch_rc),
                env,
                kont,
            })
        }
    }
}

fn apply(
    function: Value,
    argument: Value,
    kont: Kont,
    tracker: Option<&mut crate::machine::cost::BudgetTracker>,
    trace_log: Option<&mut Vec<String>>,
    variant: SemanticsVariant,
) -> Result<State, UplcError> {
    match function {
        Value::Lambda { body, env } => Ok(State::Compute {
            // rc_into_term: moves the body out if uniquely owned (O(1)),
            // otherwise clones once. The env node still holds a reference
            // when this lambda was looked up from the env, so for closures
            // called more than once the clone happens at apply time
            // (bounded: once per apply site) rather than at lookup time
            // (once per call). Net savings: N-1 deep-clone cycles for N
            // calls to the same lambda from the same env.
            term: rc_into_term(body),
            env: env.extend(argument),
            kont,
        }),
        Value::Builtin { id, forces, args } => {
            let v = crate::builtin::dispatch::apply_builtin(
                id, forces, args, argument, tracker, trace_log, variant,
            )?;
            Ok(State::Return { value: v, kont })
        }
        // Adversary-reachable: a gossiped script's applied term can
        // legitimately apply a non-function value (Haskell
        // `NonFunctionalApplicationMachineError`) — a script/machine
        // failure, not a dugite-uplc bug (#840).
        Value::Const(_) | Value::Delay { .. } | Value::Constr { .. } => {
            Err(UplcError::MachineError(format!(
                "applied non-function value: {:?}",
                std::mem::discriminant(&function)
            )))
        }
    }
}

fn force_value(
    value: Value,
    kont: Kont,
    tracker: Option<&mut crate::machine::cost::BudgetTracker>,
    trace_log: Option<&mut Vec<String>>,
    variant: SemanticsVariant,
) -> Result<State, UplcError> {
    match value {
        Value::Delay { body, env } => Ok(State::Compute {
            term: rc_into_term(body),
            env,
            kont,
        }),
        Value::Builtin { id, forces, args } => {
            use crate::builtin::dispatch::{force_builtin, ForceOutcome};
            match force_builtin(id, forces, args, tracker, trace_log, variant)? {
                ForceOutcome::Pending(v) | ForceOutcome::Done(v) => {
                    Ok(State::Return { value: v, kont })
                }
                ForceOutcome::Excess => Err(UplcError::BuiltinTypeError {
                    builtin: id.name(),
                    reason: "excess force on already-saturated builtin".into(),
                }),
            }
        }
        // Adversary-reachable: a gossiped script's applied term can
        // legitimately `force` a non-`Delay` value (Haskell
        // `OpenTermEvaluatedMachineError` family) — a script/machine
        // failure, not a dugite-uplc bug (#840).
        other => Err(UplcError::MachineError(format!(
            "force applied to non-Delay value: {:?}",
            std::mem::discriminant(&other)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Constant;
    use num_bigint::BigInt;

    fn int_term(n: i64) -> Term {
        Term::Const(Constant::Integer(BigInt::from(n)))
    }
    fn int_val(n: i64) -> Value {
        Value::Const(Constant::Integer(BigInt::from(n)))
    }

    #[test]
    fn const_int_evaluates_to_itself() {
        assert_eq!(evaluate(int_term(42)).unwrap(), int_val(42));
    }

    #[test]
    fn const_unit_evaluates_to_unit_value() {
        assert!(evaluate(Term::Const(Constant::Unit)).unwrap().is_unit());
    }

    #[test]
    fn error_term_yields_script_error() {
        assert!(matches!(evaluate(Term::Error), Err(UplcError::ScriptError)));
    }

    #[test]
    fn identity_lambda_applied_returns_arg() {
        // (lam x. x) 7  ⇒  7
        let id_app = Term::App(
            Rc::new(Term::Lam(Rc::new(Term::Var(1)))),
            Rc::new(int_term(7)),
        );
        assert_eq!(evaluate(id_app).unwrap(), int_val(7));
    }

    #[test]
    fn const_function_applied_returns_first() {
        // (lam x. (lam y. x)) 1 2  ⇒  1
        let k = Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Var(2)))));
        let applied = Term::App(
            Rc::new(Term::App(Rc::new(k), Rc::new(int_term(1)))),
            Rc::new(int_term(2)),
        );
        assert_eq!(evaluate(applied).unwrap(), int_val(1));
    }

    #[test]
    fn delay_then_force_recovers_value() {
        // (force (delay 42))  ⇒  42
        let dt = Term::Force(Rc::new(Term::Delay(Rc::new(int_term(42)))));
        assert_eq!(evaluate(dt).unwrap(), int_val(42));
    }

    #[test]
    fn force_of_non_delay_errors() {
        let bad = Term::Force(Rc::new(int_term(42)));
        assert!(matches!(evaluate(bad), Err(UplcError::MachineError(_))));
    }

    #[test]
    fn apply_non_function_errors() {
        let bad = Term::App(Rc::new(int_term(1)), Rc::new(int_term(2)));
        assert!(matches!(evaluate(bad), Err(UplcError::MachineError(_))));
    }

    #[test]
    fn open_term_var_errors() {
        assert!(matches!(
            evaluate(Term::Var(1)),
            Err(UplcError::MachineError(_))
        ));
    }

    // ── Builtin dispatch (UPLC-4 part 2) ───────────────────────────────────

    fn app(f: Term, a: Term) -> Term {
        Term::App(Rc::new(f), Rc::new(a))
    }

    #[test]
    fn add_integer_via_builtin_dispatch() {
        // (addInteger 3 4)  ⇒  7
        let t = app(
            app(
                Term::Builtin(crate::term::BuiltinId::AddInteger),
                int_term(3),
            ),
            int_term(4),
        );
        assert_eq!(evaluate(t).unwrap(), int_val(7));
    }

    #[test]
    fn deep_non_tail_recursion_succeeds_past_former_depth_cap() {
        // Regression test for #817. `addInteger 1 (addInteger 1 (… N
        // deep …))` builds one CEK continuation frame per nesting
        // level: each outer `addInteger`'s second argument must be
        // fully computed (pushing an `AwaitArg` frame) before the
        // outer application can return. This used to trip the
        // since-removed `MAX_KONTINUATION_DEPTH = 4096` cap well
        // below any realistic ExBudget ceiling. The continuation
        // stack (`Kont`) is a heap-allocated `Vec<Frame>` with no
        // depth limit now — matching Haskell's `Context`
        // (`UntypedPlutusCore.Evaluation.Machine.Cek.Internal`)
        // exactly, which bounds growth only by `ExBudget`.
        const DEPTH: i64 = 5000;
        let mut term = int_term(0);
        for _ in 0..DEPTH {
            term = app(
                app(
                    Term::Builtin(crate::term::BuiltinId::AddInteger),
                    int_term(1),
                ),
                term,
            );
        }
        assert_eq!(evaluate(term).unwrap(), int_val(DEPTH));
    }

    #[test]
    fn equals_integer_via_builtin_dispatch() {
        let t = app(
            app(
                Term::Builtin(crate::term::BuiltinId::EqualsInteger),
                int_term(5),
            ),
            int_term(5),
        );
        assert_eq!(evaluate(t).unwrap(), Value::Const(Constant::Bool(true)));
    }

    #[test]
    fn if_then_else_requires_force_first() {
        // IfThenElse needs 1 force. Without forcing first, applying
        // an arg is a BuiltinTypeError.
        let t = app(
            Term::Builtin(crate::term::BuiltinId::IfThenElse),
            Term::Const(Constant::Bool(true)),
        );
        assert!(matches!(
            evaluate(t),
            Err(UplcError::BuiltinTypeError { .. })
        ));
    }

    #[test]
    fn if_then_else_picks_then_branch_after_force() {
        // (force ifThenElse) True 1 2  ⇒  1
        let t = app(
            app(
                app(
                    Term::Force(Rc::new(Term::Builtin(crate::term::BuiltinId::IfThenElse))),
                    Term::Const(Constant::Bool(true)),
                ),
                int_term(1),
            ),
            int_term(2),
        );
        assert_eq!(evaluate(t).unwrap(), int_val(1));
    }

    #[test]
    fn divide_by_zero_yields_builtin_failure() {
        let t = app(
            app(
                Term::Builtin(crate::term::BuiltinId::DivideInteger),
                int_term(7),
            ),
            int_term(0),
        );
        assert!(matches!(evaluate(t), Err(UplcError::BuiltinFailure { .. })));
    }

    // ── Constr / Case (UPLC-3 part 2) ──────────────────────────────────────

    #[test]
    fn constr_zero_args_evaluates_to_constr_value() {
        let t = Term::Constr {
            tag: 0,
            args: vec![],
        };
        let v = evaluate(t).unwrap();
        assert_eq!(
            v,
            Value::Constr {
                tag: 0,
                args: Args::default()
            }
        );
    }

    #[test]
    fn constr_with_args_evaluates_left_to_right() {
        // Constr 3 [1, 2]
        let t = Term::Constr {
            tag: 3,
            args: vec![Rc::new(int_term(1)), Rc::new(int_term(2))],
        };
        let v = evaluate(t).unwrap();
        assert_eq!(
            v,
            Value::Constr {
                tag: 3,
                args: vec![int_val(1), int_val(2)].into()
            }
        );
    }

    #[test]
    fn constr_arg_evaluates_to_lambda() {
        // Constr 0 [(lam x. x)]
        let id = Term::Lam(Rc::new(Term::Var(1)));
        let t = Term::Constr {
            tag: 0,
            args: vec![Rc::new(id.clone())],
        };
        let v = evaluate(t).unwrap();
        match v {
            Value::Constr { tag, args } => {
                assert_eq!(tag, 0);
                assert_eq!(args.len(), 1);
                assert!(matches!(args[0], Value::Lambda { .. }));
            }
            other => panic!("expected Constr, got {other:?}"),
        }
    }

    #[test]
    fn case_picks_branch_by_constr_tag() {
        // (case (Constr 1) [42, 99])  ⇒  99
        let scrutinee = Term::Constr {
            tag: 1,
            args: vec![],
        };
        let case = Term::Case {
            scrutinee: Rc::new(scrutinee),
            branches: vec![Rc::new(int_term(42)), Rc::new(int_term(99))],
        };
        let v = evaluate(case).unwrap();
        assert_eq!(v, int_val(99));
    }

    #[test]
    fn case_applies_branch_to_constr_args() {
        // (case (Constr 0 1 2) [(lam x. lam y. y)])  ⇒  2
        // i.e. the branch is a 2-arg lambda returning the second arg.
        let scrutinee = Term::Constr {
            tag: 0,
            args: vec![Rc::new(int_term(1)), Rc::new(int_term(2))],
        };
        // (lam (lam (var 1)))  — index 1 = innermost (= second arg)
        let branch = Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Var(1)))));
        let case = Term::Case {
            scrutinee: Rc::new(scrutinee),
            branches: vec![Rc::new(branch)],
        };
        let v = evaluate(case).unwrap();
        assert_eq!(v, int_val(2));
    }

    #[test]
    fn case_first_arg_then_second_applied_in_order() {
        // (case (Constr 0 10 20) [(lam (lam (var 2)))])  ⇒  10
        // The branch returns its FIRST argument (which is at de Bruijn
        // index 2 from inside the inner lambda).
        let scrutinee = Term::Constr {
            tag: 0,
            args: vec![Rc::new(int_term(10)), Rc::new(int_term(20))],
        };
        let branch = Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Var(2)))));
        let case = Term::Case {
            scrutinee: Rc::new(scrutinee),
            branches: vec![Rc::new(branch)],
        };
        let v = evaluate(case).unwrap();
        assert_eq!(v, int_val(10));
    }

    #[test]
    fn case_with_out_of_range_tag_yields_script_error() {
        // Constr 5 with only 2 branches.
        let scrutinee = Term::Constr {
            tag: 5,
            args: vec![],
        };
        let case = Term::Case {
            scrutinee: Rc::new(scrutinee),
            branches: vec![Rc::new(int_term(1)), Rc::new(int_term(2))],
        };
        assert!(matches!(evaluate(case), Err(UplcError::ScriptError)));
    }

    #[test]
    fn case_with_integer_scrutinee_out_of_range_errors() {
        // (case 42 [99]) — Plutus 1.1.0 case-on-Integer indexes
        // into branches by the scrutinee value; 42 is out of range
        // for a single-branch list → ScriptError.
        let case = Term::Case {
            scrutinee: Rc::new(int_term(42)),
            branches: vec![Rc::new(int_term(99))],
        };
        assert!(matches!(evaluate(case), Err(UplcError::ScriptError)));
    }

    #[test]
    fn case_with_bytestring_scrutinee_errors() {
        // ByteString is not enumerable by case → adversary-reachable
        // MachineError, not Internal (#840).
        use crate::term::Constant;
        let case = Term::Case {
            scrutinee: Rc::new(Term::Const(Constant::ByteString(vec![1, 2]))),
            branches: vec![Rc::new(int_term(99))],
        };
        assert!(matches!(evaluate(case), Err(UplcError::MachineError(_))));
    }

    /// #824 PV-matrix golden: `case` on a plain `Value::Const` scrutinee is
    /// the PLC 1.1.0 "caser builtin" feature, gated behind `vanRossemPV`
    /// (PV11). At PV<11 (`CaserBuiltin::Unavailable`) it must fail with `ScriptError`
    /// (Haskell `CekCaseBuiltinError`) BEFORE any branch is even selected;
    /// at PV>=11 (D/E) it must succeed exactly as before. `case` on a
    /// `Constr` scrutinee is unaffected by the gate at either PV. The
    /// conformance corpus runs a single (LATEST=E, no-PV) harness and
    /// cannot catch a wrong PV<11 branch, hence this dedicated test.
    #[test]
    fn case_on_constant_gated_by_pv11() {
        use crate::builtin::semantics::SemanticsVariant;
        use crate::machine::cost::BudgetTracker;
        use crate::term::Constant;
        let v110 = (1u32.into(), 1u32.into(), 0u32.into());
        let caser_c = CaserBuiltin::for_program(10, &v110);
        let caser_e = CaserBuiltin::for_program(11, &v110);
        assert_eq!(caser_c, CaserBuiltin::Unavailable);
        assert_eq!(caser_e, CaserBuiltin::NoData);

        // (case (con bool True) [0, 1]) — Bool scrutinee; True selects
        // branch index 1 per the Frame::Cases Bool mapping.
        let bool_case = || Term::Case {
            scrutinee: Rc::new(Term::Const(Constant::Bool(true))),
            branches: vec![Rc::new(int_term(0)), Rc::new(int_term(1))],
        };

        // PV<11 (variant C, PlutusV3 pre-vanRossem): case-on-constant is
        // UNAVAILABLE — must fail with ScriptError, not select a branch.
        let mut tracker_c = BudgetTracker::new_counting();
        let result_c = evaluate_with_budget(
            bool_case(),
            &mut tracker_c,
            None,
            SemanticsVariant::C,
            caser_c,
        );
        assert!(
            matches!(result_c, Err(UplcError::ScriptError)),
            "PV<11 case-on-constant must fail with ScriptError, got {result_c:?}"
        );

        // PV>=11 (variant E): case-on-constant IS available — succeeds,
        // selecting the True branch (index 1).
        let mut tracker_e = BudgetTracker::new_counting();
        let result_e = evaluate_with_budget(
            bool_case(),
            &mut tracker_e,
            None,
            SemanticsVariant::E,
            caser_e,
        )
        .expect("PV>=11 case-on-constant must succeed");
        assert_eq!(result_e, int_val(1));

        // `case` on a `Constr` scrutinee is UNAFFECTED by the gate —
        // succeeds identically at both PV<11 and PV>=11.
        let constr_case = || Term::Case {
            scrutinee: Rc::new(Term::Constr {
                tag: 1,
                args: vec![],
            }),
            branches: vec![Rc::new(int_term(42)), Rc::new(int_term(99))],
        };
        let mut tracker_c2 = BudgetTracker::new_counting();
        let r_c = evaluate_with_budget(
            constr_case(),
            &mut tracker_c2,
            None,
            SemanticsVariant::C,
            caser_c,
        )
        .expect("case on Constr must succeed at PV<11 (unaffected by #824's gate)");
        assert_eq!(r_c, int_val(99));
        let mut tracker_e2 = BudgetTracker::new_counting();
        let r_e = evaluate_with_budget(
            constr_case(),
            &mut tracker_e2,
            None,
            SemanticsVariant::E,
            caser_e,
        )
        .expect("case on Constr must succeed at PV>=11");
        assert_eq!(r_e, int_val(99));
    }

    /// `(case (con data <d>) branches...)` under `caser`.
    fn run_data_case(
        d: crate::data::Data,
        branches: Vec<Term>,
        caser: CaserBuiltin,
    ) -> Result<Value, UplcError> {
        use crate::machine::cost::BudgetTracker;
        use crate::term::Constant;
        let case = Term::Case {
            scrutinee: Rc::new(Term::Const(Constant::Data(Rc::new(d)))),
            branches: branches.into_iter().map(Rc::new).collect(),
        };
        let mut tracker = BudgetTracker::new_counting();
        evaluate_with_budget(case, &mut tracker, None, SemanticsVariant::LATEST, caser)
    }

    fn ver(
        major: u32,
        minor: u32,
    ) -> (
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ) {
        (major.into(), minor.into(), 0u32.into())
    }

    /// `caseBuiltinData` (plutus 1.71.0.0 `Universe.hs` L1035-1050): the
    /// selected branch receives the `Constr` fields as one `list data`
    /// argument, and the gate (`Eval.hs` L144-148) admits it only at
    /// PV >= 12 with a program version >= 1.2.0. Both directions of each
    /// boundary.
    #[test]
    fn case_on_data_gated_by_pv12_and_program_version_120() {
        use crate::data::Data;
        use crate::term::{Constant, TypeTag};
        use num_bigint::BigInt;

        // (case (con data (Constr 1 [I 42, B #abcd])) (lam f 0) (lam f f))
        let scrutinee = || {
            Data::Constr(
                BigInt::from(1),
                vec![Data::I(BigInt::from(42)), Data::B(vec![0xab, 0xcd])],
            )
        };
        let branches = || {
            vec![
                Term::Lam(Rc::new(int_term(0))),
                Term::Lam(Rc::new(Term::Var(1))),
            ]
        };
        let expected = Value::Const(Constant::ProtoList {
            elem_type: TypeTag::Data,
            elements: vec![
                Constant::Data(Rc::new(Data::I(BigInt::from(42)))),
                Constant::Data(Rc::new(Data::B(vec![0xab, 0xcd]))),
            ]
            .into(),
        });

        // Open: PV12 + 1.2.0, and later versions/PVs.
        for (pv, v) in [(12, ver(1, 2)), (13, ver(1, 2)), (12, ver(2, 0))] {
            let caser = CaserBuiltin::for_program(pv, &v);
            assert_eq!(caser, CaserBuiltin::Full);
            assert_eq!(
                run_data_case(scrutinee(), branches(), caser).expect("case on Data must run"),
                expected,
                "pv={pv} version={v:?}"
            );
        }

        // Closed: Conway PV 11 even for a 1.2.0 program, PV12 with a
        // 1.1.0/1.0.0 program, and below PV 11 entirely.
        for (pv, v) in [
            (11, ver(1, 2)),
            (11, ver(1, 1)),
            (12, ver(1, 1)),
            (12, ver(1, 0)),
            (10, ver(1, 2)),
            (9, ver(1, 1)),
        ] {
            let caser = CaserBuiltin::for_program(pv, &v);
            assert_ne!(caser, CaserBuiltin::Full);
            assert!(
                run_data_case(scrutinee(), branches(), caser).is_err(),
                "case on Data must fail at pv={pv} version={v:?}"
            );
        }
    }

    /// The three `caseBuiltinData` outcomes besides success: an
    /// out-of-range tag, a negative tag, and a non-`Constr` scrutinee all
    /// fail. A tag-0 `Constr` with no fields passes an empty list, and extra
    /// branches beyond the tag are allowed.
    #[test]
    fn case_on_data_errors_and_edge_cases() {
        use crate::data::Data;
        use crate::term::{Constant, TypeTag};
        use num_bigint::BigInt;
        let full = CaserBuiltin::Full;
        let id_branches = |n: usize| (0..n).map(|_| Term::Lam(Rc::new(Term::Var(1)))).collect();

        // Tag 0, no fields: the handler sees an empty `list data`.
        let r = run_data_case(Data::Constr(BigInt::from(0), vec![]), id_branches(3), full)
            .expect("Constr 0 [] must select branch 0");
        assert_eq!(
            r,
            Value::Const(Constant::ProtoList {
                elem_type: TypeTag::Data,
                elements: Vec::new().into(),
            })
        );

        // Tag == branch count: out of bounds.
        assert!(
            run_data_case(Data::Constr(BigInt::from(2), vec![]), id_branches(2), full).is_err()
        );
        // Negative and huge tags: out of bounds.
        assert!(
            run_data_case(Data::Constr(BigInt::from(-1), vec![]), id_branches(2), full).is_err()
        );
        assert!(run_data_case(
            Data::Constr(BigInt::from(u64::MAX) * 4, vec![]),
            id_branches(2),
            full
        )
        .is_err());
        // 2^64 and 2^64 + 1: their low 64 bits are 0 and 1, both branches here.
        for low in [0u8, 1] {
            let tag = (BigInt::from(1) << 64) + low;
            assert!(
                run_data_case(Data::Constr(tag, vec![]), id_branches(2), full).is_err(),
                "tag 2^64 + {low}"
            );
        }
        // Non-Constr scrutinees are never caseable.
        for d in [
            Data::I(BigInt::from(42)),
            Data::B(vec![1]),
            Data::List(vec![]),
            Data::Map(vec![]),
        ] {
            assert!(run_data_case(d, id_branches(1), full).is_err());
        }
        // A branch that does not take the fields argument fails when applied.
        assert!(run_data_case(
            Data::Constr(BigInt::from(0), vec![]),
            vec![int_term(42)],
            full
        )
        .is_err());
    }

    /// The verdict a pinned table expects for one `case` term.
    #[derive(Debug, Clone, PartialEq)]
    enum Verdict {
        Ok(Value),
        /// `UplcError::ScriptError` (dugite's `CekCaseBuiltinError` for an
        /// unavailable caser or an out-of-range index).
        Script,
        /// `UplcError::MachineError` whose message contains this text.
        Machine(&'static str),
    }

    /// A counting-mode budget, (cpu, mem).
    type Budget = (i64, i64);
    /// (name, term, verdict at PV 11, budget at PV 11, budget at PV 9/10).
    type PinnedCase = (&'static str, Term, Verdict, Budget, Budget);
    /// (vector, term, Haskell's outcome, Haskell's budget if it succeeds).
    type PinnedVector = (&'static str, Term, Verdict, Option<Budget>);

    fn verdict_of(r: Result<Value, UplcError>) -> Result<Value, (bool, String)> {
        match r {
            Ok(v) => Ok(v),
            Err(UplcError::ScriptError) => Err((true, String::new())),
            Err(UplcError::MachineError(m)) => Err((false, m)),
            Err(other) => panic!("unexpected error kind {other:?}"),
        }
    }

    fn assert_verdict(r: Result<Value, UplcError>, want: &Verdict, ctx: &str) {
        match (verdict_of(r), want) {
            (Ok(got), Verdict::Ok(v)) => assert_eq!(&got, v, "{ctx}"),
            (Err((true, _)), Verdict::Script) => {}
            (Err((false, m)), Verdict::Machine(s)) => {
                assert!(m.contains(s), "{ctx}: machine error {m:?} lacks {s:?}")
            }
            (got, want) => panic!("{ctx}: got {got:?}, want {want:?}"),
        }
    }

    fn ver3(
        major: u32,
        minor: u32,
        patch: u32,
    ) -> (
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ) {
        (major.into(), minor.into(), patch.into())
    }

    /// Conway (PV 9, 10, 11) must be unaffected by the move from
    /// `SemanticsVariant::case_on_constant_available` to `CaserBuiltin`.
    ///
    /// The table below is the verdict AND the counting-mode budget that the
    /// machine produced BEFORE the caser existed, when the only gate was
    /// the variant (`case` on a constant available iff the variant is D-G,
    /// i.e. PV >= 11, for every language). It is checked for every scrutinee
    /// type casing supports, for PlutusV1/V2/V3, at PV 9, 10 and 11, and for
    /// programs declaring 1.0.0, 1.1.0 and 1.2.0. Below PV 11 every `case`
    /// on a constant is a `ScriptError` costing only the `case` step and the
    /// scrutinee; at PV 11 `caseBuiltinNoData` applies, so Data is NOT
    /// caseable, even for a 1.2.0 program.
    #[test]
    fn case_on_constant_pv9_to_11_verdict_and_budget_unchanged() {
        use crate::data::Data;
        use crate::machine::cost::BudgetTracker;
        use crate::redeemer_resolve::ScriptLanguage;
        use crate::term::{ConstBox, Constant, TypeTag};

        let c = |k: Constant| Rc::new(Term::Const(k));
        let int = |n: i64| Constant::Integer(BigInt::from(n));
        let case = |s: Rc<Term>, bs: Vec<Term>| Term::Case {
            scrutinee: s,
            branches: bs.into_iter().map(Rc::new).collect(),
        };
        let lam = |b: Term| Term::Lam(Rc::new(b));
        let int_list = |xs: &[i64]| Constant::ProtoList {
            elem_type: TypeTag::Integer,
            elements: xs.iter().map(|x| int(*x)).collect::<Vec<_>>().into(),
        };
        let data = |d: Data| Constant::Data(Rc::new(d));
        let non_enum = "case on non-enumerable constant";

        // (name, term, verdict at PV 11, budget at PV 11 (cpu, mem),
        //  budget at PV 9/10 (always a ScriptError there)).
        let table: Vec<PinnedCase> = vec![
            (
                "bool True, 2 branches",
                case(c(Constant::Bool(true)), vec![int_term(42), int_term(99)]),
                Verdict::Ok(int_val(99)),
                (48100, 400),
                (32100, 300),
            ),
            (
                "bool False, 1 branch",
                case(c(Constant::Bool(false)), vec![int_term(42)]),
                Verdict::Ok(int_val(42)),
                (48100, 400),
                (32100, 300),
            ),
            (
                "bool True, 1 branch",
                case(c(Constant::Bool(true)), vec![int_term(42)]),
                Verdict::Script,
                (32100, 300),
                (32100, 300),
            ),
            (
                "integer 1 of 3",
                case(c(int(1)), vec![int_term(10), int_term(11), int_term(12)]),
                Verdict::Ok(int_val(11)),
                (48100, 400),
                (32100, 300),
            ),
            (
                "integer out of range",
                case(c(int(2)), vec![int_term(10), int_term(11)]),
                Verdict::Script,
                (32100, 300),
                (32100, 300),
            ),
            (
                "integer negative",
                case(c(int(-1)), vec![int_term(10)]),
                Verdict::Script,
                (32100, 300),
                (32100, 300),
            ),
            (
                "unit, 1 branch",
                case(c(Constant::Unit), vec![int_term(7)]),
                Verdict::Ok(int_val(7)),
                (48100, 400),
                (32100, 300),
            ),
            (
                "unit, 2 branches",
                case(c(Constant::Unit), vec![int_term(7), int_term(8)]),
                Verdict::Script,
                (32100, 300),
                (32100, 300),
            ),
            (
                "pair",
                case(
                    c(Constant::ProtoPair {
                        a_type: TypeTag::Integer,
                        b_type: TypeTag::Bool,
                        a: ConstBox::new(int(1)),
                        b: ConstBox::new(Constant::Bool(true)),
                    }),
                    vec![lam(lam(Term::Var(2)))],
                ),
                Verdict::Ok(int_val(1)),
                (80100, 600),
                (32100, 300),
            ),
            (
                "list cons",
                case(
                    c(int_list(&[1, 2])),
                    vec![lam(lam(Term::Var(1))), int_term(0)],
                ),
                Verdict::Ok(Value::Const(int_list(&[2]))),
                (80100, 600),
                (32100, 300),
            ),
            (
                "list nil",
                case(c(int_list(&[])), vec![lam(lam(Term::Var(1))), int_term(0)]),
                Verdict::Ok(int_val(0)),
                (48100, 400),
                (32100, 300),
            ),
            (
                "list nil, 1 branch",
                case(c(int_list(&[])), vec![lam(lam(Term::Var(1)))]),
                Verdict::Script,
                (32100, 300),
                (32100, 300),
            ),
            (
                "data Constr 0 []",
                case(
                    c(data(Data::Constr(BigInt::from(0), vec![]))),
                    vec![lam(int_term(42))],
                ),
                Verdict::Machine(non_enum),
                (32100, 300),
                (32100, 300),
            ),
            (
                "data Constr 1 [I 42]",
                case(
                    c(data(Data::Constr(
                        BigInt::from(1),
                        vec![Data::I(BigInt::from(42))],
                    ))),
                    vec![lam(int_term(0)), lam(Term::Var(1))],
                ),
                Verdict::Machine(non_enum),
                (32100, 300),
                (32100, 300),
            ),
            (
                "data I 42",
                case(c(data(Data::I(BigInt::from(42)))), vec![lam(Term::Var(1))]),
                Verdict::Machine(non_enum),
                (32100, 300),
                (32100, 300),
            ),
            (
                "bytestring",
                case(c(Constant::ByteString(vec![0xab])), vec![int_term(1)]),
                Verdict::Machine(non_enum),
                (32100, 300),
                (32100, 300),
            ),
            (
                "data scrutinee reached through an application",
                Term::App(
                    Rc::new(lam(case(Rc::new(Term::Var(1)), vec![lam(Term::Var(1))]))),
                    c(data(Data::Constr(
                        BigInt::from(0),
                        vec![Data::I(BigInt::from(1))],
                    ))),
                ),
                Verdict::Machine(non_enum),
                (80100, 600),
                (80100, 600),
            ),
        ];

        let mut checked = 0usize;
        for (name, term, at_pv11, budget_pv11, budget_below) in &table {
            for lang in [
                ScriptLanguage::PlutusV1,
                ScriptLanguage::PlutusV2,
                ScriptLanguage::PlutusV3,
            ] {
                for pv in [9u32, 10, 11] {
                    for v in [ver3(1, 0, 0), ver3(1, 1, 0), ver3(1, 2, 0)] {
                        let ctx = format!("{name}: {lang:?} PV{pv} version {v:?}");
                        let variant = SemanticsVariant::for_script(lang, pv);
                        let caser = CaserBuiltin::for_program(pv, &v);
                        let mut tracker = BudgetTracker::new_counting();
                        let r =
                            evaluate_with_budget(term.clone(), &mut tracker, None, variant, caser);
                        let (want, budget) = if pv >= 11 {
                            (at_pv11.clone(), *budget_pv11)
                        } else {
                            (Verdict::Script, *budget_below)
                        };
                        assert_verdict(r, &want, &ctx);
                        let got = tracker.consumed();
                        assert_eq!((got.cpu, got.mem), budget, "{ctx}: budget");
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, table.len() * 3 * 3 * 3);

        // `case` on a SOP `Constr` never consults the caser: it runs at
        // every PV, for every program version.
        for pv in [9u32, 10, 11] {
            for v in [ver3(1, 0, 0), ver3(1, 1, 0), ver3(1, 2, 0)] {
                let t = Term::Case {
                    scrutinee: Rc::new(Term::Constr {
                        tag: 1,
                        args: vec![Rc::new(int_term(5))],
                    }),
                    branches: vec![Rc::new(lam(Term::Var(1))), Rc::new(lam(Term::Var(1)))],
                };
                let mut tracker = BudgetTracker::new_counting();
                let r = evaluate_with_budget(
                    t,
                    &mut tracker,
                    None,
                    SemanticsVariant::for_script(ScriptLanguage::PlutusV3, pv),
                    CaserBuiltin::for_program(pv, &v),
                );
                assert_eq!(r.expect("case on Constr"), int_val(5));
                let got = tracker.consumed();
                assert_eq!((got.cpu, got.mem), (80100, 600));
            }
        }
    }

    /// The five plutus 1.71.0.0 conformance vectors
    /// `term/constant-case/data/data-0{1..5}` (all `program 1.2.0`), run as
    /// the Haskell harness runs them (`CekEvaluator.hs` L54: the caser is
    /// `defaultCaserBuiltinFor newestPV v`, `newestPV = dijkstraPV`).
    ///
    /// data-03, data-04 and data-05 expect "evaluation failure". Under
    /// `caseBuiltinNoData` they would also fail, for the wrong reason (Data
    /// not caseable at all), so each failure is pinned to the error Haskell
    /// raises under `caseBuiltin`:
    /// - data-03: `Constr 2 []` with two branches, `outOfBoundsErr`
    ///   (`Universe.hs` L1046), a `CekCaseBuiltinError`: dugite `ScriptError`.
    /// - data-04: the selected branch `(con integer 42)` is applied to the
    ///   fields list: `NonFunctionalApplicationMachineError`.
    /// - data-05: `I 42`, "Casing on data only supports Data.Constr values"
    ///   (`Universe.hs` L1047), a `CekCaseBuiltinError`: dugite `ScriptError`.
    ///
    /// The NoData caser yields a different error for each of them (a
    /// `MachineError` "case on non-enumerable constant"), so this test fails
    /// if they pass only because Data casing is refused.
    #[test]
    fn case_on_data_conformance_vectors_fail_for_the_right_reason() {
        use crate::data::Data;
        use crate::machine::cost::BudgetTracker;
        use crate::term::{Constant, TypeTag};

        let lam = |b: Term| Term::Lam(Rc::new(b));
        let data_case = |d: Data, bs: Vec<Term>| Term::Case {
            scrutinee: Rc::new(Term::Const(Constant::Data(Rc::new(d)))),
            branches: bs.into_iter().map(Rc::new).collect(),
        };
        let fields = vec![
            Data::I(BigInt::from(42)),
            Data::B(vec![0xab, 0xcd]),
            Data::List(vec![Data::I(BigInt::from(7))]),
        ];
        let fields_value = Value::Const(Constant::ProtoList {
            elem_type: TypeTag::Data,
            elements: fields
                .iter()
                .map(|f| Constant::Data(Rc::new(f.clone())))
                .collect::<Vec<_>>()
                .into(),
        });

        // (vector, term, Haskell's outcome, Haskell's budget if it succeeds)
        let vectors: Vec<PinnedVector> = vec![
            (
                "data-01",
                data_case(
                    Data::Constr(BigInt::from(0), vec![]),
                    vec![lam(int_term(42))],
                ),
                Verdict::Ok(int_val(42)),
                Some((64100, 500)),
            ),
            (
                "data-02",
                data_case(
                    Data::Constr(BigInt::from(1), fields.clone()),
                    vec![lam(int_term(0)), lam(Term::Var(1))],
                ),
                Verdict::Ok(fields_value),
                Some((64100, 500)),
            ),
            (
                "data-03",
                data_case(
                    Data::Constr(BigInt::from(2), vec![]),
                    vec![lam(Term::Var(1)), lam(Term::Var(1))],
                ),
                Verdict::Script,
                None,
            ),
            (
                "data-04",
                data_case(Data::Constr(BigInt::from(0), vec![]), vec![int_term(42)]),
                Verdict::Machine("applied non-function value"),
                None,
            ),
            (
                "data-05",
                data_case(Data::I(BigInt::from(42)), vec![lam(Term::Var(1))]),
                Verdict::Script,
                None,
            ),
        ];

        // The harness's caser for a `program 1.2.0` vector.
        let caser =
            CaserBuiltin::for_program(crate::builtin::semantics::DIJKSTRA_PV, &ver3(1, 2, 0));
        assert_eq!(caser, CaserBuiltin::Full);
        let mut failed = Vec::new();
        for (name, term, want, budget) in &vectors {
            let mut tracker = BudgetTracker::new_counting();
            let r = evaluate_with_budget(
                term.clone(),
                &mut tracker,
                None,
                SemanticsVariant::LATEST,
                caser,
            );
            let got = tracker.consumed();
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_verdict(r, want, name);
                if let Some(b) = budget {
                    assert_eq!((got.cpu, got.mem), *b, "{name}: budget");
                }
            }));
            if ok.is_err() {
                failed.push(*name);
            }
        }
        assert!(failed.is_empty(), "vectors failing: {failed:?}");

        // The same three error vectors under `caseBuiltinNoData` fail with a
        // different error, which is what lets the assertions above tell the
        // right reason from the wrong one.
        for (name, term, _, _) in &vectors[2..] {
            let mut tracker = BudgetTracker::new_counting();
            let r = evaluate_with_budget(
                term.clone(),
                &mut tracker,
                None,
                SemanticsVariant::LATEST,
                CaserBuiltin::NoData,
            );
            assert_verdict(
                r,
                &Verdict::Machine("case on non-enumerable constant"),
                name,
            );
        }
    }
}
