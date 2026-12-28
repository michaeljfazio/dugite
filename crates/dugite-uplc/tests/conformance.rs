//! UPLC evaluation conformance harness — runs the official Plutus
//! test vectors (IntersectMBO/plutus, `plutus-conformance/test-cases/
//! uplc/evaluation/`) against dugite-uplc end-to-end.
//!
//! ## Pipeline
//!
//! For each leaf directory under `tests/conformance/`:
//!
//!  1. `name.uplc` — textual input.
//!  2. `dugite_uplc::syn::parse_program` — first-party textual parser.
//!  3. `dugite_uplc::machine::evaluate_with_budget` — CEK execution.
//!  4. Readback `Value → Term` — to compare against the golden.
//!  5. `name.uplc.expected` — same parse path; compared as
//!     De-Bruijn-normalised programs.
//!  6. `name.budget.expected` — formatted as Haskell pretty-prints
//!     `ExBudget` and string-compared.
//!
//! Each vector that ships a `name.flat` input is also run in flat mode
//! (`flat_*` tests): the flat bytes are decoded instead of parsed, and the
//! result is compared against `name.flat.expected`, which holds the flat
//! bytes of the expected program. The budget golden is shared.
//!
//! `parse/decode error` and `evaluation failure` sentinels follow the
//! conventions established by `PlutusConformance.Common`
//! (`shownParseError` / `shownEvaluationFailure`).
//!
//! No third-party UPLC implementation is linked in. The entire stack
//! exercised here — parser, flat round-trip, CEK machine, readback —
//! is first-party dugite-uplc code.

#![cfg(any(feature = "conformance", feature = "upstream-conformance"))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
// When the conformance corpus is not downloaded, build.rs emits a single
// sentinel `#[test]` that doesn't reference any of the helpers below.
// The helpers are still required when the corpus is present, so suppress
// the dead-code warning unconditionally for this test binary.
#![allow(dead_code)]

#[path = "../conformance_support.rs"]
mod support;

use dugite_uplc::builtin::semantics::{CaserBuiltin, SemanticsVariant, DIJKSTRA_PV};
use dugite_uplc::machine::cost::BudgetTracker;
use dugite_uplc::machine::env::Env;
use dugite_uplc::machine::step::evaluate_with_budget;
use dugite_uplc::machine::value::rc_into_term;
use dugite_uplc::machine::Value;
use dugite_uplc::syn::parse_program;
use dugite_uplc::term::Term;
use dugite_uplc::Program;
use std::rc::Rc;

/// Sentinel strings used by the Haskell conformance harness for
/// negative tests (`PlutusConformance.Common.shownParseError` /
/// `shownEvaluationFailure`). plutus 1.67 renamed the parse sentinel from
/// `parse error` to `parse/decode error`: it now also covers `.flat` inputs
/// that fail to decode, and textual programs with a free variable.
const SHOWN_PARSE_ERROR: &str = "parse/decode error";
const SHOWN_EVAL_FAILURE: &str = "evaluation failure";

/// What a golden `.expected` file says the program does.
#[derive(Debug, PartialEq, Eq)]
enum Expected {
    ParseError,
    EvalFailure,
    Program(Program),
}

/// Textual vector: `<name>.uplc` against `<name>.uplc.expected` and
/// `<name>.budget.expected`. Mirrors `getInputProg Textual`: an input that
/// does not look like a program is a parse error without being parsed; one
/// that parses but has a free variable is a decode error, because the
/// Haskell evaluator de-Bruijnifies before it runs.
fn run_conformance_test(
    corpus_rel: &str,
    input_src: &str,
    expected_src: &str,
    expected_budget: &str,
) {
    let input = if looks_like_uplc_program(input_src) {
        parse_program(input_src)
            .ok()
            .filter(|p| is_closed(&p.term, 0))
    } else {
        None
    };
    let expected_trim = expected_src.trim_end();
    let expected = if looks_like_uplc_program(expected_trim) {
        Expected::Program(parse_program(expected_src).unwrap_or_else(|e| {
            panic!(
                "[{corpus_rel}] could not parse expected golden: {} (at {})",
                e.message, e.offset,
            )
        }))
    } else {
        expected_marker(corpus_rel, expected_trim)
    };
    check(corpus_rel, input, expected, expected_budget);
}

/// Flat vector: `<name>.flat` against `<name>.flat.expected` (flat bytes of
/// the result, or the UTF-8 failure marker) and the shared
/// `<name>.budget.expected`. Mirrors `getInputProg Flat` /
/// `decodeFlatExpected`: an empty input is a parse error, and decoding is
/// unrestricted (`UnrestrictedProgram`: no protocol-version gating of
/// builtins) followed by a full free-variable check. The `Program` decoder's
/// own rule that `constr`/`case` need program version >= 1.1.0 still applies.
fn run_flat_conformance_test(
    corpus_rel: &str,
    input: &[u8],
    expected: &[u8],
    expected_budget: &str,
) {
    let input = if input.is_empty() {
        None
    } else {
        Program::from_flat(input)
            .ok()
            .filter(|p| constr_case_allowed(p) && is_closed(&p.term, 0))
    };
    let expected = match std::str::from_utf8(expected) {
        Ok(t) if t == SHOWN_PARSE_ERROR => Expected::ParseError,
        Ok(t) if t == SHOWN_EVAL_FAILURE => Expected::EvalFailure,
        _ => Expected::Program(Program::from_flat(expected).unwrap_or_else(|e| {
            panic!("[{corpus_rel}] could not decode expected flat golden: {e}")
        })),
    };
    check(corpus_rel, input, expected, expected_budget);
}

fn expected_marker(corpus_rel: &str, marker: &str) -> Expected {
    match marker {
        SHOWN_PARSE_ERROR => Expected::ParseError,
        SHOWN_EVAL_FAILURE => Expected::EvalFailure,
        other => panic!("[{corpus_rel}] unrecognised golden marker {other:?}"),
    }
}

/// Evaluate `input` (`None` = parse/decode failure) and compare the outcome
/// and its budget against the goldens.
fn check(corpus_rel: &str, input: Option<Program>, expected: Expected, expected_budget: &str) {
    let expected_budget_trim = expected_budget.trim_end();

    let Some(input_prog) = input else {
        assert_eq!(
            expected,
            Expected::ParseError,
            "[{corpus_rel}] input did not parse/decode, but the golden expected otherwise",
        );
        assert_eq!(
            expected_budget_trim, SHOWN_PARSE_ERROR,
            "[{corpus_rel}] budget golden disagrees with eval golden (parse/decode error path)",
        );
        return;
    };

    // Evaluate in Haskell "counting" mode (unbounded budget). The corpus's
    // "evaluation failure" tests fail by other means (type mismatch, builtin
    // failure, etc.) — never by budget exhaustion. Counting mode mirrors
    // `evaluateCekNoEmit` in counting mode: costs accumulate with saturation
    // but never block evaluation. Trace output is discarded (`None`).
    //
    // The corpus is generated against the latest semantics, so use the
    // LATEST `SemanticsVariant` — e.g. its `consByteString` vectors expect
    // the V3 range-checking behaviour.
    //
    // The caser is chosen separately, as the Haskell harness does:
    // `defaultCaserBuiltinFor newestPV v` (plutus 1.71.0.0,
    // `plutus-conformance/src/PlutusConformance/CekEvaluator.hs` L54), with
    // `newestPV = dijkstraPV` (`PlutusLedgerApi/Common/ProtocolVersions.hs`
    // L114-115) and `v` the program's declared version. So `case` on Data
    // runs for `program 1.2.0` vectors and is refused for older ones.
    let caser = CaserBuiltin::for_program(DIJKSTRA_PV, &input_prog.version);
    let mut tracker = BudgetTracker::new_counting();
    let eval = evaluate_with_budget(
        input_prog.term.clone(),
        &mut tracker,
        None,
        SemanticsVariant::LATEST,
        caser,
    );

    let value = match eval {
        Ok(v) => v,
        Err(e) => {
            assert_eq!(
                expected,
                Expected::EvalFailure,
                "[{corpus_rel}] evaluation failed ({e:?}) but the golden expected otherwise",
            );
            assert_eq!(
                expected_budget_trim, SHOWN_EVAL_FAILURE,
                "[{corpus_rel}] budget golden disagrees with eval golden (eval failure path)",
            );
            return;
        }
    };

    let expected_prog = match expected {
        Expected::Program(p) => p,
        other => panic!("[{corpus_rel}] expected {other:?} but dugite-uplc evaluated to {value:?}"),
    };

    // Readback Value → Term. Both sides are in De Bruijn form, so equality
    // is alpha-equivalence.
    let result_term =
        readback(value).unwrap_or_else(|why| panic!("[{corpus_rel}] readback unsupported: {why}"));
    let actual_prog = Program {
        version: input_prog.version,
        term: result_term,
    };
    assert_eq!(
        actual_prog, expected_prog,
        "[{corpus_rel}] result program disagrees with golden\n  \
         actual:   {actual_prog:?}\n  expected: {expected_prog:?}",
    );

    // Haskell pretty-prints `ExBudget` as `({cpu: <n>\n| mem: <n>})`; the
    // golden files use this exact format.
    let consumed = tracker.consumed();
    let actual_budget = format!("({{cpu: {}\n| mem: {}}})", consumed.cpu, consumed.mem);
    assert_eq!(
        actual_budget.trim_end(),
        expected_budget_trim,
        "[{corpus_rel}] budget mismatch",
    );
}

/// `PlutusConformance.Common.looksLikeUplcProgram`: after leading whitespace,
/// `--` line comments and (nested) `{- -}` block comments, the text starts
/// with `(` followed — after the same skipping — by `program`.
fn looks_like_uplc_program(t: &str) -> bool {
    let rest = skip_comments_and_space(t);
    match rest.strip_prefix('(') {
        Some(after) => skip_comments_and_space(after).starts_with("program"),
        None => false,
    }
}

fn skip_comments_and_space(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if s.starts_with("--") {
            s = s.find('\n').map_or("", |i| &s[i..]);
        } else if let Some(mut rest) = s.strip_prefix("{-") {
            // Skip a nested block comment; an unterminated one consumes
            // everything (Haskell gives up and returns the empty text).
            let mut depth = 1u32;
            while depth > 0 {
                if let Some(r) = rest.strip_prefix("{-") {
                    depth += 1;
                    rest = r;
                } else if let Some(r) = rest.strip_prefix("-}") {
                    depth -= 1;
                    rest = r;
                } else if let Some(c) = rest.chars().next() {
                    rest = &rest[c.len_utf8()..];
                } else {
                    break;
                }
            }
            s = rest;
        } else {
            return s;
        }
    }
}

/// The flat `Program` decoder rejects `constr` and `case` anywhere in a
/// program that declares a version below 1.1.0 (the rule dugite applies on
/// chain in `flat::term::validate_program_decoder_rules`, together with the
/// protocol-version rules that `UnrestrictedProgram` turns off).
fn constr_case_allowed(p: &Program) -> bool {
    fn has_constr_or_case(t: &Term) -> bool {
        match t {
            Term::Constr { .. } | Term::Case { .. } => true,
            Term::Lam(b) | Term::Force(b) | Term::Delay(b) => has_constr_or_case(b),
            Term::App(f, a) => has_constr_or_case(f) || has_constr_or_case(a),
            Term::Var(_) | Term::Const(_) | Term::Builtin(_) | Term::Error => false,
        }
    }
    let (major, minor, _) = &p.version;
    let at_least_1_1 = *major > 1u32.into() || (*major == 1u32.into() && *minor >= 1u32.into());
    at_least_1_1 || !has_constr_or_case(&p.term)
}

/// Every `Var` refers to an enclosing binder, through EVERY constructor.
/// This is the conformance harness's `deBruijnTerm`/`unDeBruijnTerm`
/// check, which traverses `Constr` and `Case` too. It is deliberately not
/// `dugite_uplc::scope_check::check_scope`, which mirrors the on-chain
/// `checkScope` and does not look inside `Constr`/`Case`.
fn is_closed(term: &Term, lvl: u64) -> bool {
    match term {
        Term::Var(i) => *i >= 1 && *i <= lvl,
        Term::Lam(body) => is_closed(body, lvl + 1),
        Term::App(f, a) => is_closed(f, lvl) && is_closed(a, lvl),
        Term::Force(b) | Term::Delay(b) => is_closed(b, lvl),
        Term::Constr { args, .. } => args.iter().all(|a| is_closed(a, lvl)),
        Term::Case {
            scrutinee,
            branches,
        } => is_closed(scrutinee, lvl) && branches.iter().all(|b| is_closed(b, lvl)),
        Term::Const(_) | Term::Builtin(_) | Term::Error => true,
    }
}

/// Convert a CEK `Value` back to a `Term` for comparison against the
/// golden output. Matches the readback performed by the Haskell
/// `runCekNoEmit` driver — a normalisation-by-evaluation `quote` pass
/// that produces a closed term in De Bruijn form.
///
/// Algorithm: when a closure captures values from its enclosing
/// environment, walk the closure body and replace every free De Bruijn
/// index with the readback of the corresponding captured value. The
/// substituent is always closed (every recursive readback produces a
/// closed term), so no index-shifting is required when inlining.
fn readback(value: Value) -> Result<Term, String> {
    match value {
        Value::Const(c) => Ok(Term::Const(c)),
        Value::Lambda { body, env } => {
            // Entering the Lam binder bumps the local depth to 1: Var(1)
            // inside `body` is the lambda's own parameter (not in `env`),
            // and Var(i) for i > 1 indexes the captured environment.
            // `Rc::try_unwrap` moves the Term out if this is the sole
            // reference; otherwise clones once — same semantics, avoids
            // the heap indirection.
            let body_term = dugite_uplc::machine::value::rc_into_term(body);
            Ok(Term::Lam(Rc::new(quote_term(body_term, &env, 1)?)))
        }
        Value::Delay { body, env } => {
            // `Delay` does not introduce a binder, so depth starts at 0:
            // every Var(i) in `body` indexes into `env` directly.
            let body_term = dugite_uplc::machine::value::rc_into_term(body);
            Ok(Term::Delay(Rc::new(quote_term(body_term, &env, 0)?)))
        }
        Value::Builtin { id, forces, args } => {
            // Reconstruct as `Force...Force (builtin id) arg0 arg1 ...`.
            let mut t = Term::Builtin(id);
            for _ in 0..forces {
                t = Term::Force(Rc::new(t));
            }
            for arg in args {
                let arg_term = readback(arg)?;
                t = Term::App(Rc::new(t), Rc::new(arg_term));
            }
            Ok(t)
        }
        Value::Constr { tag, args } => {
            let mut out: Vec<Rc<Term>> = Vec::with_capacity(args.len());
            for a in args {
                out.push(Rc::new(readback(a)?));
            }
            Ok(Term::Constr { tag, args: out })
        }
    }
}

/// Walk `term` substituting every free De Bruijn reference into the
/// captured environment `env`. `depth` is the number of binders we have
/// entered since the enclosing closure was captured — Var(i) with
/// `i <= depth` is bound locally and must be preserved; Var(i) with
/// `i > depth` is a capture and resolves to `env.lookup(i - depth)`
/// (1-based, innermost first), itself read back recursively.
fn quote_term(term: Term, env: &Env, depth: u64) -> Result<Term, String> {
    Ok(match &term {
        Term::Var(i) => {
            let i = *i;
            if i <= depth {
                Term::Var(i)
            } else {
                let captured = env
                    .lookup(i - depth)
                    .map_err(|e| format!("captured Var({i}) lookup failed: {e}"))?
                    .clone();
                // Recursive readback yields a closed term: no index shift
                // is required when inlining at greater depth.
                readback(captured)?
            }
        }
        Term::Lam(body) => Term::Lam(Rc::new(quote_term(
            rc_into_term(Rc::clone(body)),
            env,
            depth + 1,
        )?)),
        Term::App(f, a) => Term::App(
            Rc::new(quote_term(rc_into_term(Rc::clone(f)), env, depth)?),
            Rc::new(quote_term(rc_into_term(Rc::clone(a)), env, depth)?),
        ),
        Term::Const(c) => Term::Const(c.clone()),
        Term::Delay(body) => Term::Delay(Rc::new(quote_term(
            rc_into_term(Rc::clone(body)),
            env,
            depth,
        )?)),
        Term::Force(body) => Term::Force(Rc::new(quote_term(
            rc_into_term(Rc::clone(body)),
            env,
            depth,
        )?)),
        Term::Error => Term::Error,
        Term::Builtin(id) => Term::Builtin(*id),
        Term::Constr { tag, args } => {
            let mut out: Vec<Rc<Term>> = Vec::with_capacity(args.len());
            for a in args {
                out.push(Rc::new(quote_term(rc_into_term(Rc::clone(a)), env, depth)?));
            }
            Term::Constr {
                tag: *tag,
                args: out,
            }
        }
        Term::Case {
            scrutinee,
            branches,
        } => {
            let scrutinee = Rc::new(quote_term(rc_into_term(Rc::clone(scrutinee)), env, depth)?);
            let mut out: Vec<Rc<Term>> = Vec::with_capacity(branches.len());
            for b in branches {
                out.push(Rc::new(quote_term(rc_into_term(Rc::clone(b)), env, depth)?));
            }
            Term::Case {
                scrutinee,
                branches: out,
            }
        }
    })
}

// Include the per-test-vector `#[test]` functions emitted by build.rs.
// When the conformance feature is enabled but the corpus is not yet
// downloaded, this file contains a single sentinel `#[test]` that
// prints a hint pointing at `just download-upstream-fixtures`.
include!(concat!(env!("OUT_DIR"), "/generated_conformance_tests.rs"));
