//! Eager de Bruijn scope check ("`checkScope`"), run once over the
//! fully-applied term before CEK evaluation starts (issue #823,
//! oracle-confirmed).
//!
//! Haskell's `mkTermToEvaluate` (`PlutusLedgerApi.Common.Eval`) runs
//! `UntypedPlutusCore.Check.Scope.checkScope` over the fully-applied
//! term (script + all pre-applied args) BEFORE the CEK machine starts.
//! A free variable is a phase-2 (collateral-consuming) failure
//! regardless of whether the machine would ever dynamically reach it —
//! e.g. a free variable under an unforced `Delay`, or inside a lambda
//! body that's never applied. dugite's CEK machine only catches a free
//! variable lazily, at `Env::lookup`, i.e. only if it is actually
//! reached — silently accepting scripts cardano-node rejects.
//!
//! ## `constr` and `case`: only from protocol version 12
//!
//! Haskell's `checkScope` takes a mode (plutus 1.73.0.0, `Check/Scope.hs`),
//! chosen in `mkTermToEvaluate` (`Common/Eval.hs`):
//!
//! ```haskell
//! scopeCheckMode
//!   | pv >= dijkstraPV = Full
//!   | otherwise = NoCaseConstr
//! ```
//!
//! `NoCaseConstr` recurses through `Var`, `LamAbs`, `Apply`, `Force` and
//! `Delay` and nothing else: a free variable that only appears in a `constr`
//! argument or in a `case` is not found, and the script is on chain with that
//! verdict, so it must not be rejected here either. `Full` looks into both.

use crate::term::Term;
use crate::UplcError;

/// The protocol version from which the check looks into `constr` and `case`
/// (`dijkstraPV`).
const FULL_SCOPE_CHECK_PV: u32 = 12;

/// Check that every `Var` of `term` that the check of protocol version
/// `major_pv` looks at refers to an enclosing binder (see the module docs).
///
/// De Bruijn indices are 1-based (the innermost binder is index 1);
/// index 0 is never valid (see `crate::machine::env`'s sentinel
/// convention). `lvl` starts at 0 — no enclosing binders at the top of
/// the fully-applied term.
pub fn check_scope(term: &Term, major_pv: u32) -> Result<(), UplcError> {
    go(term, 0, major_pv >= FULL_SCOPE_CHECK_PV)
}

fn go(term: &Term, lvl: u64, full: bool) -> Result<(), UplcError> {
    // Deeply right-nested terms (e.g. non-tail-recursive validators —
    // see #817) can nest thousands of `App`/`Force`/`Delay` levels.
    // `stacker::maybe_grow` extends the OS stack transparently rather
    // than imposing a depth cap Haskell has no analogue for, mirroring
    // the same pattern used by the flat decoder's term walks
    // (`crate::flat::term::validate_term_depth`).
    stacker::maybe_grow(128 * 1024, 1024 * 1024, || go_inner(term, lvl, full))
}

fn go_inner(term: &Term, lvl: u64, full: bool) -> Result<(), UplcError> {
    match term {
        Term::Var(i) => {
            if *i == 0 || *i > lvl {
                return Err(UplcError::FreeVariable(*i));
            }
            Ok(())
        }
        Term::Lam(body) => go(body, lvl + 1, full),
        Term::App(fun, arg) => {
            go(fun, lvl, full)?;
            go(arg, lvl, full)
        }
        Term::Force(body) | Term::Delay(body) => go(body, lvl, full),
        Term::Constr { args, .. } if full => args.iter().try_for_each(|arg| go(arg, lvl, full)),
        Term::Case {
            scrutinee,
            branches,
        } if full => {
            go(scrutinee, lvl, full)?;
            branches.iter().try_for_each(|branch| go(branch, lvl, full))
        }
        Term::Const(_)
        | Term::Builtin(_)
        | Term::Error
        | Term::Constr { .. }
        | Term::Case { .. } => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Constant;
    use std::rc::Rc;

    fn int_term(n: i64) -> Term {
        Term::Const(Constant::Integer(n.into()))
    }

    #[test]
    fn closed_term_passes() {
        // (lam x. x) 7
        let t = Term::App(
            Rc::new(Term::Lam(Rc::new(Term::Var(1)))),
            Rc::new(int_term(7)),
        );
        assert!(check_scope(&t, 11).is_ok());
    }

    #[test]
    fn top_level_free_var_is_rejected() {
        assert!(matches!(
            check_scope(&Term::Var(1), 11),
            Err(UplcError::FreeVariable(1))
        ));
    }

    #[test]
    fn var_zero_is_rejected_as_free() {
        // Index 0 is never a valid binder reference (sentinel), even
        // with enclosing binders.
        let t = Term::Lam(Rc::new(Term::Var(0)));
        assert!(matches!(
            check_scope(&t, 11),
            Err(UplcError::FreeVariable(0))
        ));
    }

    #[test]
    fn free_var_under_unforced_delay_is_rejected() {
        // #823's canonical example: `(lam x (con integer 1)) (delay (var 3))`.
        // The lambda ignores `x`, so `delay (var 3)` is never forced at
        // runtime — but `checkScope` recurses into `Delay` eagerly and
        // must reject this statically, matching Haskell.
        let t = Term::App(
            Rc::new(Term::Lam(Rc::new(int_term(1)))),
            Rc::new(Term::Delay(Rc::new(Term::Var(3)))),
        );
        assert!(matches!(
            check_scope(&t, 11),
            Err(UplcError::FreeVariable(3))
        ));
    }

    #[test]
    fn free_var_under_force_is_rejected() {
        let t = Term::Force(Rc::new(Term::Var(5)));
        assert!(matches!(
            check_scope(&t, 11),
            Err(UplcError::FreeVariable(5))
        ));
    }

    #[test]
    fn free_var_in_unapplied_lambda_body_is_rejected() {
        // A free var deep inside a lambda that itself is never applied
        // still sits on the Lam/Var spine, so `checkScope` reaches it.
        let unused_lambda = Term::Lam(Rc::new(Term::Var(9)));
        // Top-level term never applies `unused_lambda` to anything —
        // wrap it in a `Delay` so it's a plain closed-over subterm.
        let t = Term::Delay(Rc::new(unused_lambda));
        assert!(matches!(
            check_scope(&t, 11),
            Err(UplcError::FreeVariable(9))
        ));
    }

    #[test]
    fn constr_arg_free_var_not_rejected_below_pv12() {
        // Below version 12 `checkScope` does not recurse into `Constr` args —
        // a fully-recursive check would over-reject this mainnet-valid
        // shape. Must NOT be rejected here either.
        let t = Term::Constr {
            tag: 0,
            args: vec![Rc::new(Term::Var(99))],
        };
        assert!(check_scope(&t, 11).is_ok());
    }

    #[test]
    fn case_scrutinee_and_branch_free_vars_not_rejected_below_pv12() {
        // Below version 12 `checkScope` does not recurse into `Case` at all
        // (neither scrutinee nor branches) — mirrored exactly.
        let t = Term::Case {
            scrutinee: Rc::new(Term::Var(42)),
            branches: vec![Rc::new(Term::Var(7)), Rc::new(Term::Var(8))],
        };
        assert!(check_scope(&t, 11).is_ok());
    }

    #[test]
    fn deep_non_tail_recursion_does_not_overflow_the_native_stack() {
        // Mirrors the #817 regression shape: thousands of nested
        // `App`s on the right spine. `check_scope` must walk this
        // without blowing the Rust call stack (via `stacker::maybe_grow`).
        const DEPTH: i64 = 5000;
        let mut term = int_term(0);
        for _ in 0..DEPTH {
            term = Term::App(
                Rc::new(Term::App(
                    Rc::new(Term::Builtin(crate::term::BuiltinId::AddInteger)),
                    Rc::new(int_term(1)),
                )),
                Rc::new(term),
            );
        }
        assert!(check_scope(&term, 11).is_ok());
    }
}
