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
//! * **V4** — a single arg too, of another shape: the list
//!   `[TxInfo, redeemer, ScriptInfo, script hash]` ([`crate::populate_v4`]).
//!
//! Each arg is `Term::Const(Constant::Data(d))` where `d` is the
//! Data-encoded form. Application is via repeated `Term::App` so the
//! evaluator chains the reductions.
//!
//! ## Result classification
//!
//! * **V1 / V2** — success = any non-`Error` term value.
//! * **V3 / V4** — success = `Const(Unit)` exactly. Any other term value
//!   (Integer, Bool, ByteString, etc.) is treated as
//!   `InvalidReturnValue` per the Plutus V3 spec.

use crate::cost_models::CostModels;
use crate::machine::cost::BudgetTracker;
use crate::machine::step::evaluate_with_budget;
use crate::machine::ExBudget;
use crate::phase_two::{PhaseTwoError, SlotConfig};
use crate::populate_v1_v2::{populate_tx_info_v1, populate_tx_info_v2};
use crate::populate_v3::populate_tx_info_v3;
use crate::populate_v4::{self, TopTxInfo, TxInfoV4};
use crate::program::Program;
use crate::redeemer_resolve::{resolve_level, Provided, ResolvedRedeemer, ScriptLanguage};
use crate::script_context::{
    script_context_v1, script_context_v2, script_context_v3, ScriptInfo, ScriptPurpose, TxOutRef,
};
use crate::shared::Text;
use crate::term::{Constant, Term};
use crate::tx_info_populate::plutus_data_to_data;
use crate::UplcError;
use dugite_primitives::transaction::{
    RedeemerTag, Transaction, TransactionInput as PrimTxIn, TransactionOutput as PrimTxOut,
};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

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
/// The `Data` of the `TxInfo` is kept with it, and every script context refers
/// to that one `Data`: a transaction has as many contexts as redeemers, and
/// each holds all inputs, outputs and datums.
///
/// A language's `TxInfo` is still built lazily, on the first redeemer of that
/// language, but [`collect_redeemer_context`] now visits EVERY redeemer (in
/// Haskell's `ScriptsNeeded` order) before any script is evaluated, so every
/// language the tx uses is built, and any translation failure surfaces,
/// before the first script runs (`collectPlutusScriptsWithContext`,
/// `Alonzo/Plutus/Evaluate.hs:142-184`). The evaluation pass then finds each
/// `TxInfo` and its `Data` already made.
pub(crate) struct TxInfoCache {
    v1: Option<Built<crate::script_context::TxInfoV1>>,
    v2: Option<Built<crate::script_context::TxInfoV2>>,
    v3: Option<Built<crate::script_context::TxInfoV3>>,
    pub(crate) v4: Option<TxInfoV4>,
    /// What the guards of the top level see of the batch.
    pub(crate) top: Option<TopTxInfo>,
    /// The datums that the batch gives a guard, by the guard's hash.
    guard_datums: std::collections::HashMap<[u8; 28], crate::data::Data>,
    /// The place of the level among the sub-transactions; `None` is the top level.
    sub_index: Option<usize>,
    /// How many bytes of trace output the scripts still to run may write out.
    log_left: usize,
    /// What the scripts of the level have used so far, those that failed included.
    pub(crate) spent: ExBudget,
}

/// A `TxInfo` and its `Data`, to which every script context refers.
struct Built<T> {
    info: T,
    data: crate::data::Data,
}

impl TxInfoCache {
    pub(crate) fn new() -> Self {
        TxInfoCache {
            v1: None,
            v2: None,
            v3: None,
            v4: None,
            top: None,
            guard_datums: Default::default(),
            sub_index: None,
            log_left: MAX_LOG_BYTES,
            spent: ExBudget { cpu: 0, mem: 0 },
        }
    }

    /// The cache of the sub-transaction at this place.
    pub(crate) fn of_sub(sub_index: usize) -> Self {
        TxInfoCache {
            sub_index: Some(sub_index),
            ..Self::new()
        }
    }

    /// The limit on trace output is one for the transaction: the scripts of the next level have
    /// what those of this one left.
    pub(crate) fn hand_log_limit_to(&self, next: &mut TxInfoCache) {
        next.log_left = self.log_left;
    }

    /// Makes the V4 `TxInfo` of the level, unless it is there.
    pub(crate) fn build_v4(
        &mut self,
        level: &Transaction,
        redeemers: &[ResolvedRedeemer],
        provided: &Provided,
        slot_config: &SlotConfig,
        major_pv: u32,
    ) -> Result<(), PhaseTwoError> {
        if self.v4.is_none() {
            let of = self.sub_index;
            let info = populate_v4::tx_info(level, of, redeemers, provided, slot_config, major_pv);
            self.v4 = Some(info?);
        }
        Ok(())
    }

    /// Makes what the guard with this hash sees of the batch. `subs` are the sub-transactions in
    /// their order; the V4 `TxInfo` of every level is there.
    pub(crate) fn build_top(
        &mut self,
        top: &Transaction,
        subs: &[(&Transaction, &TxInfoV4)],
        guard: &[u8; 28],
        slot_config: &SlotConfig,
    ) -> Result<(), PhaseTwoError> {
        let Some(info) = &self.v4 else {
            return Err(PhaseTwoError::Internal("the TxInfo is made first".into()));
        };
        if self.top.is_none() {
            let mut levels = subs.to_vec();
            levels.push((top, info));
            self.top = Some(populate_v4::top_tx_info(&levels, slot_config)?);
        }
        let levels = subs.iter().map(|(sub, _)| *sub).chain([top]);
        self.guard_datums
            .insert(*guard, populate_v4::guard_datums(levels, guard));
        Ok(())
    }

    /// The V4 part of [`collect_redeemer_context`] for a transaction without sub-transactions.
    fn collect_v4_alone(
        &mut self,
        tx: &Transaction,
        resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
        r: &ResolvedRedeemer,
        slot_config: &SlotConfig,
        major_pv: u32,
    ) -> Result<(), PhaseTwoError> {
        if self.v4.is_none() {
            let provided = Rc::new(Provided::new(tx, resolved));
            let redeemers = resolve_level(tx, Rc::clone(&provided), major_pv)?;
            self.build_v4(tx, &redeemers, &provided, slot_config, major_pv)?;
        }
        let guards = r.tag == RedeemerTag::Guarding && self.sub_index.is_none();
        if guards && !self.guard_datums.contains_key(&r.script_hash) {
            if !tx.body.sub_transactions.is_empty() {
                return Err(PhaseTwoError::Internal(
                    "the sub-transactions are collected with the transaction".into(),
                ));
            }
            self.build_top(tx, &[], &r.script_hash, slot_config)?;
        }
        Ok(())
    }

    fn get_or_build_v1(
        &mut self,
        tx: &Transaction,
        resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
        slot_config: &SlotConfig,
        major_pv: u32,
    ) -> Result<&Built<crate::script_context::TxInfoV1>, PhaseTwoError> {
        if self.v1.is_none() {
            let info = populate_tx_info_v1(tx, resolved, slot_config)?;
            self.v1 = Some(Built {
                data: info.to_data(major_pv >= 9),
                info,
            });
        }
        self.v1
            .as_ref()
            .ok_or_else(|| PhaseTwoError::Internal("the TxInfo was just built".into()))
    }

    fn get_or_build_v2(
        &mut self,
        tx: &Transaction,
        resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
        slot_config: &SlotConfig,
        major_pv: u32,
    ) -> Result<&Built<crate::script_context::TxInfoV2>, PhaseTwoError> {
        if self.v2.is_none() {
            let info = populate_tx_info_v2(tx, resolved, slot_config, major_pv)?;
            self.v2 = Some(Built {
                data: info.to_data(major_pv >= 9),
                info,
            });
        }
        self.v2
            .as_ref()
            .ok_or_else(|| PhaseTwoError::Internal("the TxInfo was just built".into()))
    }

    fn get_or_build_v3(
        &mut self,
        tx: &Transaction,
        resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
        slot_config: &SlotConfig,
        major_pv: u32,
    ) -> Result<&Built<crate::script_context::TxInfoV3>, PhaseTwoError> {
        if self.v3.is_none() {
            let info = populate_tx_info_v3(tx, resolved, slot_config, major_pv)?;
            self.v3 = Some(Built {
                data: info.to_data(),
                info,
            });
        }
        self.v3
            .as_ref()
            .ok_or_else(|| PhaseTwoError::Internal("the TxInfo was just built".into()))
    }
}

/// The datum of the output that `out_ref` refers to, which is spent: the
/// inline datum, else the witness datum with the output's datum hash
/// (`getBabbageSpendingDatum`). `None` if it has neither, which V3 allows.
///
/// ```haskell
/// getBabbageSpendingDatum (UTxO utxo) tx sp = do
///   AsItem txIn <- toSpendingPurpose sp
///   txOut <- Map.lookup txIn utxo
///   let txOutDataFromWits = do
///         dataHash <- strictMaybeToMaybe (txOut ^. dataHashTxOutL)
///         Map.lookup dataHash (tx ^. witsTxL . datsTxWitsL . unTxDatsL)
///   strictMaybeToMaybe (txOut ^. dataTxOutL) <|> txOutDataFromWits
/// ```
///
/// It is the `Data` the `TxInfo` already holds: `inputs` are its inputs and
/// `datums` its datums, ascending by hash.
pub(crate) fn spending_datum(
    inputs: &[crate::script_context::TxInInfo],
    datums: &[([u8; 32], crate::data::Data)],
    out_ref: &TxOutRef,
) -> Option<crate::data::Data> {
    let input = inputs.iter().find(|input| input.out_ref == *out_ref)?;
    match &input.resolved.datum {
        crate::script_context::OutputDatum::Inline(d) => Some(d.clone()),
        crate::script_context::OutputDatum::Hash(hash) => {
            let found = datums.binary_search_by(|(h, _)| h.cmp(hash)).ok()?;
            datums.get(found).map(|(_, d)| d.clone())
        }
        crate::script_context::OutputDatum::None => None,
    }
}

/// The COLLECTION step for one redeemer: build every context the script needs, run no
/// script. Reports the first translation failure (`BadTranslation`) exactly as the
/// per-redeemer `TxInfo` / `ScriptInfo` builders do during evaluation, so calling it for
/// every redeemer BEFORE evaluating any of them reproduces Haskell's
/// `collectPlutusScriptsWithContext` (contexts first, scripts after). The built `TxInfo`
/// lands in `tx_info_cache`, so the later evaluation pass reuses it for free.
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
            tx_info_cache.get_or_build_v1(tx, resolved, slot_config, major_pv)?;
        }
        ScriptLanguage::PlutusV2 => {
            tx_info_cache.get_or_build_v2(tx, resolved, slot_config, major_pv)?;
        }
        ScriptLanguage::PlutusV3 => {
            tx_info_cache.get_or_build_v3(tx, resolved, slot_config, major_pv)?;
        }
        ScriptLanguage::PlutusV4 => {
            tx_info_cache.collect_v4_alone(tx, resolved, r, slot_config, major_pv)?;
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
    let program = decode_script_bytes(r.script_bytes, major_pv)?;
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
    let (ctx_data, spending_datum) =
        build_script_context(tx_info_cache, tx, resolved, r, slot_config, major_pv)?;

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
        if let Some(datum) = &spending_datum {
            write_arg("datum", datum);
        }
        write_arg("redeemer", &plutus_data_to_data(r.redeemer_data));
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
            let redeemer_term = data_const_term(plutus_data_to_data(r.redeemer_data));
            let ctx_term = data_const_term(ctx_data);
            match r.tag {
                RedeemerTag::Spend => {
                    let datum = spending_datum.ok_or_else(|| {
                        PhaseTwoError::Internal(
                            "eval_resolved_redeemer: V1/V2 spend redeemer missing datum"
                                .to_string(),
                        )
                    })?;
                    let datum_term = data_const_term(datum);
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
    crate::scope_check::check_scope(&applied_term, major_pv)?;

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
    let mut trace_log: Vec<Text> = Vec::new();
    let (eval_result, consumed) = run_cek(
        applied_term,
        &version,
        r.language,
        major_pv,
        resolve_applied_costs(cost_models, r.language, major_pv),
        initial_budget,
        &mut trace_log,
    );
    let spent = &mut tx_info_cache.spent;
    spent.cpu = spent.cpu.saturating_add(consumed.cpu);
    spent.mem = spent.mem.saturating_add(consumed.mem);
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
                logs: log_lines(&trace_log, &mut tx_info_cache.log_left),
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
        logs: log_lines(&trace_log, &mut tx_info_cache.log_left),
    })
}

/// How much trace output is written out for all scripts of a transaction, in
/// bytes. It is kept until the transaction is judged.
const MAX_LOG_BYTES: usize = 128 * 1024;

/// The messages a script traced, written out. `trace` costs a constant and the
/// machine only refers to the message, so a script can trace one long text
/// many times: beyond the `left` bytes a last line says how many messages are
/// left out. No verdict depends on them.
fn log_lines(log: &[Text], left: &mut usize) -> Vec<String> {
    let fits = log
        .iter()
        .take_while(|text| {
            // A message counts for its line too, so that empty ones do.
            let needs = text.len() + std::mem::size_of::<String>();
            let fits = needs <= *left;
            *left -= if fits { needs } else { 0 };
            fits
        })
        .count();
    let mut lines: Vec<String> = log[..fits].iter().map(|text| text.to_string()).collect();
    if fits < log.len() {
        lines.push(format!("({} more trace messages)", log.len() - fits));
    }
    lines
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
    trace_log: &mut Vec<Text>,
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
                logs: log_lines(&logs, &mut { MAX_LOG_BYTES }),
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
    crate::scope_check::check_scope(&program.term, major_pv).map_err(ProgramEvalError::Scope)?;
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
        // The parameters of V4 are those of V3 in the same order (`V4/ParamName.hs` and
        // `mkEvaluationContext` of plutus-ledger-api 1.73.0.0).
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
    static SCRIPT_DECODE_CACHE: std::cell::RefCell<ThreadCache> =
        std::cell::RefCell::new(ThreadCache::new(&SCRIPT_DECODE_CACHES));
}

/// What all [`ThreadCache`]s of the process hold. A lookup does not touch it.
static SCRIPT_DECODE_CACHES: AllCaches = AllCaches {
    held: AtomicUsize::new(0),
    threads: AtomicUsize::new(0),
};

/// Only read-modify-write operations change the counts and they guard no other
/// memory, so `Relaxed` is enough: those of one count have one total order.
struct AllCaches {
    /// The sum of [`ThreadCache::room`] over all threads.
    held: AtomicUsize,
    /// The number of caches. It decides who gives up room past the budget; the
    /// bound does not depend on it.
    threads: AtomicUsize,
}

/// A decoded program, the bytes it is weighed at (see [`ThreadCache::insert`]),
/// and the value of [`ThreadCache::inserts`] when it was last looked up.
type CacheEntry = (Program, usize, std::cell::Cell<u64>);

/// One class of a [`ThreadCache`]: the decoded programs, and the heap bytes
/// they hold (everything [`crate::retained::program_retained_bytes`] finds in
/// them, the script bytes that key them, and their map slots).
#[derive(Default)]
struct DecodeCache {
    programs: std::collections::HashMap<Vec<u8>, CacheEntry>,
    /// The sum of the weights in `programs`.
    decoded_bytes: usize,
}

/// The decoded programs one thread keeps.
///
/// # The bound over all threads
///
/// With `N` threads that keep decoded scripts, [`AllCaches::held`] is never above
///
/// ```text
/// SCRIPT_DECODE_CACHES_BUDGET + N * SCRIPT_DECODE_CACHE_SHARE
/// ```
///
/// 256 MiB + `N` * 6 MiB: 334 MiB for 13 threads, 442 for 31, 454 for 33, 682
/// for 71. No race exceeds it. A thread raises the count either by a
/// compare-and-swap that leaves it within the budget, or so that the thread's
/// own part is then no more than its share. So since the count was last within
/// the budget, a thread whose part is larger than it was then has at most its
/// share, and there are `N` of them.
///
/// The count is of the bytes asked of the allocator. Not in it:
/// - what the allocator rounds up: measured at up to 11%, so 371, 491, 504 and
///   757 MiB for the thread counts above;
/// - the unused slots of the maps, at most 8,192 slots in each class of a thread
///   (under 2 MiB), and that only after it has held over 3,584 scripts;
/// - the programs in use outside the cache: one just decoded that is not counted
///   yet or is not kept, and one that was dropped while an evaluation uses it.
struct ThreadCache {
    /// Index 0: decoded with no constant-type bound (protocol versions below
    /// 11); index 1: decoded with `mbHeader = 32` (PV >= 11), which refuses
    /// some scripts the first accepts, so the two never share an entry.
    classes: [DecodeCache; 2],
    /// This cache's part of the count. It is what the entries weigh, and past
    /// the budget also what is left of dropped entries that were heavier than
    /// needed: the next scripts take that up before anything else is dropped.
    room: usize,
    /// The number of inserts so far, the clock for what was looked up last. As
    /// lookups do not advance it, a script looked up again and again is written
    /// to once per insert, not once per lookup.
    inserts: u64,
    /// The counts this cache is part of: [`SCRIPT_DECODE_CACHES`], but for tests
    /// that need their own.
    all: &'static AllCaches,
}

impl ThreadCache {
    fn new(all: &'static AllCaches) -> Self {
        all.threads.fetch_add(1, Relaxed);
        Self {
            classes: Default::default(),
            room: 0,
            inserts: 0,
            all,
        }
    }

    fn get(&self, class: usize, bytes: &[u8]) -> Option<Program> {
        let (program, _, last_used) = self.classes[class].programs.get(bytes)?;
        if last_used.get() != self.inserts {
            last_used.set(self.inserts);
        }
        Some(program.clone())
    }

    /// The weight of all entries, of both classes.
    fn held(&self) -> usize {
        self.classes.iter().map(|c| c.decoded_bytes).sum()
    }

    /// Keep `program`, weighed at `weight` bytes, and drop entries where a
    /// limit asks for it:
    ///
    /// - The thread holds at most [`SCRIPT_DECODE_CACHE_CAP`] entries and
    ///   [`SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES`], both classes together.
    ///   At one of these it drops entries until it is an eighth below.
    /// - Where the entry does not fit in what is left of
    ///   [`SCRIPT_DECODE_CACHES_BUDGET`], a thread that has more than an even
    ///   part of the budget goes down by the entry's weight. One that has less
    ///   keeps what it has, and can come up to [`SCRIPT_DECODE_CACHE_SHARE`].
    ///   The thread drops what no longer fits in that with the new entry.
    ///
    /// So while the budget is used up, the threads with the most give up as much
    /// as they decode anew, a little for a small script, and the others can take
    /// that up. Past the budget some thread has more than an even part, so the
    /// count can always come back. If every thread gave up room, the smallest
    /// caches would, for they decode the most, and they would stay small. A busy
    /// thread has its share however much idle threads hold.
    ///
    /// The entries looked up longest ago go first, so that the popular scripts
    /// stay. The map's own order would not do: it stays the same, so the same
    /// scripts would go each time, popular or not. Dropping only some entries,
    /// rather than clearing the cache, matters for a working set larger than the
    /// cache: then the scripts cycle, and after a clear every one of them misses
    /// again.
    ///
    /// The first new script at PV >= 11 drops all entries of the class below
    /// it. After the hard fork nothing looks them up, and a thread that stays
    /// under its limits would otherwise keep them for good. (A rollback over
    /// the fork decodes them again.)
    ///
    /// An entry heavier than the room the thread has is not kept at all, so the
    /// bound holds whatever the largest script a transaction can carry.
    ///
    /// `bytes` are not in the cache: the caller has just looked.
    fn insert(&mut self, class: usize, bytes: &[u8], program: Program, weight: usize) {
        debug_assert!(!self.classes[class].programs.contains_key(bytes));
        self.inserts += 1;
        if class == 1 {
            let old = std::mem::take(&mut self.classes[0]);
            let old_bytes = old.decoded_bytes;
            drop(old);
            self.all.held.fetch_sub(old_bytes, Relaxed);
            self.room -= old_bytes;
        }
        if weight > SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES {
            return;
        }
        let len = self.classes.iter().map(|c| c.programs.len()).sum::<usize>();
        if len >= SCRIPT_DECODE_CACHE_CAP
            || self.held() + weight > SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES
        {
            self.drop_entries(
                SCRIPT_DECODE_CACHE_CAP - SCRIPT_DECODE_CACHE_CAP / 8,
                (SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES - SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES / 8)
                    .saturating_sub(weight),
            );
        }
        // The count changes in one step, from the old room to the new one, so
        // that no other thread takes what was dropped in between.
        let (old_room, needed) = (self.room, self.held() + weight);
        let within_budget = |all: usize| {
            Some(all - old_room + needed).filter(|&sum| sum <= SCRIPT_DECODE_CACHES_BUDGET)
        };
        if self
            .all
            .held
            .fetch_update(Relaxed, Relaxed, within_budget)
            .is_ok()
        {
            self.room = needed;
        } else {
            let even_part = SCRIPT_DECODE_CACHES_BUDGET / self.all.threads.load(Relaxed).max(1);
            let kept = if old_room > even_part {
                old_room.saturating_sub(weight)
            } else {
                old_room
            };
            let room = kept.max(needed.min(SCRIPT_DECODE_CACHE_SHARE));
            if weight > room {
                return;
            }
            self.drop_entries(usize::MAX, room - weight);
            if room > old_room {
                self.all.held.fetch_add(room - old_room, Relaxed);
            } else {
                self.all.held.fetch_sub(old_room - room, Relaxed);
            }
            self.room = room;
        }
        let class = &mut self.classes[class];
        class.decoded_bytes += weight;
        class
            .programs
            .insert(bytes.to_vec(), (program, weight, self.inserts.into()));
    }

    /// Drop entries, those of the class below PV 11 first and in each class those
    /// looked up longest ago, until at most `max_len` entries and `max_bytes` are
    /// left.
    fn drop_entries(&mut self, max_len: usize, max_bytes: usize) {
        use std::cmp::Reverse;
        let mut len = self.classes.iter().map(|c| c.programs.len()).sum::<usize>();
        let mut held = self.held();
        for class in &mut self.classes {
            if len <= max_len && held <= max_bytes {
                return;
            }
            // A heap, not a sort: past the budget this runs for each new script,
            // mostly to drop a few of many.
            let entries: Vec<_> = class.programs.iter().collect();
            let mut oldest: std::collections::BinaryHeap<_> = entries
                .iter()
                .enumerate()
                .map(|(i, (_, (_, _, last_used)))| Reverse((last_used.get(), i)))
                .collect();
            let mut keys = Vec::new();
            while len > max_len || held > max_bytes {
                let Some(Reverse((_, i))) = oldest.pop() else {
                    break;
                };
                let (key, (_, weight, _)) = entries[i];
                len -= 1;
                held -= weight;
                keys.push(key.clone());
            }
            for key in keys {
                if let Some((_, weight, _)) = class.programs.remove(&key) {
                    class.decoded_bytes -= weight;
                }
            }
        }
    }
}

/// A thread that ends frees its cache, and then takes it off the count.
impl Drop for ThreadCache {
    fn drop(&mut self) {
        self.classes = Default::default();
        self.all.held.fetch_sub(self.room, Relaxed);
        self.all.threads.fetch_sub(1, Relaxed);
    }
}

/// Bound on distinct cached scripts per thread (popular mainnet validators
/// number in the hundreds; the cap is a memory backstop, not a working-set
/// limit). On overflow some entries are dropped (see [`ThreadCache::insert`]).
const SCRIPT_DECODE_CACHE_CAP: usize = 4096;

/// A decode whose constants hold more than this many heap bytes (as
/// [`crate::retained::retained_bytes`] measures them) is not kept.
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

/// Bound on the heap bytes one thread's cache holds, both classes together: all
/// that every entry's decoded program holds, measured by walking it
/// ([`crate::retained::program_retained_bytes`]: term nodes, constants, types,
/// `data` trees, integer digits, vector capacities), plus its key bytes and map
/// slot. On overflow some entries are dropped, as when the count cap is reached
/// (see [`ThreadCache::insert`]). What all threads hold together has a bound of
/// its own, see [`ThreadCache`].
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
const SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;

/// What the caches of all threads may hold together before a thread that wants
/// to keep one more script has to drop some of its own, unless it holds less
/// than [`SCRIPT_DECODE_CACHE_SHARE`]. Enough for four full caches; many
/// threads (the tokio workers that admit transactions, the block-apply thread,
/// the phase-2 pools) decode the same popular scripts, each for itself.
const SCRIPT_DECODE_CACHES_BUDGET: usize = 256 * 1024 * 1024;

/// What each thread may hold however much the others do: about 16 real
/// validators of the fixtures' sizes, and more than the heaviest entry a 16 KiB
/// transaction can make (a term node is at least four bits of script and at
/// most about 160 bytes of heap, so about 5 MiB). The part of the bound that
/// grows with the number of threads, see [`ThreadCache`].
const SCRIPT_DECODE_CACHE_SHARE: usize = 6 * 1024 * 1024;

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
/// and the caches of all threads together are bounded (see [`ThreadCache`]).
fn decode_script_bytes(bytes: &[u8], major_pv: u32) -> Result<Program, PhaseTwoError> {
    let class = usize::from(major_pv >= crate::flat::term::VAN_ROSSEM_PV);
    if let Some(prog) = SCRIPT_DECODE_CACHE.with(|c| c.borrow().get(class, bytes)) {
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
        .saturating_add(std::mem::size_of::<(Vec<u8>, CacheEntry)>());
    SCRIPT_DECODE_CACHE.with(|c| {
        c.borrow_mut()
            .insert(class, bytes, prog.clone(), entry_bytes)
    });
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
/// pv`) is NOT applied here; it is the caller's: V1 from PV5, V2 from PV7, V3 from PV9 and V4 from
/// PV12.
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

/// Build the per-version `ScriptContext` as a `Data` value, and with it the
/// datum of the output that a spending redeemer spends.
///
/// `tx_info_cache` supplies the per-language `TxInfo` and its `Data` (see
/// [`TxInfoCache`]): what is made here per redeemer is the purpose and the
/// redeemer alone.
pub(crate) fn build_script_context(
    tx_info_cache: &mut TxInfoCache,
    tx: &Transaction,
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
    r: &ResolvedRedeemer,
    slot_config: &SlotConfig,
    major_pv: u32,
) -> Result<(crate::data::Data, Option<crate::data::Data>), PhaseTwoError> {
    // The validity-range upper-bound closure in the V1/V2 ScriptContext is
    // era-gated (#772): Conway+ (PV >= 9) makes a finite upper bound exclusive
    // (`strictUpperBound`), while Alonzo/Babbage keep a ttl-only finite upper
    // bound inclusive (`PV1.to`). See `PosixTimeRange::to_data`.
    let datum = |inputs: &[_], datums: &[_]| match &r.purpose {
        ScriptPurpose::Spending(out_ref) => spending_datum(inputs, datums, out_ref),
        _ => None,
    };
    Ok(match r.language {
        ScriptLanguage::PlutusV1 => {
            let tx_info = tx_info_cache.get_or_build_v1(tx, resolved, slot_config, major_pv)?;
            (
                script_context_v1(tx_info.data.clone(), &r.purpose),
                datum(&tx_info.info.inputs, &tx_info.info.data),
            )
        }
        ScriptLanguage::PlutusV2 => {
            let tx_info = tx_info_cache.get_or_build_v2(tx, resolved, slot_config, major_pv)?;
            (
                script_context_v2(tx_info.data.clone(), &r.purpose),
                datum(&tx_info.info.inputs, &tx_info.info.data),
            )
        }
        ScriptLanguage::PlutusV4 => {
            tx_info_cache.collect_v4_alone(tx, resolved, r, slot_config, major_pv)?;
            let Some(info) = &tx_info_cache.v4 else {
                return Err(PhaseTwoError::Internal("the TxInfo was just built".into()));
            };
            let datums = tx_info_cache.guard_datums.get(&r.script_hash).cloned();
            let top = tx_info_cache.top.as_ref().zip(datums);
            (
                populate_v4::script_context(tx, info, r, top, major_pv)?,
                None,
            )
        }
        ScriptLanguage::PlutusV3 => {
            let tx_info = tx_info_cache.get_or_build_v3(tx, resolved, slot_config, major_pv)?;
            let datum = datum(&tx_info.info.inputs, &tx_info.info.datums);
            let script_info = purpose_to_script_info_v3(r, datum.clone());
            let redeemer = plutus_data_to_data(r.redeemer_data);
            (
                script_context_v3(tx_info.data.clone(), redeemer, &script_info),
                datum,
            )
        }
    })
}

/// Lift a [`ScriptPurpose`] into a V3 [`ScriptInfo`]. The two enums
/// share constructors for Minting / Rewarding / Certifying / Voting
/// / Proposing. `Spending` differs: V3 has the datum here, if there is one
/// (`Cardano.Ledger.Conway.TxInfo.scriptPurposeToScriptInfo`), as the canonical
/// structural `Data` (`transDatum = PV2.Datum . dataToBuiltinData .
/// getPlutusData`), never the bytes on the wire.
fn purpose_to_script_info_v3(r: &ResolvedRedeemer, datum: Option<crate::data::Data>) -> ScriptInfo {
    match &r.purpose {
        ScriptPurpose::Minting(h) => ScriptInfo::Minting(*h),
        ScriptPurpose::Spending(out_ref) => ScriptInfo::Spending {
            out_ref: out_ref.clone(),
            datum,
        },
        ScriptPurpose::Rewarding(c) => ScriptInfo::Rewarding(c.clone()),
        ScriptPurpose::Certifying(idx, c) => ScriptInfo::Certifying(*idx, c.clone()),
        ScriptPurpose::Voting(v) => ScriptInfo::Voting(v.clone()),
        ScriptPurpose::Proposing(idx, p) => ScriptInfo::Proposing(*idx, p.clone()),
        // Dijkstra `DijkstraGuarding(ScriptHash)`, Sum 6.
        ScriptPurpose::Guarding(h) => ScriptInfo::Guarding(*h),
    }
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
    /// What a script traced is written out up to a limit, and then counted.
    #[test]
    fn the_log_is_written_out_up_to_a_limit() {
        let text = Text::from("a".repeat(976)); // 1,000 bytes with its line
        let of = |n: usize, left: &mut usize| log_lines(&vec![text.clone(); n], left);
        let mut left = 10_500;
        assert_eq!(of(0, &mut left), Vec::<String>::new());
        assert_eq!(of(4, &mut left), vec![text.to_string(); 4]);
        assert_eq!(left, 6_500);
        // The next script of the transaction has what is left.
        let long = of(100_000, &mut left);
        assert_eq!(long.len(), 7);
        assert_eq!(long[6], "(99994 more trace messages)");
        assert_eq!(of(3, &mut left), ["(3 more trace messages)"]);
        let empty = vec![Text::from(""); 100_000];
        assert_eq!(log_lines(&empty, &mut 2_400).len(), 101);
    }

    /// The scripts of a transaction share one limit.
    #[test]
    fn the_log_limit_is_for_the_transaction() {
        let message = "a".repeat(6_000);
        let (mut tx, mut resolved) = minimal_v3_setup(trace_then_unit_v3_script(&message));
        for index in 1..60 {
            let mut input = resolved[0].clone();
            input.0.index = index;
            tx.body.inputs.push(input.0.clone());
            resolved.push(input);
            let mut redeemer = tx.witness_set.redeemers[0].clone();
            redeemer.index = index;
            tx.witness_set.redeemers.push(redeemer);
        }
        let mut cache = TxInfoCache::new();
        let redeemers = crate::redeemer_resolve::resolve_redeemers(&tx, &resolved, 10).unwrap();
        let logs: Vec<Vec<String>> = redeemers
            .iter()
            .map(|r| {
                let budget = ExBudget {
                    cpu: 1_000_000_000,
                    mem: 1_000_000,
                };
                let slots = slot_cfg();
                let run =
                    eval_resolved_redeemer(&tx, &resolved, r, &slots, budget, None, 10, &mut cache);
                run.unwrap().logs
            })
            .collect();
        assert_eq!(logs.len(), 60);
        assert_eq!(logs[0], [message]);
        assert_eq!(logs[59], ["(1 more trace messages)"]);
        let written: usize = logs.iter().flatten().map(String::len).sum();
        assert!(written <= MAX_LOG_BYTES + 60 * 40, "{written}");
    }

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
        let d = Data::I(7.into());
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
            let c = &c.borrow().classes[class];
            (c.programs.len(), c.decoded_bytes)
        })
    }

    fn is_cached(class: usize, bytes: &[u8]) -> bool {
        SCRIPT_DECODE_CACHE.with(|c| c.borrow().classes[class].programs.contains_key(bytes))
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

    /// Work that must not wait: with the permit taken by another thread it is void, whatever it
    /// made of the decode that failed; with the permit free it keeps it to its end.
    #[test]
    fn work_that_must_not_wait_is_void_when_a_decode_in_it_needed_the_taken_permit() {
        use crate::big_decode::{
            holds, result_is_void, try_reserve, wait_until_free, without_waiting, Busy,
            BIG_DECODE_NODES,
        };
        let large = list_of_bools_script(usize::try_from(BIG_DECODE_NODES).unwrap());
        let small = list_of_bools_script(100);
        let check = |script: &[u8]| {
            validate_script_well_formed(script, ScriptLanguage::PlutusV2, 10).is_ok()
        };

        let (taken, is_taken) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let _permit = loop {
                if let Some(permit) = try_reserve() {
                    break permit;
                }
                wait_until_free();
            };
            taken.send(()).unwrap();
            let _ = released.recv();
        });
        is_taken.recv().unwrap();
        assert_eq!(without_waiting(|| check(&large)), Err(Busy));
        // Its last decode went well, and it says nothing of the first.
        let mixed = || {
            check(&large);
            check(&small)
        };
        assert_eq!(without_waiting(mixed), Err(Busy));
        // Told inside, for what logs a verdict, and over outside.
        let _ = without_waiting(|| {
            assert!(!result_is_void());
            check(&large);
            assert!(result_is_void());
        });
        assert!(!result_is_void());
        assert_eq!(without_waiting(|| check(&small)), Ok(true));
        // Void inside is void outside, and only there.
        let nested = || {
            assert_eq!(without_waiting(|| check(&large)), Err(Busy));
            assert_eq!(without_waiting(|| check(&small)), Ok(true));
        };
        assert_eq!(without_waiting(nested), Err(Busy));
        assert_eq!(without_waiting(|| check(&small)), Ok(true));
        drop(release);
        other.join().unwrap();

        // Other tests of this process take it for a moment each.
        let work = || {
            assert!(!holds());
            let ok = check(&large);
            assert!(!ok || holds(), "for the rest of the work");
            ok
        };
        while without_waiting(work) != Ok(true) {
            wait_until_free();
        }
        assert!(!holds());
        // Afterwards the thread waits again as any other.
        assert!(check(&large));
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

    /// Distinct term-only scripts cannot add up past the thread's budget, in
    /// either class.
    #[test]
    fn decode_cache_bounds_the_term_nodes_it_holds() {
        // Tests that run at the same time may use up the process's budget.
        decode_on_own_count(own_count());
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
            let sum: usize = SCRIPT_DECODE_CACHE.with(|c| {
                c.borrow().classes[class]
                    .programs
                    .values()
                    .map(|e| e.1)
                    .sum()
            });
            assert_eq!(held, sum, "PV{pv}");
        }
    }

    /// An entry heavier than the thread's budget is refused outright, and leaves
    /// what the class already holds alone.
    #[test]
    fn decode_cache_refuses_an_entry_heavier_than_the_class_budget() {
        let small = term_only_script(3);
        let program = Program::from_cbor(&small).expect("decodes");
        let mut cache = ThreadCache::new(own_count());
        cache.insert(0, &small, program.clone(), 1_000);
        cache.insert(
            0,
            b"heavy",
            program,
            SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES + 1,
        );
        let cache = &cache.classes[0];
        assert_eq!(cache.programs.len(), 1);
        assert!(cache.programs.contains_key(&small));
        assert!(!cache.programs.contains_key(b"heavy".as_slice()));
        assert_eq!(cache.decoded_bytes, 1_000);
    }

    /// A count for one test's caches, apart from the process's.
    fn own_count() -> &'static AllCaches {
        Box::leak(Box::new(AllCaches {
            held: AtomicUsize::new(0),
            threads: AtomicUsize::new(0),
        }))
    }

    /// Give this thread an empty decode cache that is part of `all` only.
    fn decode_on_own_count(all: &'static AllCaches) {
        SCRIPT_DECODE_CACHE.with(|c| *c.borrow_mut() = ThreadCache::new(all));
    }

    fn any_program() -> Program {
        Program::from_cbor(&term_only_script(3)).expect("decodes")
    }

    const MIB: usize = 1024 * 1024;

    /// What `n` threads may hold together (see [`ThreadCache`]).
    fn bound(n: usize) -> usize {
        256 * MIB + n * 6 * MIB
    }

    /// Insert distinct scripts of `weight` until `cache` holds `bytes`, or for
    /// 1,000 scripts. (No panic: some callers have threads waiting for them.)
    fn fill(cache: &mut ThreadCache, class: usize, tag: u8, weight: usize, bytes: usize) {
        for i in 0u32..1_000 {
            if cache.held() >= bytes {
                return;
            }
            let mut key = vec![tag];
            key.extend(i.to_be_bytes());
            cache.insert(class, &key, any_program(), weight);
        }
    }

    /// Many threads, each with more distinct scripts than fit, never hold more
    /// than the bound together, read after every insert; and the count is back
    /// at zero when they have ended.
    #[test]
    fn the_caches_of_all_threads_stay_within_one_bound() {
        for n in [13usize, 31, 33, 71] {
            let all = own_count();
            let highest = AtomicUsize::new(0);
            let highest_of_one = AtomicUsize::new(0);
            let not_kept = AtomicUsize::new(0);
            let barrier = std::sync::Barrier::new(n);
            std::thread::scope(|s| {
                for t in 0..n {
                    let (highest, highest_of_one) = (&highest, &highest_of_one);
                    let (not_kept, barrier) = (&not_kept, &barrier);
                    // Nothing in here panics: the others would wait for ever.
                    s.spawn(move || {
                        let program = any_program();
                        let mut cache = ThreadCache::new(all);
                        barrier.wait();
                        for i in 0..600usize {
                            // 0.25 to 3.75 MiB, over 1 GiB for each thread.
                            let weight = (1 + (i * 7 + t) % 15) * MIB / 4;
                            cache.insert(1, &i.to_be_bytes(), program.clone(), weight);
                            highest.fetch_max(all.held.load(Relaxed), Relaxed);
                            highest_of_one.fetch_max(cache.held(), Relaxed);
                            if cache.get(1, &i.to_be_bytes()).is_none() {
                                not_kept.fetch_add(1, Relaxed);
                            }
                        }
                        // All caches are alive here.
                        barrier.wait();
                    });
                }
            });
            let highest = highest.load(Relaxed);
            assert!(highest <= bound(n), "{n} threads held {highest} bytes");
            assert!(
                highest > 200 * MIB,
                "{n} threads used the budget: {highest} bytes"
            );
            assert!(highest_of_one.load(Relaxed) <= SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES);
            assert_eq!(not_kept.load(Relaxed), 0, "{n} threads: just decoded");
            assert_eq!(all.held.load(Relaxed), 0, "{n} threads have ended");
        }
    }

    /// The bound's worst case, step by step: idle threads use up the budget, then
    /// every other thread takes its share, and no more.
    #[test]
    fn past_the_budget_a_thread_gets_its_share_and_no_more() {
        let all = own_count();
        let mut idle: Vec<_> = (0..4).map(|_| ThreadCache::new(all)).collect();
        for cache in &mut idle {
            fill(cache, 1, 0, MIB, 64 * MIB);
        }
        assert_eq!(all.held.load(Relaxed), 256 * MIB);
        let mut busy: Vec<_> = (0..27).map(|_| ThreadCache::new(all)).collect();
        for cache in &mut busy {
            fill(cache, 1, 1, MIB, 6 * MIB);
            assert_eq!(cache.held(), 6 * MIB);
            cache.insert(1, b"one more", any_program(), MIB);
            assert!(cache.held() <= 6 * MIB, "{} bytes", cache.held());
            assert!(cache.get(1, b"one more").is_some());
            // Heavier than the share: used, not kept.
            cache.insert(1, b"heavy", any_program(), 6 * MIB + 1);
            assert!(cache.get(1, b"heavy").is_none());
        }
        assert!(all.held.load(Relaxed) <= bound(31));
    }

    /// Past the budget by the shares of 27 threads: four caches of 64 MiB, and
    /// the others.
    fn past_the_budget(all: &'static AllCaches) -> (Vec<ThreadCache>, Vec<ThreadCache>) {
        let mut large: Vec<_> = (0..4).map(|_| ThreadCache::new(all)).collect();
        for cache in &mut large {
            fill(cache, 1, 0, MIB, 64 * MIB);
        }
        let mut others: Vec<_> = (0..27).map(|_| ThreadCache::new(all)).collect();
        for cache in &mut others {
            fill(cache, 1, 1, MIB, 6 * MIB);
        }
        assert_eq!(all.held.load(Relaxed), 418 * MIB);
        (large, others)
    }

    /// With the budget used up, many small scripts take little from a large
    /// cache, although it holds only entries far heavier than they are.
    #[test]
    fn past_the_budget_small_scripts_take_little_from_a_large_cache() {
        let all = own_count();
        let (mut large, _others) = past_the_budget(all);
        let cache = &mut large[0];
        // At the thread's own limit an eighth goes, once.
        cache.insert(1, b"first", any_program(), 1024);
        assert!(cache.held() > 55 * MIB, "{} bytes", cache.held());
        // Use up what is left of that, so that the next have to make room.
        for i in 0u8..10 {
            if cache.room - cache.held() < MIB {
                break;
            }
            cache.insert(1, &[2, i], any_program(), MIB);
        }
        let heavy = |c: &ThreadCache| {
            c.classes[1]
                .programs
                .values()
                .filter(|e| e.1 == MIB)
                .count()
        };
        let before = heavy(cache);
        assert!(before >= 50, "{before}");
        // 2 MiB of them: that much is kept, and that much is given up.
        fill_n(cache, 3, 1024, 2048);
        let gone = before - heavy(cache);
        assert!((1..=5).contains(&gone), "{gone} of {before} are gone");
        assert!(all.held.load(Relaxed) <= 418 * MIB);
    }

    /// Insert `n` distinct scripts of `weight`.
    fn fill_n(cache: &mut ThreadCache, tag: u8, weight: usize, n: u32) {
        for i in 0..n {
            let mut key = vec![tag];
            key.extend(i.to_be_bytes());
            cache.insert(1, &key, any_program(), weight);
        }
    }

    /// Past the budget, caches with more than an even part give up as much as they
    /// decode anew: together until the count is within the budget, and one alone
    /// down to the even part (256 MiB / 31, so 8 whole MiB) and no further.
    #[test]
    fn past_the_budget_a_cache_gives_up_what_it_decodes_anew() {
        let all = own_count();
        let (mut large, _others) = past_the_budget(all);
        let mut inserts = 0u32;
        while all.held.load(Relaxed) > 256 * MIB && inserts < 1_000 {
            let cache = &mut large[inserts as usize % 4];
            cache.insert(1, &inserts.to_be_bytes(), any_program(), MIB);
            inserts += 1;
        }
        assert_eq!(inserts, 418 - 256, "one MiB for each");
        for cache in &large {
            let held = cache.held() / MIB;
            assert!((22..=24).contains(&held), "{held} MiB");
        }

        let all = own_count();
        let (mut large, _others) = past_the_budget(all);
        for i in 0..200usize {
            large[0].insert(1, &i.to_be_bytes(), any_program(), MIB);
            assert_eq!(large[0].room, 8.max(63usize.saturating_sub(i)) * MIB);
        }
        assert_eq!(large[0].held(), 8 * MIB);
        assert_eq!(all.held.load(Relaxed), (418 - 64 + 8) * MIB);
    }

    /// Past the budget a cache with less than an even part keeps its room however
    /// much it decodes, and takes up what one with more gives up, so that caches
    /// that are used alike come to hold about the same.
    #[test]
    fn past_the_budget_a_small_cache_grows_at_the_expense_of_a_large_one() {
        let all = own_count();
        let mut caches: Vec<_> = (0..8).map(|_| ThreadCache::new(all)).collect();
        for (cache, mib) in caches.iter_mut().zip([64, 64, 64, 40, 6, 6, 6, 6]) {
            fill(cache, 1, 0, MIB, mib * MIB);
        }
        assert_eq!(all.held.load(Relaxed), 256 * MIB);
        // Only the small ones decode: nobody gives up anything.
        for cache in &mut caches[4..] {
            fill_n(cache, 1, MIB, 50);
            assert_eq!(cache.held(), 6 * MIB);
        }
        for i in 0..200u32 {
            for cache in &mut caches {
                cache.insert(1, &i.to_be_bytes(), any_program(), MIB);
            }
            assert!(all.held.load(Relaxed) <= 256 * MIB);
        }
        for cache in &caches {
            let held = cache.held() / MIB;
            assert!((24..=40).contains(&held), "{held} MiB, even is 32");
        }
    }

    /// Threads above their shares that insert at the same moment, with room in
    /// the budget for only some of them, do not go past the budget together.
    #[test]
    fn a_race_for_the_last_room_does_not_exceed_the_budget() {
        const THREADS: usize = 8;
        let all = own_count();
        let highest = AtomicUsize::new(0);
        let start = std::sync::Barrier::new(THREADS);
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                let (highest, start) = (&highest, &start);
                s.spawn(move || {
                    let program = any_program();
                    let mut cache = ThreadCache::new(all);
                    fill(&mut cache, 1, 0, MIB, 32 * MIB);
                    // Few enough that no thread comes down to its share, from
                    // where it may go past the budget.
                    for i in 0..400u32 {
                        if i % 8 == 0 {
                            start.wait();
                        }
                        cache.insert(1, &i.to_be_bytes(), program.clone(), MIB / 4);
                        highest.fetch_max(all.held.load(Relaxed), Relaxed);
                    }
                    start.wait();
                });
            }
        });
        let highest = highest.load(Relaxed);
        assert!(highest > 255 * MIB, "the budget was used up: {highest}");
        assert!(highest <= 256 * MIB, "{highest} bytes");
    }

    /// A busy thread's working set that fits its share is all hits while idle
    /// threads hold the whole budget.
    #[test]
    fn a_busy_thread_keeps_a_working_cache_while_others_hold_the_budget() {
        let all = own_count();
        let mut idle: Vec<_> = (0..4).map(|_| ThreadCache::new(all)).collect();
        for cache in &mut idle {
            fill(cache, 1, 0, MIB, 64 * MIB);
        }
        let mut busy = ThreadCache::new(all);
        let mut hits = 0;
        for _round in 0..5 {
            for script in 0u8..15 {
                if busy.get(1, &[script]).is_some() {
                    hits += 1;
                } else {
                    busy.insert(1, &[script], any_program(), 400 * 1024);
                }
            }
        }
        assert_eq!(hits, 60, "every script after the first round");
        assert!(idle.iter().all(|c| c.held() == 64 * MIB), "left alone");
    }

    /// The first new script at PV >= 11 drops what the thread kept from below
    /// PV 11, also where no limit is near; driven through the decode.
    #[test]
    fn entries_from_below_pv_11_go_once_the_thread_decodes_at_11() {
        for i in 0..5 {
            decode_script_bytes(&term_only_script(10 + i), 10).expect("decodes");
        }
        let (len, held) = decode_cache_class(0);
        assert_eq!(len, 5);
        assert!(held > 0);
        decode_script_bytes(&term_only_script(10), 11).expect("decodes");
        assert_eq!(decode_cache_class(0), (0, 0));
        assert_eq!(decode_cache_class(1).0, 1);
        // Below PV 11 again, as after a rollback: kept again, and the other
        // class stays.
        decode_script_bytes(&term_only_script(10), 10).expect("decodes");
        assert_eq!(decode_cache_class(0).0, 1);
        assert_eq!(decode_cache_class(1).0, 1);
    }

    /// The scripts a thread looks up stay when it drops entries, however many
    /// others pass through, as long as something else can go.
    #[test]
    fn scripts_in_use_stay_when_entries_are_dropped() {
        let mut cache = ThreadCache::new(own_count());
        // Many of them: with a few, an order that ignores the lookups could pass
        // by luck.
        for key in 0u8..30 {
            cache.insert(1, &[key], any_program(), MIB);
        }
        for i in 0u32..500 {
            for key in 0u8..30 {
                assert!(cache.get(1, &[key]).is_some(), "after {i} other scripts");
            }
            cache.insert(1, &i.to_be_bytes(), any_program(), MIB);
        }
        // Not looked up any more, they make room too.
        for i in 500u32..1_000 {
            cache.insert(1, &i.to_be_bytes(), any_program(), MIB);
        }
        let left = (0u8..30).filter(|key| cache.get(1, &[*key]).is_some());
        assert!(left.count() < 30);
    }

    /// Exactly the entries looked up longest ago go, an insert counting as a
    /// lookup, and no more of them than needed.
    #[test]
    fn the_entries_looked_up_longest_ago_go_first() {
        let mut cache = ThreadCache::new(own_count());
        for key in 0u8..64 {
            cache.insert(1, &[key], any_program(), MIB);
        }
        for key in 0u8..10 {
            assert!(cache.get(1, &[key]).is_some());
        }
        // At the limit: down to 56 MiB with the new one, so nine go.
        cache.insert(1, &[64], any_program(), MIB);
        let gone = |cache: &ThreadCache| -> Vec<u8> {
            let held = &cache.classes[1].programs;
            (0..=u8::MAX)
                .filter(|k| !held.contains_key(&[*k][..]))
                .collect()
        };
        let expected: Vec<u8> = (10..19).chain(65..=u8::MAX).collect();
        assert_eq!(gone(&cache), expected);
        // Eight more fit. Then the next nine go, but for one just looked up.
        for key in 65u8..73 {
            cache.insert(1, &[key], any_program(), MIB);
        }
        assert!(cache.get(1, &[20]).is_some());
        cache.insert(1, &[73], any_program(), MIB);
        let expected: Vec<u8> = (10..20).chain(21..29).chain(74..=u8::MAX).collect();
        assert_eq!(gone(&cache), expected);
    }

    /// Both classes count towards one limit of the thread, and the class below
    /// PV 11 makes room first.
    #[test]
    fn both_classes_share_the_limit_of_a_thread_and_the_old_one_goes_first() {
        let all = own_count();
        let mut cache = ThreadCache::new(all);
        fill(&mut cache, 1, 1, MIB, 40 * MIB);
        fill(&mut cache, 0, 0, MIB, 64 * MIB);
        assert_eq!(cache.held(), 64 * MIB);
        cache.insert(0, b"one more", any_program(), MIB);
        assert_eq!(cache.held(), 56 * MIB);
        assert_eq!(cache.classes[1].decoded_bytes, 40 * MIB);
        assert_eq!(all.held.load(Relaxed), 56 * MIB);
    }

    /// After any sequence of inserts, in both classes and with other caches
    /// that come and go, the count is the sum of the rooms, no cache holds more
    /// than its room, and within the budget the count is what is really held.
    #[test]
    fn the_count_is_the_sum_of_what_is_held_after_a_random_sequence() {
        let all = own_count();
        let mut caches: Vec<_> = (0..12).map(|_| ThreadCache::new(all)).collect();
        // xorshift64: the same sequence in every run.
        let mut x = 0x2265_2265_2265_2265u64;
        let mut next = |below: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % below) as usize
        };
        let real = |caches: &[ThreadCache]| -> usize {
            let classes = caches.iter().flat_map(|c| &c.classes);
            classes.flat_map(|c| c.programs.values()).map(|e| e.1).sum()
        };
        for step in 0u32..20_000 {
            let i = next(12);
            if next(500) == 0 {
                caches[i] = ThreadCache::new(all);
            }
            let class = usize::from(next(20) != 0);
            // Mostly ordinary, sometimes tiny, or heavier than a limit.
            let weight = match next(40) {
                0 => next(70 << 20),
                1..=5 => next(300),
                _ => next(3 << 20),
            };
            caches[i].insert(class, &step.to_be_bytes(), any_program(), weight);
            let rooms: usize = caches.iter().map(|c| c.room).sum();
            assert_eq!(all.held.load(Relaxed), rooms, "step {step}");
            for c in &caches {
                assert!(c.held() <= c.room, "step {step}");
            }
            let held: usize = caches.iter().map(|c| c.held()).sum();
            assert_eq!(held, real(&caches), "step {step}");
            assert!(rooms <= bound(12), "step {step}: {rooms} bytes");
        }
        // Within the budget nothing is counted but the entries.
        caches.truncate(3);
        for (i, cache) in (0u32..).zip(&mut caches) {
            cache.insert(1, &i.to_be_bytes()[1..], any_program(), 1);
        }
        assert_eq!(all.held.load(Relaxed), real(&caches));
        drop(caches);
        assert_eq!(all.held.load(Relaxed), 0);
    }

    /// The cache a thread decodes into is on the process's count, and a thread
    /// that ends takes its cache off the count.
    #[test]
    fn a_thread_that_ends_takes_its_cache_off_the_count() {
        let all = own_count();
        std::thread::spawn(move || {
            SCRIPT_DECODE_CACHE.with(|c| {
                assert!(std::ptr::eq(c.borrow().all, &SCRIPT_DECODE_CACHES));
            });
            // Other tests of this process may use that one at this moment.
            decode_on_own_count(all);
            decode_script_bytes(&term_only_script(15_700), 11).expect("decodes");
            let (_, held) = decode_cache_class(1);
            assert!(held > 2 * MIB, "{held} bytes");
            assert_eq!(all.held.load(Relaxed), held);
        })
        .join()
        .expect("thread");
        assert_eq!(all.held.load(Relaxed), 0);
        assert_eq!(all.threads.load(Relaxed), 0);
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
            required_top_level_guards: Vec::new(),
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
            plutus_v4_scripts: Vec::new(),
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
                Rc::new(Term::Const(Constant::String(msg.to_string().into()))),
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
                    Rc::new(Term::Const(Constant::String(msg.to_string().into()))),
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
                Rc::new(Term::Const(Constant::String(msg.to_string().into()))),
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

    /// The one redeemer of a transaction.
    fn only_redeemer<'a>(
        tx: &'a Transaction,
        resolved: &'a [(PrimTxIn, PrimTxOut, Vec<u8>)],
    ) -> ResolvedRedeemer<'a> {
        let mut all = crate::redeemer_resolve::resolve_redeemers(tx, resolved, 10)
            .expect("redeemer resolves");
        assert_eq!(all.len(), 1);
        all.remove(0)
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
            required_top_level_guards: Vec::new(),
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
            plutus_v4_scripts: Vec::new(),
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
        (tx, resolved)
    }

    /// The contexts of a transaction's redeemers hold one `TxInfo`, and a datum
    /// that several spent outputs have is the one in the `TxInfo`.
    #[test]
    fn the_contexts_of_a_transaction_share_its_info_and_datums() {
        use crate::data::Data;
        use dugite_primitives::transaction::{OutputDatum, PlutusData};
        let (mut tx, mut resolved) = minimal_v3_setup(trace_then_unit_v3_script("x"));
        let datum = PlutusData::Constr(0, vec![PlutusData::Bytes(vec![7; 100])]);
        let cbor = plutus_data_to_data(&datum).to_cbor().unwrap();
        tx.witness_set.plutus_data = vec![datum];
        resolved[0].1.datum = OutputDatum::DatumHash(dugite_primitives::hash::blake2b_256(&cbor));
        let mut second = resolved[0].clone();
        second.0.index = 1;
        tx.body.inputs.push(second.0.clone());
        resolved.push(second);
        let mut third = resolved[0].clone();
        third.0.index = 2;
        third.1.datum = OutputDatum::InlineDatum {
            data: PlutusData::Integer(5.into()),
            raw_cbor: None,
        };
        tx.body.inputs.push(third.0.clone());
        resolved.push(third);
        for index in [1, 2] {
            let mut redeemer = tx.witness_set.redeemers[0].clone();
            redeemer.index = index;
            tx.witness_set.redeemers.push(redeemer);
        }

        let mut cache = TxInfoCache::new();
        let redeemers = crate::redeemer_resolve::resolve_redeemers(&tx, &resolved, 10).unwrap();
        let fields = |d: &Data| match d {
            Data::Constr(_, fields) => fields.clone(),
            other => panic!("{other:?}"),
        };
        let mut contexts: Vec<_> = redeemers
            .iter()
            .map(|r| {
                let built =
                    build_script_context(&mut cache, &tx, &resolved, r, &slot_cfg(), 10).unwrap();
                (
                    fields(&built.0),
                    built.1.expect("the spent output has a datum"),
                )
            })
            .collect();
        assert_eq!(contexts.len(), 3);
        let other = contexts.pop().unwrap();
        assert_eq!(other.1, plutus_data_to_data(&PlutusData::Integer(5.into())));
        assert_ne!(contexts[0].0, contexts[1].0, "they differ in the purpose");
        let info = fields(&contexts[0].0[0]);
        assert!(info.same(&fields(&contexts[1].0[0])));
        let Data::Map(datums) = &info[10] else {
            panic!("the datums are a map");
        };
        for (context, datum) in &contexts {
            let info = fields(&context[2]);
            assert_eq!(info[1], Data::constr(0, vec![datum.clone()]));
            assert!(fields(datum).same(&fields(&datums[0].1)));
        }
    }

    /// The V3 arm of the collection pass builds the V3 `TxInfo` and reports its failure.
    /// A reference input that is not in the resolved set cannot be translated.
    #[test]
    fn collect_context_v3_arm_builds_txinfo_and_reports_a_translation_failure() {
        let script_cbor = trace_then_unit_v3_script("x");
        let (tx, resolved) = minimal_v3_setup(script_cbor);
        let r = only_redeemer(&tx, &resolved);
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
        let (tx, resolved) = minimal_v3_setup(script_cbor);
        let r = only_redeemer(&tx, &resolved);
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
        let (tx, resolved) = minimal_v3_setup(script_cbor);
        let r = only_redeemer(&tx, &resolved);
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
        let (tx, resolved) = minimal_v3_setup(script_cbor);
        let r = only_redeemer(&tx, &resolved);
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
    // One argument and a unit result, as V3; the context is a different one,
    // which `tests/dijkstra_script_contexts.rs` compares. These tests run a
    // REFERENCE script and pin the language-availability gate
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
            required_top_level_guards: Vec::new(),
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
            plutus_v4_scripts: Vec::new(),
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
        (tx, resolved)
    }

    /// Acceptance criterion 2: "A Dijkstra tx with a V4 REFERENCE script
    /// resolves and evaluates." Mirrors
    /// `smoke_v3_unit_script_runs_and_returns_unit` but through the
    /// reference-script path (the only real on-chain V4 script source) at
    /// major_pv=12 (Dijkstra — PlutusV4's `ledger_language_introduced_in`).
    #[test]
    fn smoke_v4_ref_script_runs_and_returns_unit() {
        let script_cbor = unit_returning_v3_script(); // shape-identical for V4
        let (tx, resolved) = minimal_v4_ref_script_setup(script_cbor);
        let r = only_redeemer(&tx, &resolved);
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
            term: Term::Lam(Rc::new(Term::Const(Constant::Integer(7.into())))),
        };
        let script_cbor = program.to_cbor().unwrap();
        let (tx, resolved) = minimal_v4_ref_script_setup(script_cbor);
        let r = only_redeemer(&tx, &resolved);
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
        let (tx, resolved) = minimal_v4_ref_script_setup(script_cbor);
        let r = only_redeemer(&tx, &resolved);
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
        let (tx, resolved) = minimal_v4_ref_script_setup(unit_returning_v3_script());
        let r = only_redeemer(&tx, &resolved);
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
        let (tx2, resolved2) = minimal_v4_ref_script_setup(unit_returning_v3_script());
        let r2 = only_redeemer(&tx2, &resolved2);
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
        let (tx3, resolved3) = minimal_v4_ref_script_setup(unit_returning_v3_script());
        let r3 = only_redeemer(&tx3, &resolved3);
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
                    Rc::new(Term::Const(Constant::Integer(256.into()))),
                )),
                Rc::new(Term::Const(Constant::ByteString(vec![].into()))),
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
            crate::machine::Value::Const(Constant::ByteString(ref b)) if **b == [0u8]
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
