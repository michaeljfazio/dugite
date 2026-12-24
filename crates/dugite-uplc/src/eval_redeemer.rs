//! Per-redeemer CEK invocation: takes a [`ResolvedRedeemer`] and the
//! per-version `TxInfo`, builds the appropriate `ScriptContext`,
//! pre-applies args, runs the CEK machine with a budget tracker, and
//! classifies the result.
//!
//! ## Calling convention
//!
//! * **V1 / V2** — the script term takes three args:
//!   `script(datum, redeemer, ScriptContext)`. `ScriptContext` =
//!   `Constr 0 [TxInfo, ScriptPurpose]`.
//! * **V3** — the script term takes a single arg:
//!   `script(ScriptContext)`. `ScriptContext` =
//!   `Constr 0 [TxInfo, redeemer, ScriptInfo]`; the redeemer + script
//!   purpose are embedded inside the context.
//!
//! Each arg is `Term::Const(Constant::Data(d))` where `d` is the
//! Data-encoded form. Application is via repeated `Term::App` so the
//! evaluator chains the reductions.
//!
//! ## Result classification
//!
//! * **V1 / V2** — success = any non-`Error` term value.
//! * **V3** — success = `Const(Unit)` exactly. Any other term value
//!   (Integer, Bool, ByteString, etc.) is treated as
//!   `InvalidReturnValue` per the Plutus V3 spec.

use crate::cost_models::CostModels;
use crate::machine::cost::BudgetTracker;
use crate::machine::step::evaluate_with_budget;
use crate::machine::ExBudget;
use crate::phase_two::{PhaseTwoError, SlotConfig};
use crate::populate_v1_v2::{populate_tx_info_v1, populate_tx_info_v2};
use crate::populate_v3::populate_tx_info_v3;
use crate::program::Program;
use crate::redeemer_resolve::{ResolvedRedeemer, ScriptLanguage};
use crate::script_context::{
    ScriptContextV1, ScriptContextV2, ScriptContextV3, ScriptInfo, ScriptPurpose, TxOutRef,
};
use crate::term::{Constant, Term};
use crate::tx_info_populate::plutus_data_to_data;
use crate::UplcError;
use dugite_primitives::transaction::{
    Transaction, TransactionInput as PrimTxIn, TransactionOutput as PrimTxOut,
};
use std::rc::Rc;

/// The outcome of evaluating a single redeemer's script.
///
/// `consumed` is the actual `ExBudget` the CEK machine charged.
/// Callers compare this against the redeemer's declared `ex_units`
/// for per-redeemer enforcement (the ledger rejects the tx if
/// `consumed > declared` for any redeemer — matching cardano-node).
#[derive(Debug, Clone)]
pub struct RedeemerEvalOutcome {
    pub consumed: ExBudget,
    /// Whether the script returned the unit constant. The value itself is not returned: a V1
    /// or V2 script may return any constant of its own, a large one too, and that must not
    /// outlive the evaluation (see [`crate::big_decode`]).
    pub returned_unit: bool,
    pub logs: Vec<String>,
}

/// Per-transaction cache of the per-language `TxInfo`, built lazily on
/// first use and reused by every later redeemer sharing that language.
///
/// `TxInfo` is a pure function of `(tx, resolved, slot_config)` — it does
/// not depend on which specific redeemer requested it (the redeemer's own
/// purpose/data is layered on separately when the per-redeemer
/// `ScriptContext` is assembled, see [`build_script_context`]). Rebuilding
/// it from scratch for every redeemer therefore repeats identical work —
/// including a full `resolve_redeemers` pass over **every** redeemer in the
/// tx inside `populate_tx_info_v2`/`populate_tx_info_v3` — making a
/// Plutus-dense block's phase-2 evaluation effectively O(n²) in the
/// redeemer count (#838).
///
/// The cached value is `Rc`-shared, so handing it to
/// [`crate::script_context::ScriptContextV1`] /
/// [`crate::script_context::ScriptContextV2`] /
/// [`crate::script_context::ScriptContextV3`] costs an O(1) refcount bump
/// rather than a deep clone of the whole tx's inputs/outputs/certs/etc.
///
/// A language's `TxInfo` is still built lazily, on the first redeemer of that
/// language, but [`collect_redeemer_context`] now visits EVERY redeemer (in
/// Haskell's `ScriptsNeeded` order) before any script is evaluated, so every
/// language the tx uses is built, and any translation failure surfaces,
/// before the first script runs (`collectPlutusScriptsWithContext`,
/// `Alonzo/Plutus/Evaluate.hs:142-184`). The evaluation pass then finds each
/// `TxInfo` already cached, so the TxInfo build costs the same as before. The
/// V3/V4 `ScriptInfo` is NOT cached: it is built once in the collection pass
/// and again when the redeemer's context is assembled, i.e. twice per V3/V4
/// redeemer (for a spend that includes the witness-datum lookup).
#[derive(Default)]
pub(crate) struct TxInfoCache {
    v1: Option<Rc<crate::script_context::TxInfoV1>>,
    v2: Option<Rc<crate::script_context::TxInfoV2>>,
    v3: Option<Rc<crate::script_context::TxInfoV3>>,
}

impl TxInfoCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn get_or_build_v1(
        &mut self,
        tx: &Transaction,
        resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
        slot_config: &SlotConfig,
    ) -> Result<Rc<crate::script_context::TxInfoV1>, PhaseTwoError> {
        if let Some(cached) = &self.v1 {
            return Ok(cached.clone());
        }
        let built = Rc::new(populate_tx_info_v1(tx, resolved, slot_config)?);
        self.v1 = Some(built.clone());
        Ok(built)
    }

    fn get_or_build_v2(
        &mut self,
        tx: &Transaction,
        resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
        slot_config: &SlotConfig,
        major_pv: u32,
    ) -> Result<Rc<crate::script_context::TxInfoV2>, PhaseTwoError> {
        if let Some(cached) = &self.v2 {
            return Ok(cached.clone());
        }
        let built = Rc::new(populate_tx_info_v2(tx, resolved, slot_config, major_pv)?);
        self.v2 = Some(built.clone());
        Ok(built)
    }

    fn get_or_build_v3(
        &mut self,
        tx: &Transaction,
        resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
        slot_config: &SlotConfig,
        major_pv: u32,
    ) -> Result<Rc<crate::script_context::TxInfoV3>, PhaseTwoError> {
        if let Some(cached) = &self.v3 {
            return Ok(cached.clone());
        }
        let built = Rc::new(populate_tx_info_v3(tx, resolved, slot_config, major_pv)?);
        self.v3 = Some(built.clone());
        Ok(built)
    }
}

/// The COLLECTION step for one redeemer: build every context the script needs, run no
/// script. Reports the first translation failure (`BadTranslation`) exactly as the
/// per-redeemer `TxInfo` / `ScriptInfo` builders do during evaluation, so calling it for
/// every redeemer BEFORE evaluating any of them reproduces Haskell's
/// `collectPlutusScriptsWithContext` (contexts first, scripts after). The built `TxInfo`
/// lands in `tx_info_cache`, so the later evaluation pass reuses it for free.
///
/// The `ScriptInfo` build is included for fidelity with Haskell's `mkPlutusWithContext`,
/// but no failure is reachable through it today (its only `Err` is an internal CBOR
/// re-encode of an already-decoded datum), so it is the `TxInfo` build that does the
/// collecting.
///
/// Only translation is checked here. Script decoding and language availability stay in
/// [`eval_resolved_redeemer`]: a script that will not decode is a script FAILURE in
/// Haskell (`runPlutusScript`), not a collection error.
pub(crate) fn collect_redeemer_context(
    tx: &Transaction,
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
    r: &ResolvedRedeemer,
    slot_config: &SlotConfig,
    tx_info_cache: &mut TxInfoCache,
    major_pv: u32,
) -> Result<(), PhaseTwoError> {
    match r.language {
        ScriptLanguage::PlutusV1 => {
            tx_info_cache.get_or_build_v1(tx, resolved, slot_config)?;
        }
        ScriptLanguage::PlutusV2 => {
            tx_info_cache.get_or_build_v2(tx, resolved, slot_config, major_pv)?;
        }
        ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => {
            tx_info_cache.get_or_build_v3(tx, resolved, slot_config, major_pv)?;
            purpose_to_script_info_v3(r, tx, resolved)?;
        }
    }
    Ok(())
}

/// Evaluate a single resolved redeemer against the supplied tx +
/// resolved-UTxO context. Returns the CEK outcome on success.
///
/// `cost_models` carries the per-Plutus-version flat cost-model arrays the
/// ledger lifted from the block's protocol parameters. When the array for
/// `r.language` is present and a byte-exact applier exists for that version,
/// the CEK machine is charged with the **on-chain** per-step + per-builtin
/// cost model (see [`crate::cost_apply`]); otherwise it falls back to the
/// latest reference model in `machine::cost` / `builtin::cost`. Matching the
/// on-chain model byte-exact is what makes `consumed` agree with cardano-node
/// — both for pass/fail classification and for the memory bound (the CEK
/// machine's only allocation limiter is the `ExBudget` memory dimension).
///
/// `tx_info_cache` amortizes the per-language `TxInfo` build across every
/// redeemer of a tx sharing that language (#838) — see [`TxInfoCache`]'s
/// doc comment. Callers processing a single tx's redeemers in a loop must
/// pass the *same* cache instance to every call.
///
/// Crate-internal only (called from [`crate::phase_two::eval_phase_two_raw`]
/// and this module's own tests) — not part of the public API surface, so
/// `TxInfoCache` can stay `pub(crate)` without a visibility mismatch.
#[allow(clippy::too_many_arguments)] // mirrors the aiken-uplc interface + the protocol-version/cache params
pub(crate) fn eval_resolved_redeemer(
    tx: &Transaction,
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
    r: &ResolvedRedeemer,
    slot_config: &SlotConfig,
    initial_budget: ExBudget,
    cost_models: Option<&CostModels>,
    major_pv: u32,
    tx_info_cache: &mut TxInfoCache,
) -> Result<RedeemerEvalOutcome, PhaseTwoError> {
    // Declared first, so it ends last: after the decoded program, the machine that ran it and
    // the value it returned.
    let _one_large_decode_at_a_time = crate::big_decode::Scope::enter();
    // 1. Decode script bytes → typed Term.
    //
    // #860.1: reject a script whose ledger language is not yet available at the
    // current protocol version BEFORE flat-decoding the blob, mirroring Haskell's
    // `ledgerLanguageIntroducedIn ll <= pv` pre-decode gate (a V3 script at PV<9, a
    // V2 at PV<7, a V1 at PV<5 is rejected without decode).
    crate::flat::term::validate_ledger_language_available(r.language, major_pv)?;

    // On-chain Plutus scripts (witness-set AND reference-script alike)
    // are CBOR-bytestring-wrapped flat: Haskell `deserialiseScript` =
    // `CBOR.decodeBytes >=> unflat` (#836). This is byte-verified
    // against REAL captured on-chain fixtures for both sources — see
    // [`decode_script_bytes_uncached`]'s doc comment for the evidence;
    // there is no legitimate raw-flat (unwrapped) input this decoder
    // should ever accept.
    let program = decode_script_bytes(&r.script_bytes, major_pv)?;
    // Availability / version validation (#821) runs unconditionally here,
    // regardless of whether `program` was a cache hit — see the module-level
    // note on `crate::flat::term::validate_program_availability` for why
    // this cannot be folded into `SCRIPT_DECODE_CACHE` (byte-keyed decode is
    // (language, pv)-independent; this validation is not).
    crate::flat::term::validate_program_availability(
        &program.term,
        &program.version,
        r.language,
        major_pv,
    )?;
    let version = program.version;
    let term = program.term;

    // 2. Build the per-version ScriptContext as Data.
    let ctx_data = build_script_context(tx_info_cache, tx, resolved, r, slot_config, major_pv)?;

    if std::env::var("DUGITE_DUMP_CTX").is_ok() {
        eprintln!(
            "=== CTX tag={:?} idx={} lang={:?} ===",
            r.tag, r.index, r.language
        );
        debug_dump_data(&ctx_data, 0);
    }

    // Debug aid: alongside the applied-program flat dump (below), write each
    // script argument as CBOR so it can be byte-diffed against the canonical
    // args produced by cardano-ledger's `collectPlutusScriptsWithContext`.
    if let Ok(dir) = std::env::var("DUGITE_DUMP_APPLIED_DIR") {
        let write_arg = |name: &str, data: &crate::data::Data| {
            let path = format!("{dir}/args-{:?}-{}-{name}.cbor", r.tag, r.index);
            match data.to_cbor() {
                Ok(bytes) => {
                    if let Err(e) = std::fs::write(&path, bytes) {
                        eprintln!("DUGITE_DUMP_APPLIED_DIR: write {path} failed: {e}");
                    }
                }
                Err(e) => eprintln!("DUGITE_DUMP_APPLIED_DIR: {name} to_cbor failed: {e}"),
            }
        };
        if let Some(datum) = r.datum.as_ref() {
            write_arg("datum", &plutus_data_to_data(datum));
        }
        write_arg("redeemer", &plutus_data_to_data(&r.redeemer_data));
        write_arg("ctx", &ctx_data);
    }

    // 3. Pre-apply the args. V3 takes one (ctx); V1/V2 takes three for
    //    a Spend redeemer (datum, redeemer, ctx) and two for
    //    Mint/Cert/Reward redeemers (redeemer, ctx) — the latter have
    //    no datum. Cf. Haskell `Plutus.V1.Ledger.Api`:
    //      * spending policy:  `\datum redeemer ctx -> ()`
    //      * minting policy / cert / reward script: `\redeemer ctx -> ()`
    let applied_term = match r.language {
        ScriptLanguage::PlutusV1 | ScriptLanguage::PlutusV2 => {
            use dugite_primitives::transaction::RedeemerTag;
            let redeemer_term = data_const_term(plutus_data_to_data(&r.redeemer_data));
            let ctx_term = data_const_term(ctx_data);
            match r.tag {
                RedeemerTag::Spend => {
                    let datum = r.datum.as_ref().ok_or_else(|| {
                        PhaseTwoError::Internal(
                            "eval_resolved_redeemer: V1/V2 spend redeemer missing datum"
                                .to_string(),
                        )
                    })?;
                    let datum_term = data_const_term(plutus_data_to_data(datum));
                    // script(datum)(redeemer)(ctx)
                    Term::App(
                        Rc::new(Term::App(
                            Rc::new(Term::App(Rc::new(term), Rc::new(datum_term))),
                            Rc::new(redeemer_term),
                        )),
                        Rc::new(ctx_term),
                    )
                }
                RedeemerTag::Mint | RedeemerTag::Cert | RedeemerTag::Reward => {
                    // script(redeemer)(ctx)
                    Term::App(
                        Rc::new(Term::App(Rc::new(term), Rc::new(redeemer_term))),
                        Rc::new(ctx_term),
                    )
                }
                RedeemerTag::Vote | RedeemerTag::Propose | RedeemerTag::Guarding => {
                    return Err(PhaseTwoError::Internal(format!(
                        "eval_resolved_redeemer: tag {:?} is not valid for V1/V2",
                        r.tag
                    )));
                }
            }
        }
        // V4 shares V3's single-arg calling convention (see
        // `ScriptLanguage`'s doc comment — V4 is V3 semantics under a
        // distinct language tag, upstream-verified).
        ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => {
            let ctx_term = data_const_term(ctx_data);
            Term::App(Rc::new(term), Rc::new(ctx_term))
        }
    };

    // Eager scope check (#823, oracle-confirmed). Mirrors Haskell's
    // `mkTermToEvaluate`, which runs `UPLC.checkScope` over the
    // fully-applied term BEFORE the CEK machine starts. A free de
    // Bruijn variable is a phase-2 (collateral-consuming) failure even
    // if the machine would never dynamically reach it — e.g. a free
    // var under an unforced `Delay`, or inside a lambda body that's
    // never applied. `?` converts `UplcError::FreeVariable` into
    // `PhaseTwoError::ScriptEvaluationFailed`, which
    // `is_script_evaluation_failure()` already classifies correctly.
    crate::scope_check::check_scope(&applied_term)?;

    // Debug aid (like DUGITE_DUMP_CTX above): dump the fully-applied
    // program as flat so it can be replayed through the reference CEK
    // (Haskell `uplc evaluate` — the authoritative one; a third-party
    // evaluator can corroborate but cannot settle a divergence, see #970)
    // when root-causing a budget/trace difference offline. Two modes:
    //  - `DUGITE_DUMP_APPLIED_DIR` alone: dump EVERY applied term (file name
    //    `applied-{tag}-{idx}.flat`, OVERWRITES per tag/index) — for single-tx
    //    offline repro.
    //  - `+ DUGITE_DUMP_FAILED_ONLY`: dump ONLY the applied terms whose CEK
    //    eval FAILS, each with a unique sequence number + a `.err` sidecar
    //    (`failed-{tag}-{idx}-{seq}.flat`). Lets a multi-tx ValidateAll sync
    //    capture exactly the diverging evals (e.g. #761 Bug 2 `appendByteString`)
    //    without thousands of overwritten dumps.
    static DUMP_FAIL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dump_dir = std::env::var("DUGITE_DUMP_APPLIED_DIR").ok();
    let dump_failed_only = std::env::var_os("DUGITE_DUMP_FAILED_ONLY").is_some();
    let mut applied_for_fail_dump: Option<Term> = None;
    if let Some(ref dir) = dump_dir {
        if dump_failed_only {
            applied_for_fail_dump = Some(applied_term.clone());
        } else {
            let prog = crate::program::Program {
                version: version.clone(),
                term: applied_term.clone(),
            };
            let path = format!("{dir}/applied-{:?}-{}.flat", r.tag, r.index);
            match prog.to_flat() {
                Ok(bytes) => match std::fs::write(&path, bytes) {
                    Ok(()) => eprintln!("DUGITE_DUMP_APPLIED_DIR: wrote {path}"),
                    Err(e) => eprintln!("DUGITE_DUMP_APPLIED_DIR: write {path} failed: {e}"),
                },
                Err(e) => eprintln!("DUGITE_DUMP_APPLIED_DIR: flat-encode failed: {e}"),
            }
        }
    }

    // 4. Run the CEK machine with budget tracking and trace capture.
    //
    // `trace_log` collects strings emitted by the `Trace` builtin during
    // script execution, in emission order. The Haskell reference surfaces
    // these in `ValidationFailure logs` and in `cardano-cli`'s
    // "Trace logs: ..." error output.  We populate `RedeemerEvalOutcome.logs`
    // so callers (dugite-ledger Phase-2 error path and the CLI EvalTx
    // response) can mirror that behaviour.
    let mut trace_log: Vec<String> = Vec::new();
    let (eval_result, consumed) = run_cek(
        applied_term,
        &version,
        r.language,
        major_pv,
        resolve_applied_costs(cost_models, r.language, major_pv),
        initial_budget,
        &mut trace_log,
    );
    // #761 Bug 2 capture: on a FAILED eval, dump the applied term with a
    // unique name + the error message (when DUGITE_DUMP_FAILED_ONLY is set).
    if let Err(ref err) = eval_result {
        if let (Some(dir), Some(term)) = (dump_dir.as_ref(), applied_for_fail_dump.take()) {
            let seq = DUMP_FAIL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let base = format!("{dir}/failed-{:?}-{}-{seq:04}", r.tag, r.index);
            if let Ok(bytes) = (crate::program::Program { version, term }).to_flat() {
                let _ = std::fs::write(format!("{base}.flat"), bytes);
            }
            let _ = std::fs::write(format!("{base}.err"), format!("{err}"));
            eprintln!("DUGITE_DUMP_FAILED_ONLY: wrote {base}.flat (err: {err})");
        }
    }
    let value = eval_result.map_err(|error| {
        // If any trace strings were emitted before the error, surface
        // them in the richer `ScriptEvaluationFailedWithLogs` variant
        // so callers can render "Trace logs: [...]" before the error
        // (matching Haskell `cardano-cli transaction submit` output).
        // When no traces were emitted, use the simpler variant to keep
        // the error message clean.
        if trace_log.is_empty() {
            PhaseTwoError::ScriptEvaluationFailed(error)
        } else {
            PhaseTwoError::ScriptEvaluationFailedWithLogs {
                error,
                logs: trace_log.clone(),
            }
        }
    })?;

    // 5. Classify the CEK result.
    //
    //    Reaching this point means `evaluate_with_budget` returned `Ok` —
    //    i.e. the CEK machine produced a value without raising
    //    `Term::Error`. The shape of that value matters by language:
    //
    //    * V3 (Conway): result MUST be `Const(Unit)`. Anything else
    //      (Lambda / Delay / non-Unit constant) is a phase-2 failure.
    //      Cf. Haskell `Plutus.V3.Ledger.Api.evaluateScriptCounting`.
    //    * V1 / V2: success = CEK didn't raise `Error`. The result may
    //      be a Lambda or Delay value — e.g. the canonical IOG
    //      `always-true-v1` vendored fixture
    //      (cborHex `4e4d01000033222220051200120011`) reduces to a
    //      `Delay(Lam(Var 1))` after the 3-arg pre-application, and
    //      cardano-node accepts it. Cf. Haskell `Plutus.V1.Ledger.Api`
    //      / `Plutus.V2.Ledger.Api.evaluateScriptCounting`, which
    //      only fail on `CekFailure`.
    //
    //    `result_term` is preserved for V3's shape check; for V1/V2 it
    //    is forced to `Term::Error` only when the CEK actually raised
    //    Error (which would already have surfaced as `Err` above, but
    //    we keep the down-conversion defensively).
    let result_term = match value {
        crate::machine::Value::Const(c) => Term::Const(c),
        _ => Term::Error,
    };

    if matches!(
        r.language,
        ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4
    ) && !matches!(&result_term, Term::Const(Constant::Unit))
    {
        // A V3/V4 script that evaluates to a non-Unit value is a SCRIPT
        // failure (the script ran to completion with the wrong result),
        // not a context error — it legitimises is_valid=false (#734). V4
        // shares this check with V3 (see `ScriptLanguage`'s doc comment).
        return Err(PhaseTwoError::ScriptEvaluationFailed(
            crate::UplcError::NonUnitReturn,
        ));
    }

    Ok(RedeemerEvalOutcome {
        consumed,
        returned_unit: matches!(&result_term, Term::Const(Constant::Unit)),
        logs: trace_log,
    })
}

/// Run the CEK machine on a fully prepared term under the already-resolved
/// cost model `applied` (see [`resolve_applied_costs`]; `None` = the reference
/// model, which only the redeemer path's legacy no-cost-model case uses); the
/// single place the production evaluation path builds its budget tracker and
/// `BuiltinSemanticsVariant`. Shared by [`eval_resolved_redeemer`] and the
/// gated entry points so they cannot drift. Taking the resolved costs, not the
/// raw model, means a caller that holds an `AppliedCosts` cannot be silently
/// run under the fallback. Returns the machine result and the budget consumed.
fn run_cek(
    term: Term,
    program_version: &(
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ),
    language: ScriptLanguage,
    major_pv: u32,
    applied: Option<crate::cost_apply::AppliedCosts>,
    initial_budget: ExBudget,
    trace_log: &mut Vec<String>,
) -> (Result<crate::machine::Value, UplcError>, ExBudget) {
    let mut tracker = match applied {
        Some(applied) => BudgetTracker::with_applied(initial_budget, applied),
        None => BudgetTracker::new(initial_budget),
    };
    // Select the Plutus `BuiltinSemanticsVariant` ONCE from the script's
    // language + the block's major protocol version. This governs the small
    // set of builtins whose RESULT changed across protocol versions — today
    // only `consByteString` (lenient `fromIntegral`/mod-256 for PlutusV1/V2 at
    // every PV; strict `Word8` range-check for PlutusV3). See
    // [`SemanticsVariant::for_script`].
    let variant = crate::builtin::semantics::SemanticsVariant::for_script(language, major_pv);
    // The caser (what `case` does on a constant scrutinee) is chosen apart
    // from the variant, from the protocol version and the program's declared
    // version: Haskell `toMachineParameters pv plcVersion` passes both to
    // `defaultCaserBuiltinFor` (plutus 1.71.0.0,
    // `plutus-ledger-api/src/PlutusLedgerApi/Common/Eval.hs` L134-148).
    let caser = crate::builtin::semantics::CaserBuiltin::for_program(major_pv, program_version);
    let result = evaluate_with_budget(term, &mut tracker, Some(trace_log), variant, caser);
    (result, tracker.consumed())
}

/// What the gated entry points return on success: the raw CEK value (the
/// caller reads it back to a term), the budget consumed and the trace log.
#[derive(Debug)]
pub struct ProgramEvalOutcome {
    pub value: crate::machine::Value,
    pub consumed: ExBudget,
    pub logs: Vec<String>,
}

/// Why [`eval_program_gated`] failed, split by pipeline stage so a caller can
/// tell a script that never became a runnable program from one that ran and
/// failed. `consumed` is what the machine had charged when it stopped.
#[derive(Debug)]
pub enum ProgramEvalError {
    /// Rejected before the machine started: language not yet available at
    /// this protocol version, flat/CBOR decode failure, or the
    /// protocol-version availability rules (builtin availability, `constr`/
    /// `case` needing program >= 1.1.0, van Rossem bounds).
    Decode(UplcError),
    /// The eager scope check ([`crate::scope_check::check_scope`]) found a
    /// free variable, which the ledger treats as a script failure.
    Scope(UplcError),
    /// The machine ran and failed (script error, builtin failure, budget
    /// exhausted, ...).
    Eval {
        error: UplcError,
        consumed: ExBudget,
    },
    /// The cost model for `language` was missing or could not be applied, so
    /// the machine would have run under the reference-model FALLBACK rather
    /// than the on-chain model. Refused here: a conformance caller must never
    /// be scored against a model it did not ask for.
    CostModelUnavailable,
}

/// The production, protocol-version- and language-gated evaluation of a
/// stand-alone program (no transaction, no script context, no argument
/// application), for callers that hold a program and a cost model but no
/// transaction: the node-diversity `uplc-conformance` runner.
///
/// **Not for production callers, hence behind the `parser` feature.** It takes
/// a [`Program`] that did NOT come through the flat decoder (the runner parses
/// text for vectors flat cannot carry), so the decoder's own checks never ran.
/// On-chain script bytes must go through [`eval_script_bytes_gated`].
///
/// It performs exactly the per-script steps of [`eval_resolved_redeemer`], in
/// the same order, through the same helpers: the ledger-language gate
/// ([`crate::flat::term::validate_ledger_language_available`]), the
/// protocol-version availability rules
/// ([`crate::flat::term::validate_program_availability`]), the eager scope
/// check, then [`run_cek`] under the on-chain cost model (resolved FIRST, so a
/// vector with no usable model is refused before anything else scores it). It omits only what
/// needs a transaction: building and applying the `ScriptContext`, and the
/// V3 "must return unit" classification of that applied result.
///
/// `program` is the decoded script; a caller holding on-chain script bytes
/// decodes them with [`eval_script_bytes_gated`], which adds the CBOR/flat
/// decode in front of the same path.
#[cfg(feature = "parser")]
pub fn eval_program_gated(
    program: Program,
    language: ScriptLanguage,
    major_pv: u32,
    cost_models: &CostModels,
    initial_budget: ExBudget,
) -> Result<ProgramEvalOutcome, ProgramEvalError> {
    let applied = require_applied_costs(cost_models, language, major_pv)?;
    crate::flat::term::validate_ledger_language_available(language, major_pv)
        .map_err(ProgramEvalError::Decode)?;
    let large_decode = crate::big_decode::Scope::enter();
    prepare_decoded_program(program, language, major_pv, applied, large_decode)?.run(initial_budget)
}

/// The on-chain cost model for `(language, major_pv)`, or
/// [`ProgramEvalError::CostModelUnavailable`]: the gated entry points never
/// run under the reference-model fallback.
fn require_applied_costs(
    cost_models: &CostModels,
    language: ScriptLanguage,
    major_pv: u32,
) -> Result<crate::cost_apply::AppliedCosts, ProgramEvalError> {
    resolve_applied_costs(Some(cost_models), language, major_pv)
        .ok_or(ProgramEvalError::CostModelUnavailable)
}

/// Gated evaluation starting from on-chain script bytes: the
/// CBOR-bytestring-wrapped flat that `deserialiseScript` takes. The cost model
/// is resolved first; the language gate runs BEFORE the decode, as in
/// [`eval_resolved_redeemer`].
///
/// This is [`prepare_script_bytes_gated`] followed by [`PreparedScript::run`]:
/// the two halves are the only implementation, so a caller that times them
/// apart (the node-diversity `uplc-turbo` runner) measures the same path.
pub fn eval_script_bytes_gated(
    script_bytes: &[u8],
    language: ScriptLanguage,
    major_pv: u32,
    cost_models: &CostModels,
    initial_budget: ExBudget,
) -> Result<ProgramEvalOutcome, ProgramEvalError> {
    prepare_script_bytes_gated(script_bytes, language, major_pv, cost_models)?.run(initial_budget)
}

/// A script that has passed every step of [`eval_script_bytes_gated`] that
/// precedes the CEK run (cost-model resolution, language gate, CBOR/flat
/// decode, availability rules, scope check) and is ready to run.
///
/// Splitting preparation from the run lets a benchmark time the machine alone.
/// `Clone` is cheap for the term (it is `Rc`-shared) and lets a caller take a
/// fresh copy per run outside its timer, as [`PreparedScript::run`] consumes it.
#[derive(Debug, Clone)]
pub struct PreparedScript {
    program: Program,
    language: ScriptLanguage,
    major_pv: u32,
    applied: crate::cost_apply::AppliedCosts,
    /// Ends when the script has run or is dropped unrun (see [`crate::big_decode`]). Opened
    /// before the decode.
    large_decode: crate::big_decode::Scope,
}

/// Everything [`eval_script_bytes_gated`] does before the CEK run, in the same
/// order (cost model, language gate, decode, availability, scope check).
pub fn prepare_script_bytes_gated(
    script_bytes: &[u8],
    language: ScriptLanguage,
    major_pv: u32,
    cost_models: &CostModels,
) -> Result<PreparedScript, ProgramEvalError> {
    let applied = require_applied_costs(cost_models, language, major_pv)?;
    crate::flat::term::validate_ledger_language_available(language, major_pv)
        .map_err(ProgramEvalError::Decode)?;
    let large_decode = crate::big_decode::Scope::enter();
    let program = match decode_script_bytes(script_bytes, major_pv) {
        Ok(p) => p,
        Err(PhaseTwoError::ScriptEvaluationFailed(e)) => return Err(ProgramEvalError::Decode(e)),
        Err(other) => {
            return Err(ProgramEvalError::Decode(UplcError::Internal(
                other.to_string(),
            )))
        }
    };
    prepare_decoded_program(program, language, major_pv, applied, large_decode)
}

impl PreparedScript {
    /// Run the CEK machine under the prepared cost model: the single
    /// [`run_cek`] call every gated entry point ends in.
    pub fn run(self, initial_budget: ExBudget) -> Result<ProgramEvalOutcome, ProgramEvalError> {
        // Ends after the machine below has dropped the program's term.
        let _one_large_decode_at_a_time = self.large_decode;
        let mut logs = Vec::new();
        let (result, consumed) = run_cek(
            self.program.term,
            &self.program.version,
            self.language,
            self.major_pv,
            Some(self.applied),
            initial_budget,
            &mut logs,
        );
        match result {
            Ok(value) => Ok(ProgramEvalOutcome {
                value,
                consumed,
                logs,
            }),
            Err(error) => Err(ProgramEvalError::Eval { error, consumed }),
        }
    }
}

fn prepare_decoded_program(
    program: Program,
    language: ScriptLanguage,
    major_pv: u32,
    applied: crate::cost_apply::AppliedCosts,
    large_decode: crate::big_decode::Scope,
) -> Result<PreparedScript, ProgramEvalError> {
    crate::flat::term::validate_program_availability(
        &program.term,
        &program.version,
        language,
        major_pv,
    )
    .map_err(ProgramEvalError::Decode)?;
    crate::scope_check::check_scope(&program.term).map_err(ProgramEvalError::Scope)?;
    Ok(PreparedScript {
        program,
        language,
        major_pv,
        applied,
        large_decode,
    })
}

/// Convert a [`crate::data::Data`] into the term that pre-application
/// will pass into the script.
fn data_const_term(d: crate::data::Data) -> Term {
    Term::Const(Constant::Data(std::rc::Rc::new(d)))
}

/// Resolve the on-chain cost model for `language` into a fully-applied
/// [`crate::cost_apply::AppliedCosts`]. Returns `None` (→ fall back to the
/// latest reference model) ONLY when no array was supplied at all for that
/// version (`cost_models` map has no entry) — the ledger-side
/// `NoCostModel`/`CollectErrors` phase-1 rejection for an in-use language
/// with no cost model belongs one layer up in `dugite-ledger`; this
/// function's `None` here is a defensive fallback, not the correct
/// consensus behavior for that case (tracked as a known gap, #826 item 3).
///
/// A wrong-length array is NEVER a `None`/fallback case: `apply_v1/v2/v3`
/// pad/truncate per `pad_or_truncate` (#826) and therefore only return
/// `Err` for a genuine internal `UnsupportedShape` (a coding bug, not a
/// data-quality issue) — the `Err` arms below exist purely as
/// defense-in-depth and should be unreachable in practice.
fn resolve_applied_costs(
    cost_models: Option<&CostModels>,
    language: ScriptLanguage,
    major_pv: u32,
) -> Option<crate::cost_apply::AppliedCosts> {
    let cm = cost_models?;
    match language {
        ScriptLanguage::PlutusV1 => {
            let params = cm.plutus_v1.as_deref()?;
            match crate::cost_apply::apply_v1(params, major_pv) {
                Ok(applied) => Some(applied),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "PlutusV1 cost model could not be applied; \
                         falling back to reference model"
                    );
                    None
                }
            }
        }
        ScriptLanguage::PlutusV2 => {
            let params = cm.plutus_v2.as_deref()?;
            match crate::cost_apply::apply_v2(params, major_pv) {
                Ok(applied) => Some(applied),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "PlutusV2 cost model could not be applied; \
                         falling back to reference model"
                    );
                    None
                }
            }
        }
        ScriptLanguage::PlutusV3 => {
            let params = cm.plutus_v3.as_deref()?;
            match crate::cost_apply::apply_v3(params, major_pv) {
                Ok(applied) => Some(applied),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "PlutusV3 cost model could not be applied; \
                         falling back to reference model"
                    );
                    None
                }
            }
        }
        // PlutusV4 (Dijkstra): read the wire-slot-3 array but apply it
        // through the SAME `apply_v3` walk. Oracle-verified —
        // `IntersectMBO/cardano-ledger`'s `PlutusV4` `Language` instance
        // literally aliases `mkEvaluationContext lang PlutusV4 =
        // PV3.mkEvaluationContext` and `plutusVXParamNames PlutusV4 =
        // P.showParamName <$> [minBound .. maxBound :: PV3.ParamName]` — V4
        // has no `ParamName` list of its own, so V3's flat-array layout IS
        // V4's. See `ScriptLanguage`'s doc comment for the full citation.
        ScriptLanguage::PlutusV4 => {
            let params = cm.plutus_v4.as_deref()?;
            match crate::cost_apply::apply_v3(params, major_pv) {
                Ok(applied) => Some(applied),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "PlutusV4 cost model could not be applied; \
                         falling back to reference model"
                    );
                    None
                }
            }
        }
    }
}

// Per-thread memoization of `script-bytes -> decoded Program`.
//
// Flat decoding (`flat::term::decode_term_inner`) is the single dominant
// apply-path cost on Plutus-dense mainnet blocks (profiling: ~1350/16800
// apply samples, allocation-bound), and the same popular validators recur
// across thousands of transactions — each carrying the full script in its
// witness. Decoding is a *pure, deterministic* function of the bytes, so
// memoizing it changes nothing observable (the `apply_bench` regression
// fingerprint must stay identical). Keyed by the exact input bytes, so there
// is no weak-hash collision risk. `Rc<Term>`-based `Program` is not `Send`,
// hence a `thread_local` cache (each apply/rayon thread keeps its own).
thread_local! {
    /// Index 0: decoded with no constant-type bound (protocol versions below
    /// 11); index 1: decoded with `mbHeader = 32` (PV >= 11), which refuses
    /// some scripts the first accepts, so the two never share an entry.
    static SCRIPT_DECODE_CACHE: std::cell::RefCell<[DecodeCache; 2]> =
        std::cell::RefCell::new([DecodeCache::default(), DecodeCache::default()]);
}

/// One class of [`SCRIPT_DECODE_CACHE`]: the decoded programs, and the heap
/// bytes they hold (everything [`crate::retained::program_retained_bytes`]
/// finds in them, the script bytes that key them, and their map slots).
#[derive(Default)]
struct DecodeCache {
    /// Each program with the bytes it is weighed at (see [`DecodeCache::insert`]).
    programs: std::collections::HashMap<Vec<u8>, (Program, usize)>,
    /// The sum of the weights in `programs`.
    decoded_bytes: usize,
}

impl DecodeCache {
    /// Keep `program`, weighed at `weight` bytes. If that would take the class
    /// past [`SCRIPT_DECODE_CACHE_CAP`] entries or
    /// [`SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES`], first drop entries until it
    /// is an eighth below both bounds.
    ///
    /// Which entries are dropped is the map's iteration order, so arbitrary.
    /// Dropping only some of them, rather than clearing the class, matters for
    /// a working set larger than the class: then the scripts cycle, and after
    /// a clear every one of them misses again. Measured with 200 distinct real
    /// validators cycled five times, clearing gave 0.5% hits and dropping an
    /// eighth gives about 66% (80% is the most five rounds allow).
    ///
    /// An entry heavier than the whole class budget is not kept at all, so the
    /// bound holds whatever the largest script a transaction can carry.
    fn insert(&mut self, bytes: &[u8], program: Program, weight: usize) {
        if weight > SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES {
            return;
        }
        if self.programs.len() >= SCRIPT_DECODE_CACHE_CAP
            || self.decoded_bytes.saturating_add(weight) > SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES
        {
            let max_len = SCRIPT_DECODE_CACHE_CAP - SCRIPT_DECODE_CACHE_CAP / 8;
            let max_bytes = (SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES
                - SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES / 8)
                .saturating_sub(weight);
            let mut len = self.programs.len();
            let mut held = self.decoded_bytes;
            self.programs.retain(|_, (_, w)| {
                if len > max_len || held > max_bytes {
                    len -= 1;
                    held -= *w;
                    false
                } else {
                    true
                }
            });
            self.decoded_bytes = held;
        }
        self.decoded_bytes += weight;
        self.programs.insert(bytes.to_vec(), (program, weight));
    }
}

/// Bound on distinct cached scripts per thread (popular mainnet validators
/// number in the hundreds; the cap is a memory backstop, not a working-set
/// limit). On overflow some entries are dropped (see [`DecodeCache::insert`]).
const SCRIPT_DECODE_CACHE_CAP: usize = 4096;

/// A decode whose constants hold more than this many heap bytes (as
/// [`crate::retained::retained_bytes`] measures them) is not kept. The bound applies to one script, in one cache class
/// (PV < 11 or PV >= 11), on one thread: the cache is per thread.
///
/// Before PV11 plutus bounds neither the size of a constant's type nor how
/// deeply its values nest, so a few KiB of script can decode to hundreds of
/// MiB of constants (`list (pair^d bool)` builds `n * d` nodes from about
/// `20 d + 2 n` bits). The ledger keeps such a value no longer than the
/// transaction (`isValidPlutus v = isValidPlutusRunnable .
/// decodePlutusRunnable v`, memoised only in the per-transaction
/// `plutusScriptsCache` of `validateScriptsWellFormedTxOuts`); a cache that
/// kept it would hold the peak for the life of the thread. The real
/// scripts the cache exists for carry constants of a few KiB, so this is
/// two orders of magnitude above them. Not caching changes no verdict: the
/// script is simply decoded again where it is next needed.
const SCRIPT_DECODE_CACHE_ENTRY_MAX_CONSTANT_BYTES: usize = 1024 * 1024;

/// Bound on the heap bytes one class of the cache holds, per thread: all that
/// every entry's decoded program holds, measured by walking it
/// ([`crate::retained::program_retained_bytes`]: term nodes, constants, types,
/// `data` trees, integer digits, vector capacities), plus its key bytes and map
/// slot (every thread has its own cache, so the process-wide total is this times
/// the classes times the threads). On overflow some entries are dropped, as
/// when the count cap is reached (see [`DecodeCache::insert`]).
///
/// Term nodes are counted here but not in the per-entry bound
/// [`SCRIPT_DECODE_CACHE_ENTRY_MAX_CONSTANT_BYTES`]. A term node costs a fixed
/// minimum of script bits, so the terms of a script are at most a fixed
/// multiple of its size, and real validators already sit near that multiple:
/// a per-entry limit on terms that let real validators through would refuse
/// nothing. None is needed: this budget bounds what any number of entries
/// keep, and an entry heavier than the whole budget is not kept at all.
///
/// The size: 64 MiB holds about 170 real validators of the fixtures' sizes.
/// The bound is per thread and every thread that validates has its own cache
/// (the tokio workers that admit transactions, the block-apply thread, the
/// phase-2 pools), so the process can hold this many times over; doubling it
/// doubles that worst case.
const SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;

/// Decode the script bytes the wire / reference-input provides.
///
/// On-chain Plutus scripts are CBOR-bytestring-wrapped flat, for BOTH
/// witness-set entries AND reference scripts (#836): Haskell
/// `deserialiseScript` = `CBOR.decodeBytes >=> unflat` applies uniformly
/// regardless of where the script bytes are attached. This is verified
/// byte-for-byte against real captured on-chain fixtures
/// (`crates/dugite-uplc/tests/fixtures/phase2_onchain/*.json`) for
/// BOTH sources: every sampled witness script AND every sampled
/// `script_ref` payload (as produced by
/// `dugite_serialization::decode_transaction_output`'s `read_script_ref`)
/// fails `Program::from_flat` and succeeds `Program::from_cbor` — there
/// is no legitimate raw-flat (unwrapped) input this decoder should ever
/// accept, so the prior first-byte heuristic (and an earlier revision of
/// this fix that special-cased reference scripts as pre-unwrapped, based
/// on an unverified assumption) are both wrong. A malformed/garbage
/// input is a script-evaluation failure in Haskell (`PlutusFailure` on
/// deserialisation), not a collection error — it legitimises
/// `is_valid=false` (#734).
///
/// The decode is memoized per thread (see [`SCRIPT_DECODE_CACHE`]) — a pure
/// performance optimisation that does not change the decoded program. A decode
/// whose constants hold more than
/// [`SCRIPT_DECODE_CACHE_ENTRY_MAX_CONSTANT_BYTES`] is returned but not kept,
/// and each class of the cache holds at most
/// [`SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES`] of decoded programs in total.
fn decode_script_bytes(bytes: &[u8], major_pv: u32) -> Result<Program, PhaseTwoError> {
    let class = usize::from(major_pv >= crate::flat::term::VAN_ROSSEM_PV);
    if let Some(prog) =
        SCRIPT_DECODE_CACHE.with(|c| c.borrow()[class].programs.get(bytes).map(|e| e.0.clone()))
    {
        return Ok(prog);
    }
    let (prog, weight) = decode_script_bytes_uncached(bytes, major_pv)?;
    if weight.constant_bytes > SCRIPT_DECODE_CACHE_ENTRY_MAX_CONSTANT_BYTES {
        return Ok(prog);
    }
    // The entry also holds its key bytes and its slot in the map.
    let entry_bytes = weight
        .total()
        .saturating_add(bytes.len())
        .saturating_add(std::mem::size_of::<(Vec<u8>, (Program, usize))>());
    SCRIPT_DECODE_CACHE.with(|c| c.borrow_mut()[class].insert(bytes, prog.clone(), entry_bytes));
    Ok(prog)
}

/// The uncached decode (the actual CBOR-then-flat deserialization). See
/// [`decode_script_bytes`]'s doc comment for the on-chain-verified
/// rationale for always requiring the CBOR-bytestring wrapper.
///
/// Also returns the heap the decoded program holds
/// ([`crate::retained::retained_bytes`]).
fn decode_script_bytes_uncached(
    bytes: &[u8],
    major_pv: u32,
) -> Result<(Program, crate::retained::DecodeWeight), PhaseTwoError> {
    crate::big_decode::begin_decode();
    let program = Program::from_cbor_for_pv(bytes, Some(major_pv))
        .map_err(PhaseTwoError::ScriptEvaluationFailed)?;
    let weight = crate::retained::program_retained_bytes(&program);
    Ok((program, weight))
}

/// Phase-1 well-formedness of a Plutus script: is `bytes` accepted by
/// `deserialiseScript ll pv`? Called by the ledger's `MalformedScriptWitnesses`
/// and `MalformedReferenceScripts` checks (Haskell `validScript` →
/// `isValidPlutus` → `decodePlutusRunnable pv` → `deserialiseScript`).
///
/// `IntersectMBO/plutus` @ `1.71.0.0` (cardano-node 11.2.x),
/// `plutus-ledger-api/src/PlutusLedgerApi/Common/SerialisedScript.hs`
/// L244-274 (`deserialiseScript`, "Called inside phase-1 validation"):
///
/// ```haskell
/// (remderBS, dScript) <- deserialiseSScript sScript   -- scriptCBORDecoder ll pv
/// when (ll /= PlutusV1 && ll /= PlutusV2 && remderBS /= mempty) $
///   throwing _ScriptDecodeError $ RemainderError remderBS
/// ```
///
/// and `scriptCBORDecoder` (L195-239) runs `checkConstant` (type size
/// `<= mbHeader`), `checkBuiltin` (`builtinsAvailableIn ll pv`) and
/// `checkConstr` (`<= mbConstr`) inside the flat decoder, plus `decodeTerm`'s
/// 1.1.0 gate for `constr`/`case`. All of that is
/// [`crate::flat::term::validate_program_decoder_rules`].
///
/// Deliberately NOT checked, because `deserialiseScript` does not: the program
/// version (`plcVersionsAvailableIn`, a phase-2 check in `mkTermToEvaluate`).
/// Mainnet holds PlutusV2 reference scripts declaring 1.1.0 that were created
/// at PV10, where 1.1.0 is unavailable for V2; Haskell accepted them.
///
/// The ledger-language-introduced-in gate (`ledgerLanguageIntroducedIn ll <=
/// pv`) is NOT applied here; it is the caller's. dugite-ledger gates V1 (PV5),
/// V2 (PV7) and V3 (PV9) itself, but NOT PlutusV4 correctly: it refuses V4
/// below PV11, while Haskell's PlutusV4 introduction is dijkstraPV = 12 and
/// Conway refuses V4. That is a known gap (#1253), not fixed here. The V4
/// builtin table mirrors V3's, as Haskell decodes V4 with `PV3.deserialiseScript`.
///
/// The decoded program is memoised in [`SCRIPT_DECODE_CACHE`], so the phase-2
/// evaluation of the same script does not decode it again, unless its constants
/// are too large to keep (see [`decode_script_bytes`]).
pub fn validate_script_well_formed(
    bytes: &[u8],
    language: ScriptLanguage,
    major_pv: u32,
) -> Result<(), UplcError> {
    // Declared first, so it ends after the decoded program.
    let _one_large_decode_at_a_time = crate::big_decode::Scope::enter();
    let program = decode_script_bytes(bytes, major_pv).map_err(|e| match e {
        PhaseTwoError::ScriptEvaluationFailed(inner) => inner,
        other => UplcError::FlatDecode(other.to_string()),
    })?;
    crate::flat::term::validate_program_decoder_rules(
        &program.term,
        &program.version,
        language,
        major_pv,
    )?;
    // `RemainderError`: V3 and later refuse bytes after the CBOR bytestring
    // that wraps the flat program; V1 and V2 ignore them.
    if matches!(
        language,
        ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4
    ) {
        let mut d = minicbor::Decoder::new(bytes);
        d.bytes()
            .map_err(|e| UplcError::FlatDecode(format!("CBOR-bytes wrapper: {e}")))?;
        let remainder = bytes.len().saturating_sub(d.position());
        if remainder != 0 {
            return Err(UplcError::FlatDecode(format!(
                "RemainderError: {remainder} byte(s) after the CBOR-wrapped script"
            )));
        }
    }
    Ok(())
}

fn debug_dump_data(d: &crate::data::Data, depth: usize) {
    use crate::data::Data;
    let pad = "  ".repeat(depth);
    match d {
        Data::Constr(tag, args) => {
            eprintln!("{pad}Constr {tag} [{}]", args.len());
            for a in args {
                debug_dump_data(a, depth + 1);
            }
        }
        Data::Map(kvs) => {
            eprintln!("{pad}Map [{}]", kvs.len());
            for (k, v) in kvs {
                eprintln!("{pad} k:");
                debug_dump_data(k, depth + 2);
                eprintln!("{pad} v:");
                debug_dump_data(v, depth + 2);
            }
        }
        Data::List(xs) => {
            eprintln!("{pad}List [{}]", xs.len());
            for x in xs {
                debug_dump_data(x, depth + 1);
            }
        }
        Data::I(n) => eprintln!("{pad}I {n}"),
        Data::B(b) => {
            let h = hex::encode(b);
            eprintln!(
                "{pad}B(len={}) {}",
                b.len(),
                if h.len() > 24 { &h[..24] } else { &h }
            );
        }
    }
}

/// Build the per-version `ScriptContext` as a `Data` value.
///
/// `tx_info_cache` supplies the (lazily-built, `Rc`-shared) per-language
/// `TxInfo` — see [`TxInfoCache`]'s doc comment (#838). This function no
/// longer calls `populate_tx_info_v1/v2/v3` directly: doing so per redeemer
/// re-ran a full `resolve_redeemers` pass over the whole tx on every call.
fn build_script_context(
    tx_info_cache: &mut TxInfoCache,
    tx: &Transaction,
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
    r: &ResolvedRedeemer,
    slot_config: &SlotConfig,
    major_pv: u32,
) -> Result<crate::data::Data, PhaseTwoError> {
    // The validity-range upper-bound closure in the V1/V2 ScriptContext is
    // era-gated (#772): Conway+ (PV ≥ 9) makes a finite upper bound exclusive
    // (`strictUpperBound`), while Alonzo/Babbage keep a ttl-only finite upper
    // bound inclusive (`PV1.to`). See `PosixTimeRange::to_data`.
    let conway_or_later = major_pv >= 9;
    match r.language {
        ScriptLanguage::PlutusV1 => {
            let tx_info = tx_info_cache.get_or_build_v1(tx, resolved, slot_config)?;
            let ctx = ScriptContextV1 {
                tx_info,
                purpose: r.purpose.clone(),
            };
            Ok(ctx.to_data(conway_or_later))
        }
        ScriptLanguage::PlutusV2 => {
            let tx_info = tx_info_cache.get_or_build_v2(tx, resolved, slot_config, major_pv)?;
            let ctx = ScriptContextV2 {
                tx_info,
                purpose: r.purpose.clone(),
            };
            Ok(ctx.to_data(conway_or_later))
        }
        // V4 reuses the V3 `TxInfo`/`ScriptContext`/`ScriptInfo` builder
        // wholesale — oracle-verified: cardano-ledger's `PlutusArgs
        // 'PlutusV4 = PlutusV4Args { unPlutusV4Args :: PV3.ScriptContext }`
        // wraps the exact same V3-shaped `ScriptContext` Data value (see
        // `ScriptLanguage`'s doc comment). Sharing `tx_info_cache`'s `v3`
        // slot here is also correct, not just convenient: a tx mixing V3
        // and V4 redeemers observes the identical `TxInfo`.
        ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => {
            let tx_info = tx_info_cache.get_or_build_v3(tx, resolved, slot_config, major_pv)?;
            // V3 builds a `ScriptInfo` from the purpose + (for spend)
            // the resolved inline/witness datum.
            let script_info = purpose_to_script_info_v3(r, tx, resolved)?;
            let redeemer_data = plutus_data_to_data(&r.redeemer_data);
            let ctx = ScriptContextV3 {
                tx_info,
                redeemer: redeemer_data,
                script_info,
            };
            Ok(ctx.to_data())
        }
    }
}

/// Lift a [`ScriptPurpose`] into a V3 [`ScriptInfo`]. The two enums
/// share constructors for Minting / Rewarding / Certifying / Voting
/// / Proposing — Spending differs (V3 inlines the datum reference).
///
/// For `Spending`, the inline `Option<Datum>` is resolved per
/// `Cardano.Ledger.Conway.TxInfo.toPlutusV3Args` /
/// `scriptPurposeToScriptInfo`:
///
/// ```haskell
/// PV3.Spending txIn ->
///   PV3.SpendingScript txIn maybeSpendingData
///   where
///     maybeSpendingData = transDatum <$> getBabbageSpendingDatum utxo tx sp
///     transDatum = PV2.Datum . dataToBuiltinData . getPlutusData
/// ```
///
/// `getPlutusData` strips the ledger `MemoBytes`, so the resulting
/// `Data` is the **canonical structural** translation
/// (`plutus_data_to_data`) — never the verbatim wire bytes.
fn purpose_to_script_info_v3(
    r: &ResolvedRedeemer,
    tx: &Transaction,
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
) -> Result<ScriptInfo, PhaseTwoError> {
    Ok(match &r.purpose {
        ScriptPurpose::Minting(h) => ScriptInfo::Minting(*h),
        ScriptPurpose::Spending(out_ref) => {
            // Resolve the spent output and run `getBabbageSpendingDatum`
            // (inline datum first, then datum-hash witness lookup, else
            // `Nothing`). `Nothing` is a VALID state for V3 — only the
            // V1/V2 path treats a missing spending datum as a hard error.
            let datum = resolved
                .iter()
                .find(|(i, _, _)| {
                    i.transaction_id.0 == out_ref.tx_id && i.index as u64 == out_ref.idx
                })
                .and_then(|(_, spent_out, _)| {
                    crate::redeemer_resolve::resolve_spend_datum_v3(tx, spent_out).transpose()
                })
                .transpose()?
                // `transDatum = PV2.Datum . dataToBuiltinData . getPlutusData`
                // — canonical structural Data, MemoBytes stripped.
                .map(|d| plutus_data_to_data(&d));
            ScriptInfo::Spending {
                out_ref: TxOutRef {
                    tx_id: out_ref.tx_id,
                    idx: out_ref.idx,
                },
                datum,
            }
        }
        ScriptPurpose::Rewarding(c) => ScriptInfo::Rewarding(c.clone()),
        ScriptPurpose::Certifying(idx, c) => ScriptInfo::Certifying(*idx, c.clone()),
        ScriptPurpose::Voting(v) => ScriptInfo::Voting(v.clone()),
        ScriptPurpose::Proposing(idx, p) => ScriptInfo::Proposing(*idx, p.clone()),
        // Dijkstra `DijkstraGuarding(ScriptHash)` — Sum 6.
        // Issue #475 Phase 3.5.
        ScriptPurpose::Guarding(h) => ScriptInfo::Guarding(*h),
    })
}

// The `UplcError` import keeps the script-eval-failure path's
// `From<UplcError>` impl on PhaseTwoError reachable through the
// public API; suppress the unused-import warning that the trait
// import alone otherwise triggers.
#[allow(dead_code)]
fn _force_uplc_error_in_scope() -> Option<UplcError> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::Data;
    use crate::term::{Constant, Term};
    use num_bigint::{BigInt, BigUint};

    /// Test-only ergonomic constructor for a `Program` version triple
    /// (`BigUint`-typed since #842's residual arbitrary-precision fix).
    fn ver(major: u64, minor: u64, patch: u64) -> (BigUint, BigUint, BigUint) {
        (
            BigUint::from(major),
            BigUint::from(minor),
            BigUint::from(patch),
        )
    }

    fn slot_cfg() -> SlotConfig {
        SlotConfig {
            network_start_unix_seconds: 1_666_656_000,
            slot_zero_offset: 0,
            slot_length_ms: 1_000,
            safe_zone_horizon_slot: None,
        }
    }

    #[test]
    fn data_const_term_wraps_correctly() {
        let d = Data::I(BigInt::from(7));
        let t = data_const_term(d.clone());
        assert!(matches!(t, Term::Const(Constant::Data(_))));
    }

    #[test]
    fn decode_script_bytes_rejects_garbage() {
        // Pure garbage — not a valid CBOR byte-string wrapper.
        // Undecodable SCRIPT bytes are a script-evaluation failure
        // (Haskell PlutusFailure), not a collection error (#734).
        let err = decode_script_bytes(&[0xfe, 0xfe, 0xfe], 10).unwrap_err();
        assert!(matches!(err, PhaseTwoError::ScriptEvaluationFailed(_)));
        assert!(err.is_script_evaluation_failure());
    }

    /// `(program 1.0.0 (con (list (pair^d bool)) [..n elements..]))` as
    /// CBOR-wrapped flat. The innermost pair's other side, and the other side
    /// of every pair above it, is `unit`, so only the bool leaf differs and
    /// each element is `d + 1` nodes of its own (the plutus `list (pair^d
    /// bool)` shape that cannot share). `n` doubles as a distinguisher.
    fn list_of_bool_pairs(d: usize, n: usize) -> Vec<u8> {
        use crate::flat::bits::BitWriter;
        let mut atoms = vec![7u8, 5];
        atoms.extend(std::iter::repeat_n([7u8, 7, 6], d).flatten());
        atoms.push(4); // the bool leaf
        atoms.extend(std::iter::repeat_n(3u8, d)); // unit on the other side
        let mut w = BitWriter::new();
        for v in [1u32, 0, 0] {
            w.write_natural_biguint(&v.into()).expect("version");
        }
        w.write_bits8(4, 4).expect("term tag: constant");
        for &a in &atoms {
            w.write_bit(true);
            w.write_bits8(a, 4).expect("atom");
        }
        w.write_bit(false);
        for i in 0..n {
            w.write_bit(true);
            w.write_bit(i % 2 == 0);
        }
        w.write_bit(false);
        let flat = w.finish();
        let mut out = Vec::new();
        minicbor::Encoder::new(&mut out).bytes(&flat).expect("cbor");
        out
    }

    /// `(program 1.0.0 (con <wrapper> unit [n elements]))` as CBOR-wrapped flat
    /// where `wrapper` is the type atoms before `unit` (list: 7,5; array: 7,12).
    /// Every element is the one shared unit value, but each element is still its
    /// own `Constant` in the vector, one bit of script per element.
    fn all_unit_sequence(wrapper: [u8; 2], n: usize) -> Vec<u8> {
        use crate::flat::bits::BitWriter;
        let mut w = BitWriter::new();
        for v in [1u32, 0, 0] {
            w.write_natural_biguint(&v.into()).expect("version");
        }
        w.write_bits8(4, 4).expect("term tag: constant");
        for a in [wrapper[0], wrapper[1], 3] {
            w.write_bit(true);
            w.write_bits8(a, 4).expect("atom");
        }
        w.write_bit(false);
        for _ in 0..n {
            w.write_bit(true);
        }
        w.write_bit(false);
        let flat = w.finish();
        let mut out = Vec::new();
        minicbor::Encoder::new(&mut out).bytes(&flat).expect("cbor");
        out
    }

    /// A list or array of `unit` is the cheapest shape per bit: one bit per
    /// element, a `Constant` in the vector for each. Only the per-element
    /// weight in `decode_elements` accounts for it, so this pins that a large
    /// one is not retained (at PV10 and PV11: `list unit` is within `mbHeader`).
    #[test]
    fn decode_cache_does_not_keep_a_large_all_unit_list_or_array() {
        for (what, wrapper) in [("list", [7u8, 5]), ("array", [7u8, 12])] {
            // 60,000 elements from about 7.5 KB of script.
            let bytes = all_unit_sequence(wrapper, 60_000);
            assert!(bytes.len() < 8_000, "{what}: {} bytes", bytes.len());
            for (class, pv) in [(0usize, 10u32), (1, 11)] {
                decode_script_bytes(&bytes, pv).unwrap_or_else(|e| panic!("{what} PV{pv}: {e:?}"));
                assert!(
                    !is_cached(class, &bytes),
                    "{what} of 60,000 unit elements must not be retained at PV{pv}"
                );
            }
        }
        // and a short one is kept
        let small = all_unit_sequence([7, 5], 100);
        decode_script_bytes(&small, 10).expect("decodes");
        assert!(is_cached(0, &small));
    }

    fn decode_cache_class(class: usize) -> (usize, usize) {
        SCRIPT_DECODE_CACHE.with(|c| {
            let c = c.borrow();
            (c[class].programs.len(), c[class].decoded_bytes)
        })
    }

    fn is_cached(class: usize, bytes: &[u8]) -> bool {
        SCRIPT_DECODE_CACHE.with(|c| c.borrow()[class].programs.contains_key(bytes))
    }

    /// An ordinary script (constants of a few bytes) is kept, so the next
    /// decode of the same bytes is a lookup.
    #[test]
    fn decode_cache_keeps_an_ordinary_script() {
        let bytes = list_of_bool_pairs(1, 8);
        decode_script_bytes(&bytes, 10).expect("decodes");
        assert!(is_cached(0, &bytes), "a small script must be retained");
        assert!(!is_cached(1, &bytes), "classes do not share entries");
    }

    /// A script whose constants decode to far more than the script's own size
    /// (`list (pair^d bool)`, `n * (d + 1)` nodes from `20 d + 2 n` bits) is
    /// decoded and used but not retained: plutus drops the value as soon as
    /// phase 1 has accepted the script.
    #[test]
    fn decode_cache_does_not_keep_a_script_that_decodes_to_far_more_than_its_size() {
        // 21,000 nodes, about 2 MB of constants, from a script of about 600 bytes.
        let bytes = list_of_bool_pairs(20, 1000);
        assert!(bytes.len() < 1024, "{} bytes", bytes.len());
        assert!(decode_script_bytes(&bytes, 10).is_ok(), "still decodes");
        assert!(
            !is_cached(0, &bytes),
            "a decode this large must not be retained"
        );
        assert_eq!(decode_cache_class(0).0, 0);
    }

    /// The constants a class holds are bounded in total: many scripts that are
    /// each below the per-entry bound cannot add up to more than the budget.
    #[test]
    fn decode_cache_bounds_the_constants_it_holds() {
        for i in 0..160 {
            // About 9,000 nodes, 860 KB: under the per-entry bound.
            let bytes = list_of_bool_pairs(5, 1500 + i);
            decode_script_bytes(&bytes, 10).expect("decodes");
            let (len, held) = decode_cache_class(0);
            assert!(len >= 1, "the script just decoded is retained");
            assert!(
                held <= SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES,
                "{held} bytes of constants held after {} scripts",
                i + 1
            );
        }
        let (len, _) = decode_cache_class(0);
        assert!(
            len < 160,
            "the class dropped entries at least once, {len} held"
        );
    }

    /// A script that is one constant, a list of `elements` booleans: `elements + 1` constant
    /// value nodes from about two bits each.
    fn list_of_bools_script(elements: usize) -> Vec<u8> {
        Program {
            version: Program::version_triple(1, 0, 0),
            term: Term::Const(Constant::ProtoList {
                elem_type: crate::term::TypeTag::Bool,
                elements: vec![Constant::Bool(true); elements].into(),
            }),
        }
        .to_cbor()
        .expect("encode")
    }

    /// A decode takes the permit when it builds its `BIG_DECODE_NODES`th constant node and not
    /// one node earlier, keeps it to the end of the thread's outermost scope, and decodes to
    /// the same program with or without it.
    #[test]
    fn a_decode_takes_the_permit_at_the_threshold_and_gives_it_back_with_its_scope() {
        use crate::big_decode::{holds, Scope, BIG_DECODE_NODES};
        let at = usize::try_from(BIG_DECODE_NODES).unwrap();
        // One node for the list itself.
        let below = list_of_bools_script(at - 2);
        let reaching = list_of_bools_script(at - 1);

        // Outside a scope nothing is taken: nothing would give it back.
        let (unscoped, _) = decode_script_bytes_uncached(&reaching, 10).expect("decodes");
        assert!(!holds());

        let outer = Scope::enter();
        decode_script_bytes_uncached(&below, 10).expect("decodes");
        assert!(!holds(), "{} nodes", at - 1);
        let (scoped, _) = decode_script_bytes_uncached(&reaching, 10).expect("decodes");
        assert!(holds(), "{at} nodes");
        assert_eq!(scoped, unscoped, "the permit changes no decode");
        {
            // A second large decode on the thread that has the permit does not wait for it.
            let _inner = Scope::enter();
            decode_script_bytes_uncached(&reaching, 10).expect("decodes");
        }
        assert!(holds(), "an inner scope does not give it back");
        drop(outer);
        assert!(!holds());
    }

    /// A thread that reserves the permit ahead gets it only while no other thread has it, never
    /// waits for it, and can wait for it to be free without taking it.
    #[test]
    fn a_reservation_never_waits_and_fails_while_another_thread_has_the_permit() {
        use crate::big_decode::{
            holds, try_reserve, wait_until_free, wait_until_free_for, BIG_DECODE_NODES,
        };
        use std::sync::mpsc;
        use std::time::Duration;
        let large = list_of_bools_script(usize::try_from(BIG_DECODE_NODES).unwrap());

        // Other tests of this process take it for a moment each.
        let reserved = loop {
            if let Some(reserved) = try_reserve() {
                break reserved;
            }
            wait_until_free();
        };
        assert!(holds());
        // With the permit reserved a large decode goes through, and an inner scope's end does
        // not give the permit back.
        validate_script_well_formed(&large, ScriptLanguage::PlutusV2, 10).expect("well formed");
        assert!(holds());

        let (tried, result) = mpsc::channel();
        let (freed, seen_free) = mpsc::channel();
        let other = std::thread::spawn(move || {
            tried.send(try_reserve().is_some()).unwrap();
            assert!(!wait_until_free_for(Duration::from_millis(10)), "taken");
            wait_until_free();
            // Another test may take it again in between.
            while !wait_until_free_for(Duration::MAX) {}
            freed.send(()).unwrap();
            let again = try_reserve();
            again.is_some()
        });
        let got = result
            .recv_timeout(Duration::from_secs(60))
            .expect("no wait");
        assert!(!got, "another thread has it");
        assert!(
            seen_free.recv_timeout(Duration::from_millis(500)).is_err(),
            "still taken"
        );
        // A decode on another thread that reaches the threshold waits for the reservation, and
        // no reservation is given while it waits.
        let (decoded, done) = mpsc::channel();
        let bytes = large.clone();
        let worker = std::thread::spawn(move || {
            let _scope = crate::big_decode::Scope::enter();
            decode_script_bytes_uncached(&bytes, 10).expect("decodes");
            decoded.send(()).unwrap();
        });
        assert!(
            done.recv_timeout(Duration::from_millis(500)).is_err(),
            "the worker's large decode waits for the reservation"
        );
        drop(reserved);
        assert!(!holds());
        done.recv_timeout(Duration::from_secs(60))
            .expect("the worker goes on when the reservation ends");
        worker.join().unwrap();
        seen_free
            .recv_timeout(Duration::from_secs(60))
            .expect("free again");
        assert!(
            other.join().unwrap(),
            "and can be reserved by the one that waited"
        );
    }

    /// The entry points that own a decoded program give the permit back when they are done
    /// with it: the phase-1 check on return, a prepared script when it has run or is dropped.
    #[test]
    fn the_owners_of_a_decoded_program_give_the_permit_back() {
        use crate::big_decode::{holds, BIG_DECODE_NODES};
        let large = list_of_bools_script(usize::try_from(BIG_DECODE_NODES).unwrap());
        validate_script_well_formed(&large, ScriptLanguage::PlutusV2, 10).expect("well formed");
        assert!(!holds(), "after the phase-1 check");
    }

    /// While one thread has a large decoded program, a second thread's large decode waits at
    /// the threshold, and goes on when the first is done. An ordinary script on a third thread
    /// does not wait.
    #[test]
    fn a_second_large_decode_waits_for_the_first_and_an_ordinary_one_does_not() {
        use crate::big_decode::{Scope, BIG_DECODE_NODES};
        use std::sync::mpsc;
        use std::time::Duration;
        let large = list_of_bools_script(usize::try_from(BIG_DECODE_NODES).unwrap());

        let first = Scope::enter();
        let (program, _) = decode_script_bytes_uncached(&large, 10).expect("decodes");
        assert!(crate::big_decode::holds());

        let (small_done, small) = mpsc::channel();
        std::thread::spawn(move || {
            let _scope = Scope::enter();
            decode_script_bytes_uncached(&list_of_bools_script(100), 10).expect("decodes");
            small_done.send(()).unwrap();
        });
        small
            .recv_timeout(Duration::from_secs(60))
            .expect("an ordinary script does not wait for the permit");

        let (second_done, second) = mpsc::channel();
        let bytes = large.clone();
        let waiting = std::thread::spawn(move || {
            let _scope = Scope::enter();
            let (decoded, _) = decode_script_bytes_uncached(&bytes, 10).expect("decodes");
            second_done
                .send(decoded.to_cbor().expect("encode"))
                .unwrap();
        });
        assert!(
            second.recv_timeout(Duration::from_millis(500)).is_err(),
            "the second large decode waits while the first program is alive"
        );
        drop(program);
        drop(first);
        let decoded = second
            .recv_timeout(Duration::from_secs(60))
            .expect("the second decode goes on once the first is done");
        assert_eq!(
            decoded, large,
            "and decodes what it would have decoded alone"
        );
        waiting.join().unwrap();
    }

    /// A balanced `app` tree of `leaves` `error` leaves (program 1.0.0): four
    /// bits of script per node, nothing but terms. `leaves` doubles as a
    /// distinguisher.
    fn term_only_script(leaves: usize) -> Vec<u8> {
        fn tree(n: usize) -> Term {
            if n == 1 {
                Term::Error
            } else {
                Term::App(Rc::new(tree(n / 2)), Rc::new(tree(n - n / 2)))
            }
        }
        Program {
            version: Program::version_triple(1, 0, 0),
            term: tree(leaves),
        }
        .to_cbor()
        .expect("encode")
    }

    /// A script of nothing but terms is weighed by its term nodes, not at
    /// zero: 15.7 KB of `app`/`error` is about 31,000 nodes and over 2 MiB.
    #[test]
    fn a_term_only_script_is_weighed_by_its_term_nodes() {
        let bytes = term_only_script(15_700);
        let (program, weight) = decode_script_bytes_uncached(&bytes, 10).expect("decodes");
        assert_eq!(weight.constant_bytes, 0, "no constants");
        assert_eq!(
            crate::retained::retained_bytes(&program.term).term_bytes,
            (2 * 15_700 - 2) * (std::mem::size_of::<Term>() + 2 * std::mem::size_of::<usize>()),
            "one Rc<Term> per node but the root"
        );
        assert!(weight.term_bytes > 2 * 1024 * 1024, "{weight:?}");
        // It is still kept: term weight is not refused per entry.
        decode_script_bytes(&bytes, 10).expect("decodes");
        assert!(is_cached(0, &bytes));
        let (_, held) = decode_cache_class(0);
        assert!(held >= weight.total() + bytes.len(), "{held} held");
    }

    /// Distinct term-only scripts cannot add up past the class budget, in
    /// either class.
    #[test]
    fn decode_cache_bounds_the_term_nodes_it_holds() {
        for (class, pv) in [(0usize, 10u32), (1, 11)] {
            for i in 0..80 {
                let bytes = term_only_script(15_700 + i);
                decode_script_bytes(&bytes, pv).expect("decodes");
                let (len, held) = decode_cache_class(class);
                assert!(len >= 1, "the script just decoded is retained");
                assert!(
                    held <= SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES,
                    "PV{pv}: {held} bytes held after {} scripts",
                    i + 1
                );
            }
            let (len, held) = decode_cache_class(class);
            assert!(len < 80, "PV{pv}: the class dropped entries, {len} held");
            // An overflow drops some entries, not all, and the running total is
            // the sum of what is held.
            assert!(len > 10, "PV{pv}: the class was not emptied, {len} held");
            let sum: usize = SCRIPT_DECODE_CACHE
                .with(|c| c.borrow()[class].programs.values().map(|e| e.1).sum());
            assert_eq!(held, sum, "PV{pv}");
        }
    }

    /// An entry heavier than the class budget is refused outright, and leaves
    /// what the class already holds alone.
    #[test]
    fn decode_cache_refuses_an_entry_heavier_than_the_class_budget() {
        let small = term_only_script(3);
        let program = Program::from_cbor(&small).expect("decodes");
        let mut cache = DecodeCache::default();
        cache.insert(&small, program.clone(), 1_000);
        cache.insert(b"heavy", program, SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES + 1);
        assert_eq!(cache.programs.len(), 1);
        assert!(cache.programs.contains_key(&small));
        assert!(!cache.programs.contains_key(b"heavy".as_slice()));
        assert_eq!(cache.decoded_bytes, 1_000);
    }

    /// The program the cache returns is the program an uncached decode
    /// returns, on a miss, on a hit, and after the class has overflowed and
    /// dropped entries, at PV 9 to 12; and an error is the same error.
    #[test]
    fn a_cached_decode_is_the_uncached_decode_at_pv_9_to_12() {
        let scripts = [
            term_only_script(15_700),
            term_only_script(3),
            list_of_bool_pairs(2, 50),
            list_of_bool_pairs(20, 1000), // too large to keep
            all_unit_sequence([7, 5], 100),
            vec![0xfe, 0xfe, 0xfe],
        ];
        for pv in 9u32..=12 {
            for bytes in &scripts {
                let uncached = Program::from_cbor_for_pv(bytes, Some(pv))
                    .map(|p| p.to_flat().expect("encode"))
                    .map_err(|e| format!("{e:?}"));
                let via_cache = || {
                    decode_script_bytes(bytes, pv)
                        .map(|p| p.to_flat().expect("encode"))
                        .map_err(|e| match e {
                            PhaseTwoError::ScriptEvaluationFailed(inner) => format!("{inner:?}"),
                            other => format!("{other:?}"),
                        })
                };
                assert_eq!(via_cache(), uncached, "PV{pv} miss");
                assert_eq!(via_cache(), uncached, "PV{pv} repeat");
                for i in 0..40 {
                    decode_script_bytes(&term_only_script(16_000 + i), pv).expect("filler");
                }
                assert_eq!(via_cache(), uncached, "PV{pv} after an overflow");
            }
        }
    }

    #[test]
    fn decode_script_bytes_requires_cbor_wrapper_rejects_bare_flat() {
        // #836, on-chain-verified: EVERY real captured witness AND
        // reference script sample decodes only via `Program::from_cbor`
        // (double CBOR-bytestring-wrapped flat) — never via bare/raw
        // flat. A script whose bytes are unwrapped flat (no CBOR
        // wrapper at all) must be rejected, matching Haskell
        // `deserialiseScript` = `CBOR.decodeBytes >=> unflat`, which
        // hard-fails on non-CBOR input before ever reaching `unflat`.
        let bare_flat = Program {
            version: ver(1, 0, 0),
            term: Term::Const(Constant::Unit),
        }
        .to_flat()
        .unwrap();
        assert!(decode_script_bytes(&bare_flat, 10).is_err());

        // The CBOR-wrapped form of the exact same program must decode.
        let cbor_wrapped = Program {
            version: ver(1, 0, 0),
            term: Term::Const(Constant::Unit),
        }
        .to_cbor()
        .unwrap();
        assert!(decode_script_bytes(&cbor_wrapped, 10).is_ok());
    }

    /// Build a minimal `ResolvedRedeemer` that points at the smallest
    /// well-formed V3 program: `Program (1,0,0) (lam x. ())`. When
    /// applied with the script-context arg, it returns Unit and the
    /// V3 success check passes.
    fn unit_returning_v3_script() -> Vec<u8> {
        let program = Program {
            version: ver(1, 0, 0),
            // `lam x. const_unit` — `Lam(Const Unit)`. The bound var
            // `x` is unused, so the CEK just returns the constant.
            term: Term::Lam(Rc::new(Term::Const(Constant::Unit))),
        };
        program.to_cbor().unwrap()
    }

    #[test]
    fn smoke_v3_unit_script_runs_and_returns_unit() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential as PrimCred;
        use dugite_primitives::era::Era;
        use dugite_primitives::hash::Hash;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{
            ExUnits, OutputDatum as PrimOutputDatum, PlutusData as PrimPlutusData, Redeemer,
            RedeemerTag, Transaction, TransactionBody, TransactionInput, TransactionOutput,
            TransactionWitnessSet,
        };
        use dugite_primitives::value::{Lovelace, Value};
        use std::collections::BTreeMap;

        let script_cbor = unit_returning_v3_script();
        // The witness-set Plutus-script entry is STILL CBOR-bytestring
        // -wrapped flat (#836/#792): `witness_set.plutus_vN_scripts[i]`
        // needs `Program::from_cbor` to reach the flat program, matching
        // the real on-chain `deserialiseScript` = `CBOR.decodeBytes >=>
        // unflat` convention and the script-hash-over-wire-bytes rule
        // (`hashScript = tag <> serialize(script)`).
        let mut buf = vec![3u8];
        buf.extend_from_slice(&script_cbor);
        let script_hash = dugite_primitives::hash::blake2b_224(&buf).0;
        let input = TransactionInput {
            transaction_id: Hash::<32>([0xaa; 32]),
            index: 0,
        };
        let spent_out = TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Testnet,
                payment: PrimCred::Script(Hash::<28>(script_hash)),
            }),
            value: Value::lovelace(1),
            datum: PrimOutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let body = TransactionBody {
            inputs: vec![input.clone()],
            outputs: vec![],
            fee: Lovelace(0),
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        };
        let ws = TransactionWitnessSet {
            vkey_witnesses: vec![],
            native_scripts: vec![],
            bootstrap_witnesses: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![script_cbor.clone()],
            plutus_data: vec![],
            redeemers: vec![Redeemer {
                tag: RedeemerTag::Spend,
                index: 0,
                data: PrimPlutusData::Integer(BigInt::from(0)),
                ex_units: ExUnits {
                    mem: 1_000_000,
                    steps: 100_000_000,
                },
            }],
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        };
        let tx = Transaction {
            hash: Hash::<32>([0; 32]),
            era: Era::Conway,
            body,
            witness_set: ws,
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        let resolved = vec![(input, spent_out, vec![])];
        let resolved_redeemer = crate::redeemer_resolve::resolve_redeemers(&tx, &resolved, 10)
            .expect("redeemer resolves")
            .into_iter()
            .next()
            .unwrap();
        let budget = ExBudget {
            cpu: 100_000_000,
            mem: 1_000_000,
        };
        let outcome = eval_resolved_redeemer(
            &tx,
            &resolved,
            &resolved_redeemer,
            &slot_cfg(),
            budget,
            None,
            9,
            &mut TxInfoCache::new(),
        )
        .expect("V3 unit script runs");
        assert!(outcome.returned_unit);
        assert!(outcome.consumed.cpu > 0);
        // No trace calls in this script — logs must be empty.
        assert!(outcome.logs.is_empty(), "no trace calls → empty logs");
    }

    // ─────────────────────────────────────────────────────────────────────
    // Trace capture tests
    //
    // The Plutus `trace` builtin has Plutus type `all a. text -> a -> a`
    // and requires 1 force before use (`arity = (1, 2)`). So the UPLC
    // term shape is:
    //
    //   (force builtin(trace)) "msg" continuation
    //
    // We build minimal V3-compatible programs that call `trace` once (or
    // multiple times) before returning `()` or before erroring, to verify:
    //   1. Successful eval surfaces logged strings in `outcome.logs`.
    //   2. Failed eval (error term) surfaces logs in the error variant.
    // ─────────────────────────────────────────────────────────────────────

    /// Build a V3 script that emits `msg` via `trace` then returns `()`.
    /// Term shape:
    ///   lam ctx.
    ///     (force trace) "msg" ()
    fn trace_then_unit_v3_script(msg: &str) -> Vec<u8> {
        use crate::term::BuiltinId;
        // (force builtin(trace)) "msg" (con unit ())
        let trace_call = Term::App(
            Rc::new(Term::App(
                Rc::new(Term::Force(Rc::new(Term::Builtin(BuiltinId::Trace)))),
                Rc::new(Term::Const(Constant::String(msg.to_string()))),
            )),
            Rc::new(Term::Const(Constant::Unit)),
        );
        // Wrap in lam so the V3 single-arg calling convention is satisfied.
        let program = Program {
            version: ver(1, 0, 0),
            term: Term::Lam(Rc::new(trace_call)),
        };
        program.to_cbor().unwrap()
    }

    /// Build a V3 script that emits multiple trace messages in FIFO order
    /// then returns `()`.
    ///
    /// The CEK machine evaluates arguments in applicative order (innermost
    /// first). To get FIFO emission order `[first, second, third]`, we chain
    /// the traces via sequential lambda application so each message is
    /// evaluated as a function argument left-to-right:
    ///
    ///   lam ctx.
    ///     (lam _.
    ///       (lam _.
    ///         ()
    ///       ) ((force trace) "second" ())
    ///     ) ((force trace) "first" ())
    ///
    /// Wait — that still evaluates "first" (the outer arg) before "second"
    /// (the inner body's arg), which means:
    ///   evaluation: outer arg "first" → outer body → inner arg "second" → ...
    ///
    /// Actually the right structure for `[first, second, third]` in FIFO is:
    ///   (lam _ (lam _ (lam _ ()) trace("third")) trace("second")) trace("first")
    ///
    /// Because: evaluate outer arg trace("first") first, then enter body,
    /// evaluate inner arg trace("second"), then evaluate innermost arg trace("third").
    fn trace_triple_v3_script() -> Vec<u8> {
        use crate::term::BuiltinId;
        fn trace_call(msg: &str) -> Term {
            Term::App(
                Rc::new(Term::App(
                    Rc::new(Term::Force(Rc::new(Term::Builtin(BuiltinId::Trace)))),
                    Rc::new(Term::Const(Constant::String(msg.to_string()))),
                )),
                Rc::new(Term::Const(Constant::Unit)),
            )
        }
        // (lam _ (lam _ (lam _ ()) trace("third")) trace("second")) trace("first")
        //   → evaluates trace("first") → enters body → evaluates trace("second")
        //   → enters body → evaluates trace("third") → returns ()
        let body = Term::App(
            Rc::new(Term::App(
                Rc::new(Term::App(
                    Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(
                        Term::Const(Constant::Unit),
                    ))))))),
                    Rc::new(trace_call("first")),
                )),
                Rc::new(trace_call("second")),
            )),
            Rc::new(trace_call("third")),
        );
        let program = Program {
            version: ver(1, 0, 0),
            term: Term::Lam(Rc::new(body)),
        };
        program.to_cbor().unwrap()
    }

    /// Build a V3 script that emits a trace message then errors.
    ///
    /// The trace must FIRE before the error. In applicative order the second
    /// arg to trace is evaluated first (to get its value), so passing
    /// `Term::Error` directly as the second arg causes the error before trace
    /// fires. Instead we have trace return `()` and then error in the
    /// continuation:
    ///
    ///   lam ctx.
    ///     (lam _. error)             -- continuation: ignores the Unit, errors
    ///       ((force trace) "msg" ()) -- evaluates trace first, returns ()
    fn trace_then_error_v3_script(msg: &str) -> Vec<u8> {
        use crate::term::BuiltinId;
        // (force trace) "msg" () → fires trace, returns ()
        let trace_call = Term::App(
            Rc::new(Term::App(
                Rc::new(Term::Force(Rc::new(Term::Builtin(BuiltinId::Trace)))),
                Rc::new(Term::Const(Constant::String(msg.to_string()))),
            )),
            Rc::new(Term::Const(Constant::Unit)),
        );
        // (lam _. error) trace_call → evaluates trace_call (fires trace),
        //   binds result to _, then reduces body to error → ScriptError
        let body = Term::App(
            Rc::new(Term::Lam(Rc::new(Term::Error))),
            Rc::new(trace_call),
        );
        let program = Program {
            version: ver(1, 0, 0),
            term: Term::Lam(Rc::new(body)),
        };
        program.to_cbor().unwrap()
    }

    /// Build a minimal V3 `ResolvedRedeemer` using the supplied script bytes.
    /// Returns `(tx, resolved, resolved_redeemer)` ready for `eval_resolved_redeemer`.
    #[allow(clippy::type_complexity)]
    fn minimal_v3_setup(
        script_cbor: Vec<u8>,
    ) -> (
        dugite_primitives::transaction::Transaction,
        Vec<(
            dugite_primitives::transaction::TransactionInput,
            dugite_primitives::transaction::TransactionOutput,
            Vec<u8>,
        )>,
        crate::redeemer_resolve::ResolvedRedeemer,
    ) {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential as PrimCred;
        use dugite_primitives::era::Era;
        use dugite_primitives::hash::Hash;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{
            ExUnits, OutputDatum as PrimOutputDatum, PlutusData as PrimPlutusData, Redeemer,
            RedeemerTag, Transaction, TransactionBody, TransactionInput, TransactionOutput,
            TransactionWitnessSet,
        };
        use dugite_primitives::value::{Lovelace, Value};
        use std::collections::BTreeMap;

        // Witness-set entry stays CBOR-bytestring-wrapped flat (#836/#792)
        // — see the comment in `smoke_v3_unit_script_runs_and_returns_unit`.
        let mut buf = vec![3u8];
        buf.extend_from_slice(&script_cbor);
        let script_hash = dugite_primitives::hash::blake2b_224(&buf).0;
        let input = TransactionInput {
            transaction_id: Hash::<32>([0xcc; 32]),
            index: 0,
        };
        let spent_out = TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Testnet,
                payment: PrimCred::Script(Hash::<28>(script_hash)),
            }),
            value: Value::lovelace(1),
            datum: PrimOutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let body = TransactionBody {
            inputs: vec![input.clone()],
            outputs: vec![],
            fee: Lovelace(0),
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: BTreeMap::new(),
            guards: Vec::new(),
        };
        let ws = TransactionWitnessSet {
            vkey_witnesses: vec![],
            native_scripts: vec![],
            bootstrap_witnesses: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![script_cbor.clone()],
            plutus_data: vec![],
            redeemers: vec![Redeemer {
                tag: RedeemerTag::Spend,
                index: 0,
                data: PrimPlutusData::Integer(BigInt::from(0)),
                ex_units: ExUnits {
                    mem: 1_000_000,
                    steps: 100_000_000,
                },
            }],
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        };
        let tx = Transaction {
            hash: Hash::<32>([0; 32]),
            era: Era::Conway,
            body,
            witness_set: ws,
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        let resolved = vec![(input, spent_out, vec![])];
        let resolved_redeemer = crate::redeemer_resolve::resolve_redeemers(&tx, &resolved, 10)
            .expect("redeemer resolves")
            .into_iter()
            .next()
            .unwrap();
        (tx, resolved, resolved_redeemer)
    }

    /// The V3 arm of the collection pass builds the V3 `TxInfo` and reports its failure.
    /// A reference input that is not in the resolved set cannot be translated.
    #[test]
    fn collect_context_v3_arm_builds_txinfo_and_reports_a_translation_failure() {
        let script_cbor = trace_then_unit_v3_script("x");
        let (tx, resolved, r) = minimal_v3_setup(script_cbor);
        let sc = slot_cfg();

        let mut cache = TxInfoCache::new();
        collect_redeemer_context(&tx, &resolved, &r, &sc, &mut cache, 10).expect("translates");
        assert!(
            cache.v3.is_some(),
            "the V3 TxInfo is built by the collect pass"
        );
        assert!(cache.v1.is_none() && cache.v2.is_none());

        let mut broken = tx.clone();
        broken.body.reference_inputs = vec![dugite_primitives::transaction::TransactionInput {
            transaction_id: dugite_primitives::hash::Hash::<32>([0x99; 32]),
            index: 7,
        }];
        let mut cache = TxInfoCache::new();
        let err = collect_redeemer_context(&broken, &resolved, &r, &sc, &mut cache, 10)
            .expect_err("an unresolved reference input cannot be translated");
        assert!(cache.v3.is_none(), "{err:?}");
    }

    #[test]
    fn trace_single_message_captured_in_logs() {
        let script_cbor = trace_then_unit_v3_script("hello from plutus");
        let (tx, resolved, r) = minimal_v3_setup(script_cbor);
        let budget = ExBudget {
            cpu: 100_000_000,
            mem: 1_000_000,
        };
        let outcome = eval_resolved_redeemer(
            &tx,
            &resolved,
            &r,
            &slot_cfg(),
            budget,
            None,
            9,
            &mut TxInfoCache::new(),
        )
        .expect("trace+unit script should succeed");
        assert_eq!(
            outcome.logs,
            vec!["hello from plutus"],
            "single trace call must appear in logs"
        );
    }

    #[test]
    fn trace_multiple_messages_captured_in_fifo_order() {
        let script_cbor = trace_triple_v3_script();
        let (tx, resolved, r) = minimal_v3_setup(script_cbor);
        let budget = ExBudget {
            cpu: 100_000_000,
            mem: 1_000_000,
        };
        let outcome = eval_resolved_redeemer(
            &tx,
            &resolved,
            &r,
            &slot_cfg(),
            budget,
            None,
            9,
            &mut TxInfoCache::new(),
        )
        .expect("triple-trace script should succeed");
        assert_eq!(
            outcome.logs,
            vec!["first", "second", "third"],
            "trace calls must appear in emission (FIFO) order"
        );
    }

    #[test]
    fn trace_before_error_surfaces_in_error_path() {
        let script_cbor = trace_then_error_v3_script("pre-error trace");
        let (tx, resolved, r) = minimal_v3_setup(script_cbor);
        let budget = ExBudget {
            cpu: 100_000_000,
            mem: 1_000_000,
        };
        let err = eval_resolved_redeemer(
            &tx,
            &resolved,
            &r,
            &slot_cfg(),
            budget,
            None,
            9,
            &mut TxInfoCache::new(),
        )
        .expect_err("trace+error script must fail");
        // The error variant must carry the trace log.
        match err {
            PhaseTwoError::ScriptEvaluationFailedWithLogs { logs, .. } => {
                assert_eq!(
                    logs,
                    vec!["pre-error trace"],
                    "trace emitted before error must appear in error logs"
                );
            }
            other => panic!("expected ScriptEvaluationFailedWithLogs, got: {other:?}"),
        }
    }

    // ─────────────────────────────────────────────────────────────────────
    // PlutusV4 (Dijkstra) — issue #1000
    //
    // Oracle-verified (see `ScriptLanguage`'s doc comment in
    // `redeemer_resolve.rs`): V4 is V3 semantics under a distinct language
    // tag — single ctx arg, must-return-Unit, same ScriptContext/TxInfo
    // builder. These tests exercise the language end-to-end via a
    // REFERENCE script (the only real on-chain V4 surface today — there is
    // no witness-set slot upstream) and pin the language-availability gate
    // (V4 only valid at PV >= 12) plus the cost-bracketing property the
    // project treats as the standard for an evaluation-cost claim (tx-zoo
    // `17f`: accepted at exactly N, rejected at N-1).
    // ─────────────────────────────────────────────────────────────────────

    /// Build a minimal V4 `ResolvedRedeemer` whose script is resolved via a
    /// UTxO `script_ref` (NOT the witness set — there is no
    /// `plutus_v4_scripts` witness-set field upstream, see
    /// `redeemer_resolve::find_script_bytes`'s doc comment). The witness set
    /// is deliberately left with all Plutus script lists empty to prove
    /// resolution goes through the reference-script path alone.
    #[allow(clippy::type_complexity)]
    fn minimal_v4_ref_script_setup(
        script_cbor: Vec<u8>,
    ) -> (
        dugite_primitives::transaction::Transaction,
        Vec<(
            dugite_primitives::transaction::TransactionInput,
            dugite_primitives::transaction::TransactionOutput,
            Vec<u8>,
        )>,
        crate::redeemer_resolve::ResolvedRedeemer,
    ) {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential as PrimCred;
        use dugite_primitives::era::Era;
        use dugite_primitives::hash::Hash;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{
            ExUnits, OutputDatum as PrimOutputDatum, PlutusData as PrimPlutusData, Redeemer,
            RedeemerTag, ScriptRef as PrimScriptRef, Transaction, TransactionBody,
            TransactionInput, TransactionOutput, TransactionWitnessSet,
        };
        use dugite_primitives::value::{Lovelace, Value};
        use std::collections::BTreeMap;

        // Reference scripts share the same CBOR-bytestring-wrapped-flat wire
        // shape as witness scripts (#836). Hash prefix 0x04 (Dijkstra V4).
        let mut buf = vec![4u8];
        buf.extend_from_slice(&script_cbor);
        let script_hash = dugite_primitives::hash::blake2b_224(&buf).0;
        let input = TransactionInput {
            transaction_id: Hash::<32>([0xdd; 32]),
            index: 0,
        };
        let spent_out = TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Testnet,
                payment: PrimCred::Script(Hash::<28>(script_hash)),
            }),
            value: Value::lovelace(1),
            datum: PrimOutputDatum::None,
            script_ref: Some(PrimScriptRef::PlutusV4(script_cbor)),
            is_legacy: false,
            raw_cbor: None,
        };
        let body = TransactionBody {
            inputs: vec![input.clone()],
            outputs: vec![],
            fee: Lovelace(0),
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: BTreeMap::new(),
            guards: Vec::new(),
        };
        let ws = TransactionWitnessSet {
            vkey_witnesses: vec![],
            native_scripts: vec![],
            bootstrap_witnesses: vec![],
            // Deliberately empty — the V4 script is NOT a witness-set entry.
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_data: vec![],
            redeemers: vec![Redeemer {
                tag: RedeemerTag::Spend,
                index: 0,
                data: PrimPlutusData::Integer(BigInt::from(0)),
                ex_units: ExUnits {
                    mem: 1_000_000,
                    steps: 100_000_000,
                },
            }],
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        };
        let tx = Transaction {
            hash: Hash::<32>([0; 32]),
            era: Era::Dijkstra,
            body,
            witness_set: ws,
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        let resolved = vec![(input, spent_out, vec![])];
        let resolved_redeemer = crate::redeemer_resolve::resolve_redeemers(&tx, &resolved, 10)
            .expect("V4 redeemer resolves via script_ref")
            .into_iter()
            .next()
            .unwrap();
        (tx, resolved, resolved_redeemer)
    }

    /// Acceptance criterion 2: "A Dijkstra tx with a V4 REFERENCE script
    /// resolves and evaluates." Mirrors
    /// `smoke_v3_unit_script_runs_and_returns_unit` but through the
    /// reference-script path (the only real on-chain V4 script source) at
    /// major_pv=12 (Dijkstra — PlutusV4's `ledger_language_introduced_in`).
    #[test]
    fn smoke_v4_ref_script_runs_and_returns_unit() {
        let script_cbor = unit_returning_v3_script(); // shape-identical for V4
        let (tx, resolved, r) = minimal_v4_ref_script_setup(script_cbor);
        assert_eq!(
            r.language,
            ScriptLanguage::PlutusV4,
            "resolve_redeemer must resolve the script_ref as PlutusV4, not V3"
        );
        let budget = ExBudget {
            cpu: 100_000_000,
            mem: 1_000_000,
        };
        let outcome = eval_resolved_redeemer(
            &tx,
            &resolved,
            &r,
            &slot_cfg(),
            budget,
            None,
            12,
            &mut TxInfoCache::new(),
        )
        .expect("V4 reference-script unit script runs");
        assert!(outcome.returned_unit);
        assert!(outcome.consumed.cpu > 0);
    }

    /// A V4 script that evaluates to a non-Unit value must be rejected the
    /// same way a V3 one is (#734's `NonUnitReturn` — legitimises
    /// `is_valid=false`, not a context error). Proves the
    /// `matches!(r.language, PlutusV3 | PlutusV4)` classification arm.
    #[test]
    fn v4_non_unit_return_is_rejected() {
        // `lam x. (con integer 7)` — a V4 script returning a non-Unit value.
        let program = Program {
            version: ver(1, 0, 0),
            term: Term::Lam(Rc::new(Term::Const(Constant::Integer(BigInt::from(7))))),
        };
        let script_cbor = program.to_cbor().unwrap();
        let (tx, resolved, r) = minimal_v4_ref_script_setup(script_cbor);
        let budget = ExBudget {
            cpu: 100_000_000,
            mem: 1_000_000,
        };
        let err = eval_resolved_redeemer(
            &tx,
            &resolved,
            &r,
            &slot_cfg(),
            budget,
            None,
            12,
            &mut TxInfoCache::new(),
        )
        .expect_err("V4 non-Unit return must be rejected");
        match err {
            PhaseTwoError::ScriptEvaluationFailed(crate::UplcError::NonUnitReturn) => {}
            other => panic!("expected NonUnitReturn, got: {other:?}"),
        }
    }

    /// PlutusV4 is only available from Dijkstra (PV12) —
    /// `ledger_language_introduced_in(PlutusV4) == 12`, mirroring Haskell's
    /// `guardPlutus: PlutusV4 -> natVersion @12`. A V4 script evaluated at
    /// PV11 (pre-Dijkstra) must be rejected BEFORE the flat blob is even
    /// decoded, exactly like a V3 script is rejected at PV8.
    #[test]
    fn v4_script_rejected_before_dijkstra_protocol_version() {
        let script_cbor = unit_returning_v3_script();
        let (tx, resolved, r) = minimal_v4_ref_script_setup(script_cbor);
        let budget = ExBudget {
            cpu: 100_000_000,
            mem: 1_000_000,
        };
        let err = eval_resolved_redeemer(
            &tx,
            &resolved,
            &r,
            &slot_cfg(),
            budget,
            None,
            11, // one below PlutusV4's introduction PV (12)
            &mut TxInfoCache::new(),
        )
        .expect_err("V4 script must be rejected before protocol version 12");
        match err {
            PhaseTwoError::ScriptEvaluationFailed(crate::UplcError::FlatDecode(msg)) => {
                assert!(
                    msg.contains("PlutusV4") && msg.contains("12"),
                    "error should name the language and the introducing PV: {msg}"
                );
            }
            other => panic!("expected FlatDecode language-availability error, got: {other:?}"),
        }
    }

    /// Cost accounting bracketed from BOTH sides (the project's standard for
    /// proving an evaluation-cost claim, mirroring tx-zoo `17f`): a V4
    /// script must be ACCEPTED when the declared budget equals exactly its
    /// consumed cost, and REJECTED (`BudgetExhausted`) when the budget is
    /// one cpu unit short. `N` is measured empirically (first run with a
    /// generous budget captures `outcome.consumed.cpu`), not hardcoded —
    /// the exact figure is asserted below so a future CEK/cost-model change
    /// that shifts it is caught rather than silently re-measured.
    #[test]
    fn v4_cost_bracketed_pass_at_n_fail_at_n_minus_one() {
        let generous_budget = ExBudget {
            cpu: 100_000_000,
            mem: 1_000_000,
        };

        // First pass: measure the exact consumed budget with headroom.
        let (tx, resolved, r) = minimal_v4_ref_script_setup(unit_returning_v3_script());
        let outcome = eval_resolved_redeemer(
            &tx,
            &resolved,
            &r,
            &slot_cfg(),
            generous_budget,
            None,
            12,
            &mut TxInfoCache::new(),
        )
        .expect("measurement pass must succeed");
        let n_cpu = outcome.consumed.cpu;
        let n_mem = outcome.consumed.mem;
        assert!(n_cpu > 0, "measured cpu cost must be positive");
        // Pin the exact figure for this minimal script + V3-shared V4
        // ScriptContext (`lam _. ()` applied to one ctx arg, single-input
        // Dijkstra spend, reference-model costs). A change here means the
        // CEK/cost-model/ScriptContext-construction path shifted — worth a
        // deliberate look, not a silent re-measurement.
        assert_eq!(
            n_cpu, 64_100,
            "V4 minimal-script cpu cost drifted — update deliberately if the \
             CEK/ScriptContext/cost-model path changed"
        );

        // Second pass: budget == exactly the consumed cost → must PASS,
        // with zero cpu/mem remaining (this IS "exactly N").
        let (tx2, resolved2, r2) = minimal_v4_ref_script_setup(unit_returning_v3_script());
        let exact_budget = ExBudget {
            cpu: n_cpu,
            mem: n_mem,
        };
        let outcome_exact = eval_resolved_redeemer(
            &tx2,
            &resolved2,
            &r2,
            &slot_cfg(),
            exact_budget,
            None,
            12,
            &mut TxInfoCache::new(),
        )
        .expect("budget exactly equal to consumed cost must succeed");
        assert_eq!(outcome_exact.consumed.cpu, n_cpu);
        assert_eq!(outcome_exact.consumed.mem, n_mem);

        // Third pass: budget one cpu unit BELOW consumed cost → must FAIL
        // with BudgetExhausted (never silently accepted, never a different
        // error class).
        let (tx3, resolved3, r3) = minimal_v4_ref_script_setup(unit_returning_v3_script());
        let short_budget = ExBudget {
            cpu: n_cpu - 1,
            mem: n_mem,
        };
        let err = eval_resolved_redeemer(
            &tx3,
            &resolved3,
            &r3,
            &slot_cfg(),
            short_budget,
            None,
            12,
            &mut TxInfoCache::new(),
        )
        .expect_err("budget one cpu unit short of consumed cost must fail");
        match err {
            PhaseTwoError::ScriptEvaluationFailed(crate::UplcError::BudgetExhausted { .. }) => {}
            other => panic!("expected BudgetExhausted, got: {other:?}"),
        }
    }

    // ── eval_program_gated / eval_script_bytes_gated ──────────────────────────

    #[cfg(feature = "parser")]
    fn unit_program() -> Program {
        Program {
            version: ver(1, 0, 0),
            term: Term::Const(Constant::Unit),
        }
    }

    #[cfg(feature = "parser")]
    fn v3_models() -> CostModels {
        CostModels {
            plutus_v3: Some(vec![1; 350]),
            ..CostModels::default()
        }
    }

    fn big_budget() -> ExBudget {
        ExBudget {
            cpu: 10_000_000_000,
            mem: 14_000_000,
        }
    }

    /// A constant whose type has more than 64 atoms is a well-formed, EVALUABLE
    /// script below PV11 (`maxBoundsByPV` is `maxBound` there), through the
    /// phase-2 entry point as well as the phase-1 one. From PV11 `mbHeader = 32`
    /// refuses it at decode. `list^k integer` has `2k + 1` atoms.
    #[test]
    fn gated_evaluation_has_no_constant_type_bound_below_pv11() {
        use crate::term::TypeTag;
        let script = |k: usize| {
            let mut elem = TypeTag::Integer;
            for _ in 1..k {
                elem = TypeTag::List(Rc::new(elem));
            }
            Program {
                version: ver(1, 0, 0),
                term: Term::Const(Constant::ProtoList {
                    elem_type: elem,
                    elements: vec![].into(),
                }),
            }
            .to_cbor()
            .unwrap()
        };
        let v2_models = CostModels {
            plutus_v2: Some(vec![1; 332]),
            ..CostModels::default()
        };
        for k in [31usize, 32, 100, 500] {
            let at_pv10 = eval_script_bytes_gated(
                &script(k),
                ScriptLanguage::PlutusV2,
                10,
                &v2_models,
                big_budget(),
            );
            assert!(at_pv10.is_ok(), "{} atoms at PV10: {at_pv10:?}", 2 * k + 1);
        }
        // PV11: 31 atoms (k = 15) is the largest accepted, 33 the smallest refused.
        for (k, accepted) in [(15usize, true), (16, false), (100, false)] {
            let at_pv11 = eval_script_bytes_gated(
                &script(k),
                ScriptLanguage::PlutusV2,
                11,
                &v2_models,
                big_budget(),
            );
            assert_eq!(
                at_pv11.is_ok(),
                accepted,
                "{} atoms at PV11: {at_pv11:?}",
                2 * k + 1
            );
        }
    }

    /// The semantics variant comes from the SCRIPT's language and the block's protocol version:
    /// `consByteString 256` wraps (lenient `fromIntegral`) for PlutusV2 and fails (strict `Word8`
    /// range check) for PlutusV3. Forcing one variant for both makes one of the two assertions
    /// fail, which is what bounds `run_cek`'s variant selection.
    #[test]
    fn gated_evaluation_selects_the_semantics_variant_from_language_and_pv() {
        let cons = Program {
            version: ver(1, 0, 0),
            term: Term::App(
                Rc::new(Term::App(
                    Rc::new(Term::Builtin(crate::term::BuiltinId::ConsByteString)),
                    Rc::new(Term::Const(Constant::Integer(BigInt::from(256)))),
                )),
                Rc::new(Term::Const(Constant::ByteString(vec![]))),
            ),
        };
        let bytes = cons.to_cbor().unwrap();
        let v2_models = CostModels {
            plutus_v2: Some(vec![1; 332]),
            ..CostModels::default()
        };
        let v3_models = CostModels {
            plutus_v3: Some(vec![1; 350]),
            ..CostModels::default()
        };
        let lenient = eval_script_bytes_gated(
            &bytes,
            ScriptLanguage::PlutusV2,
            8,
            &v2_models,
            big_budget(),
        )
        .expect("PlutusV2 consByteString wraps 256 to 0");
        assert!(matches!(
            lenient.value,
            crate::machine::Value::Const(Constant::ByteString(ref b)) if b == &[0u8]
        ));
        let strict = eval_script_bytes_gated(
            &bytes,
            ScriptLanguage::PlutusV3,
            10,
            &v3_models,
            big_budget(),
        );
        assert!(
            matches!(strict, Err(ProgramEvalError::Eval { .. })),
            "PlutusV3 consByteString 256 must fail: {strict:?}"
        );
    }

    /// The cost model is resolved before the bytes are even looked at: undecodable bytes with
    /// no usable model are a cost-model refusal, never a (scorable) decode failure.
    #[test]
    fn gated_script_bytes_check_the_cost_model_before_decoding() {
        let err = eval_script_bytes_gated(
            &[0xfe, 0xfe],
            ScriptLanguage::PlutusV3,
            10,
            &CostModels::default(),
            big_budget(),
        )
        .unwrap_err();
        assert!(
            matches!(err, ProgramEvalError::CostModelUnavailable),
            "{err:?}"
        );
    }

    #[cfg(feature = "parser")]
    #[test]
    fn gated_program_evaluates_and_reports_consumed_budget() {
        let out = eval_program_gated(
            unit_program(),
            ScriptLanguage::PlutusV3,
            10,
            &v3_models(),
            big_budget(),
        )
        .expect("a unit constant evaluates");
        assert!(out.consumed.cpu > 0 && out.consumed.mem > 0);
        assert!(matches!(
            out.value,
            crate::machine::Value::Const(Constant::Unit)
        ));
    }

    #[cfg(feature = "parser")]
    #[test]
    fn gated_program_applies_the_language_gate_before_anything_else() {
        // PlutusV3 is introduced at protocol major 9.
        let err = eval_program_gated(
            unit_program(),
            ScriptLanguage::PlutusV3,
            8,
            &v3_models(),
            big_budget(),
        )
        .unwrap_err();
        assert!(matches!(err, ProgramEvalError::Decode(_)), "{err:?}");
    }

    #[cfg(feature = "parser")]
    #[test]
    fn gated_program_applies_the_availability_rules() {
        // `constr` needs program version >= 1.1.0 (the flat path's own gate).
        let program = Program {
            version: ver(1, 0, 0),
            term: Term::Constr {
                tag: 0,
                args: vec![],
            },
        };
        let err = eval_program_gated(
            program,
            ScriptLanguage::PlutusV3,
            11,
            &v3_models(),
            big_budget(),
        )
        .unwrap_err();
        assert!(matches!(err, ProgramEvalError::Decode(_)), "{err:?}");
    }

    #[cfg(feature = "parser")]
    #[test]
    fn gated_program_runs_the_eager_scope_check() {
        // A free variable under a never-forced delay: the machine would never reach it.
        let program = Program {
            version: ver(1, 0, 0),
            term: Term::Delay(Rc::new(Term::Var(1))),
        };
        let err = eval_program_gated(
            program,
            ScriptLanguage::PlutusV3,
            10,
            &v3_models(),
            big_budget(),
        )
        .unwrap_err();
        assert!(matches!(err, ProgramEvalError::Scope(_)), "{err:?}");
    }

    #[cfg(feature = "parser")]
    #[test]
    fn gated_program_refuses_to_fall_back_to_the_reference_cost_model() {
        let err = eval_program_gated(
            unit_program(),
            ScriptLanguage::PlutusV3,
            10,
            &CostModels::default(),
            big_budget(),
        )
        .unwrap_err();
        assert!(
            matches!(err, ProgramEvalError::CostModelUnavailable),
            "{err:?}"
        );
    }

    #[cfg(feature = "parser")]
    #[test]
    fn gated_program_reports_budget_exhaustion_as_an_eval_error() {
        let err = eval_program_gated(
            unit_program(),
            ScriptLanguage::PlutusV3,
            10,
            &v3_models(),
            ExBudget { cpu: 0, mem: 0 },
        )
        .unwrap_err();
        match err {
            ProgramEvalError::Eval {
                error: crate::UplcError::BudgetExhausted { .. },
                ..
            } => {}
            other => panic!("expected BudgetExhausted, got {other:?}"),
        }
    }

    #[cfg(feature = "parser")]
    #[test]
    fn gated_script_bytes_decode_the_cbor_wrapper_and_agree_with_the_program_path() {
        let bytes = unit_program().to_cbor().unwrap();
        let from_bytes = eval_script_bytes_gated(
            &bytes,
            ScriptLanguage::PlutusV3,
            10,
            &v3_models(),
            big_budget(),
        )
        .unwrap();
        let from_program = eval_program_gated(
            unit_program(),
            ScriptLanguage::PlutusV3,
            10,
            &v3_models(),
            big_budget(),
        )
        .unwrap();
        assert_eq!(from_bytes.consumed, from_program.consumed);
        // Bare (unwrapped) flat is not an on-chain script: rejected, as in the redeemer path.
        let bare = unit_program().to_flat().unwrap();
        let err = eval_script_bytes_gated(
            &bare,
            ScriptLanguage::PlutusV3,
            10,
            &v3_models(),
            big_budget(),
        )
        .unwrap_err();
        assert!(matches!(err, ProgramEvalError::Decode(_)), "{err:?}");
    }
}
