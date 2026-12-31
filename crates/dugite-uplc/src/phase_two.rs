//! Phase-2 transaction evaluator — the entry point that
//! [`dugite_ledger::plutus`] calls per tx to validate every Plutus
//! redeemer in the witness set.
//!
//! ## API shape
//!
//! `eval_phase_two_raw` keeps the signature of the `aiken-lang/uplc`
//! function this crate REPLACED, which is why the ledger-side switch was a
//! one-line import change. That is the only remaining connection: the
//! evaluator is dugite's, and nothing in this crate treats Aiken as a
//! correctness reference (see #970). The signature is:
//!
//! ```text
//! fn eval_phase_two_raw(
//!     tx_cbor: &[u8],
//!     utxos: &[(Vec<u8>, Vec<u8>)],     // (input_cbor, output_cbor) pairs
//!     cost_models_cbor: Option<&[u8]>,
//!     initial_budget: (u64, u64),       // (cpu, mem)
//!     slot_config: SlotConfig,
//!     major_pv: u32,                    // selects V1/V2 BuiltinSemanticsVariant
//!     run_phase_one: bool,
//!     with_redeemer: impl FnMut(&Redeemer),
//! ) -> Result<Vec<RedeemerResult>, PhaseTwoError>;
//! ```
//!
//! ## Implementation status
//!
//! The full byte-exact phase-2 evaluator requires:
//!
//! - Decoding tx + UTxO map (have via `dugite-serialization`)
//! - Building the per-version `TxInfo` from those (V1/V2 = subset of
//!   V3; V3 lands here)
//! - For each redeemer: resolve script + datum, build ScriptContext,
//!   encode to Data, apply args, evaluate via CEK with budget tracker,
//!   and record consumed ExUnits.
//!
//! This module currently lands the **API surface** + a `tx_info`
//! builder skeleton. The end-to-end wire-up arrives in follow-on
//! commits so callers can switch their import once and progress
//! happens incrementally underneath. Calling [`eval_phase_two_raw`]
//! today returns [`PhaseTwoError::NotImplemented`].
//!
//! Once the full path lands, dugite-ledger drops the
//! `uplc = { git = aiken-lang/aiken.git }` workspace dep and the
//! transitive `pallas-*` chain comes with it.

use crate::cost_models::{decode_cost_models_cbor, CostModels};
use crate::eval_redeemer::TxInfoCache;
use crate::machine::cost::ExBudget;
use crate::redeemer_resolve::{resolve_level, Provided, ResolvedRedeemer, ScriptLanguage};
use dugite_primitives::transaction::{Transaction, TransactionInput, TransactionOutput};

/// Slot config — `(network_start_unix_seconds, slot_zero_offset,
/// slot_length_ms, safe_zone_horizon_slot)`. Mirrors the Cardano
/// `SlotConfig` used to translate slots ↔ POSIX time for
/// `txValidRange` in TxInfo.
///
/// `safe_zone_horizon_slot` is the **exclusive** upper-bound slot past
/// which slot→POSIX translation must fail with
/// [`PhaseTwoError::TimeTranslationPastHorizon`]. Mirrors Haskell
/// `Ouroboros.Consensus.HardFork.History.Qry.guardEnd`:
/// `guard $ p b` where `p = \end -> absSlot < boundSlot end`.
///
/// `None` means **unbounded** (no horizon enforcement) — only safe to
/// use for tests, never in production. The dugite-ledger caller is
/// responsible for plumbing the correct horizon from `EraHistory
/// ::safe_zone_horizon_slot(ledger_tip)`. See
/// `crates/dugite-consensus/src/era_history.rs` for the canonical
/// formula and `audit-findings/2026-05-28-skill-self-audit.md` for the
/// Round-1 P0 regression this enforces against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotConfig {
    pub network_start_unix_seconds: u64,
    pub slot_zero_offset: u64,
    pub slot_length_ms: u32,
    pub safe_zone_horizon_slot: Option<u64>,
}

/// The "fully decoded" inputs to phase-2 evaluation. Constructed once at
/// the top of [`eval_phase_two_raw`] and consumed by all downstream
/// TxInfo-population / ScriptContext-building steps.
///
/// The `output_raw_cbor` slice retained per UTxO is the exact bytes the
/// caller passed in; preserving them lets the downstream TxInfo builder
/// hand reference scripts back to the CEK machine byte-exact and keeps
/// us aligned with the script-data-hash domain.
//
// Fields are read by tests in this module and will be consumed by UPLC-9
// parts 3-4 (TxInfo population, ScriptContext build, CEK eval).
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct DecodedPhaseTwoInputs {
    /// The decoded transaction.
    pub tx: Transaction,
    /// The resolved UTxO entries: `(input, output, output_raw_cbor)` triples.
    pub utxos: Vec<(TransactionInput, TransactionOutput, Vec<u8>)>,
    /// The per-Plutus-version cost-model coefficient arrays the ledger
    /// supplied via `cost_models_cbor`. `None` when the caller passed
    /// `cost_models_cbor: None` — the CEK machine falls back to its
    /// per-step default cost from `machine::cost` in that case.
    pub cost_models: Option<CostModels>,
}

/// Per-redeemer evaluation result. Returned by
/// [`eval_phase_two_raw`] for every successful redeemer evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedeemerResult {
    /// The redeemer's raw CBOR bytes (round-tripped from the tx for
    /// the caller's logging convenience).
    pub redeemer_cbor: Vec<u8>,
    /// The ExUnits consumed (cpu, mem). Matches the units the ledger
    /// charges as part of script-execution fees.
    pub consumed: ExBudget,
    /// Redeemer tag identifying which purpose group this redeemer
    /// belongs to (Spend / Mint / Cert / Reward / Vote / Propose).
    pub tag: dugite_primitives::transaction::RedeemerTag,
    /// 0-based index of the redeemer within its purpose group.
    pub index: u32,
    /// The place of the sub-transaction that the redeemer is in; `None` is the top level.
    pub sub_index: Option<usize>,
    /// `trace` builtin output captured during evaluation. Surfaces
    /// `Plutus.Trace` messages back to the caller (used by
    /// `SubmitService.EvalTx.traces`).
    pub logs: Vec<String>,
}

/// Where a translated output came from: Haskell's `TxOutSource`
/// (`Cardano.Ledger.Plutus.TxInfo`), the payload of the context error that names
/// WHICH output could not be put in a script context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxOutSource {
    /// `TxOutFromInput txIn`: a spending or reference input.
    FromInput { tx_id: [u8; 32], index: u32 },
    /// `TxOutFromOutput txIx`: the n-th output created by the transaction.
    FromOutput { index: u32 },
}

impl std::fmt::Display for TxOutSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TxOutSource::FromInput { tx_id, index } => {
                write!(f, "input {}#{index}", hex::encode(tx_id))
            }
            TxOutSource::FromOutput { index } => write!(f, "output #{index}"),
        }
    }
}

/// A Conway script-context translation refusal other than a Byron output: the typed
/// payload of `CollectErrors [BadTranslation (ConwayContextError ..)]`.
///
/// The voting and proposal payloads are the transaction's own fields, so they are not
/// carried here; the admission layer re-reads them from the transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextError {
    /// `BabbageContextError (InlineDatumsNotSupported source)`: a PlutusV1 context
    /// cannot hold an inline datum.
    InlineDatumsNotSupported(TxOutSource),
    /// `VotingProceduresFieldNotSupported`: a V1/V2 context cannot hold votes.
    VotingProceduresFieldNotSupported,
    /// `ProposalProceduresFieldNotSupported`: a V1/V2 context cannot hold proposals.
    ProposalProceduresFieldNotSupported,
    /// `TreasuryDonationFieldNotSupported coin`.
    TreasuryDonationFieldNotSupported(u64),
    /// `CurrentTreasuryFieldNotSupported coin`.
    CurrentTreasuryFieldNotSupported(u64),
    /// `DirectDepositsNotSupported`: a V1 to V3 context cannot hold direct deposits.
    DirectDepositsNotSupported,
    /// `AccountBalanceIntervalsNotSupported`: nor account balance intervals.
    AccountBalanceIntervalsNotSupported,
    /// `StartingAccountBalanceIntervalsNotSupported`: nor starting ones.
    StartingAccountBalanceIntervalsNotSupported,
    /// `RequiredTopLevelGuardsNotSupported`: nor required top-level guards.
    RequiredTopLevelGuardsNotSupported,
    /// `GuardScriptHashesNotSupported`: nor a guard that is a script.
    GuardScriptHashesNotSupported,
    /// `UnsupportedScriptInSubTx`: a script of PlutusV1 to V3 in a sub-transaction (cardano-ledger
    /// 12.0.1 `Dijkstra/TxInfo.hs:530-541`, `transFailUnsupportedScriptInSubTx`).
    UnsupportedScriptInSubTx {
        /// 1 to 3.
        language: u8,
        /// The sub-transaction's id, hex.
        tx_id: String,
    },
    /// `PointerPresentInOutput source`: a PlutusV4 context has no pointer addresses.
    PointerPresentInOutput(TxOutSource),
    /// `ReferenceInputsNotDisjointFromInputs txIns`: a PlutusV3 or V4 context of a level that reads
    /// what it spends. Each is a transaction id in hex, `#` and the index.
    ReferenceInputsNotDisjointFromInputs(Vec<String>),
    /// `AlonzoContextError (TimeTranslationPastHorizon text)`: the validity interval
    /// ends past the era's safe-zone horizon.
    TimeTranslationPastHorizon { slot: u64, horizon: u64 },
    /// `BabbageContextError (ByronTxOutInContext source)` of a sub-transaction. That of the top
    /// level is [`PhaseTwoError::ByronTxOutInContext`].
    ByronTxOutInContext(TxOutSource),
    /// `SubTxContextError txId error`: a guard of the top level is shown every sub-transaction,
    /// and this one has no context.
    InSubTransaction {
        /// The id of the sub-transaction.
        tx_id: [u8; 32],
        /// Why.
        error: Box<ContextError>,
    },
}

impl std::fmt::Display for ContextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContextError::InlineDatumsNotSupported(src) => write!(
                f,
                "V1 ScriptContext: an input or output ({src}) carries an inline datum, which V1 \
                 TxInfo cannot represent (InlineDatumsNotSupported)"
            ),
            ContextError::VotingProceduresFieldNotSupported => write!(
                f,
                "V1/V2 ScriptContext: tx body carries voting_procedures, which Conway's V1/V2 \
                 TxInfo cannot represent (VotingProceduresFieldNotSupported)"
            ),
            ContextError::ProposalProceduresFieldNotSupported => write!(
                f,
                "V1/V2 ScriptContext: tx body carries proposal_procedures, which Conway's V1/V2 \
                 TxInfo cannot represent (ProposalProceduresFieldNotSupported)"
            ),
            ContextError::TreasuryDonationFieldNotSupported(c) => write!(
                f,
                "V1/V2 ScriptContext: tx body carries a non-zero treasury donation ({c}), which \
                 Conway's V1/V2 TxInfo cannot represent (TreasuryDonationFieldNotSupported)"
            ),
            ContextError::DirectDepositsNotSupported => write!(
                f,
                "V1/V2/V3 ScriptContext: tx body carries direct deposits, which a TxInfo of \
                 these versions cannot represent (DirectDepositsNotSupported)"
            ),
            ContextError::AccountBalanceIntervalsNotSupported => write!(
                f,
                "V1/V2/V3 ScriptContext: tx body carries account balance intervals, which a \
                 TxInfo of these versions cannot represent (AccountBalanceIntervalsNotSupported)"
            ),
            ContextError::StartingAccountBalanceIntervalsNotSupported => write!(
                f,
                "V1/V2/V3 ScriptContext: tx body carries starting account balance intervals, \
                 which a TxInfo of these versions cannot represent \
                 (StartingAccountBalanceIntervalsNotSupported)"
            ),
            ContextError::RequiredTopLevelGuardsNotSupported => write!(
                f,
                "V1/V2/V3 ScriptContext: tx body carries required top-level guards, which a \
                 TxInfo of these versions cannot represent (RequiredTopLevelGuardsNotSupported)"
            ),
            ContextError::UnsupportedScriptInSubTx { language, tx_id } => write!(
                f,
                "sub-transaction {tx_id} needs a script of PlutusV{language}, which can run at the \
                 top level only (UnsupportedScriptInSubTx)"
            ),
            ContextError::PointerPresentInOutput(source) => write!(
                f,
                "V4 ScriptContext: the address of an input or output ({source}) has a pointer, \
                 which V4 TxInfo cannot represent (PointerPresentInOutput)"
            ),
            ContextError::ReferenceInputsNotDisjointFromInputs(both) => write!(
                f,
                "V3/V4 ScriptContext: the tx reads what it spends ({}) \
                 (ReferenceInputsNotDisjointFromInputs)",
                both.join(", ")
            ),
            ContextError::ByronTxOutInContext(source) => {
                write!(f, "{}", PhaseTwoError::ByronTxOutInContext(source.clone()))
            }
            ContextError::InSubTransaction { tx_id, error } => write!(
                f,
                "sub-transaction {} (SubTxContextError): {error}",
                hex::encode(tx_id)
            ),
            ContextError::GuardScriptHashesNotSupported => write!(
                f,
                "V1/V2/V3 ScriptContext: a guard of the tx is a script, which a TxInfo of these \
                 versions cannot represent (GuardScriptHashesNotSupported)"
            ),
            ContextError::TimeTranslationPastHorizon { slot, horizon } => write!(
                f,
                "time translation past horizon: slot={slot} horizon={horizon}"
            ),
            ContextError::CurrentTreasuryFieldNotSupported(c) => write!(
                f,
                "V1/V2 ScriptContext: tx body carries a current_treasury_value ({c}), which \
                 Conway's V1/V2 TxInfo cannot represent (CurrentTreasuryFieldNotSupported)"
            ),
        }
    }
}

/// All failure modes the phase-2 evaluator can surface to the ledger.
///
/// The taxonomy was inherited from the `aiken-lang/uplc` crate this one
/// replaced, so the ledger's match arms did not have to change.
#[derive(Debug, thiserror::Error)]
pub enum PhaseTwoError {
    /// The evaluator is wired into the dependency graph but the
    /// per-version `TxInfo` builder and CEK glue have not yet landed.
    ///
    /// Historical: this dated from when `dugite-ledger` still called
    /// `aiken-uplc` and was migrating off it. That migration is long done —
    /// dugite-uplc is the only phase-2 evaluator — so the variant is now
    /// purely a not-implemented signal.
    #[error(
        "phase-2 evaluator not yet fully implemented (see crates/dugite-uplc/src/phase_two.rs)"
    )]
    NotImplemented,
    /// Failure decoding the tx CBOR.
    #[error("tx decode failed: {0}")]
    TxDecode(String),
    /// Failure decoding a UTxO entry.
    #[error("utxo decode failed: {0}")]
    UtxoDecode(String),
    /// Failure decoding cost models.
    #[error("cost model decode failed: {0}")]
    CostModelDecode(String),
    /// Script not found for a redeemer's purpose.
    #[error("script not found for redeemer purpose: {0}")]
    MissingScript(String),
    /// Datum not found for a V1/V2 spending redeemer.
    #[error("datum not found for V1/V2 spending redeemer: {hash}")]
    MissingDatum { hash: String },
    /// CEK evaluation failed.
    #[error("script evaluation failed: {0}")]
    ScriptEvaluationFailed(#[from] crate::UplcError),
    /// CEK evaluation failed and the script emitted trace strings before
    /// the error. Mirrors the Haskell `ValidationFailure exUnits err logs`
    /// constructor (`Cardano.Ledger.Alonzo.Plutus.Evaluate`).
    /// Callers that display errors to users should render the logs as
    /// "Trace logs: [...]" preceding the evaluation error (matching
    /// `cardano-cli transaction submit` output).
    #[error("script evaluation failed: {error}; trace logs: {logs:?}")]
    ScriptEvaluationFailedWithLogs {
        error: crate::UplcError,
        logs: Vec<String>,
    },
    /// Generic internal error.
    #[error("internal phase-2 error: {0}")]
    Internal(String),
    /// A slot in the tx's validity interval is past the era's safe-zone
    /// horizon. Mirrors Haskell
    /// `Alonzo.Plutus.TxInfo.TimeTranslationPastHorizon`. Produced by
    /// `slot_to_posix_ms` when the supplied slot is `>= horizon`. Bubbles
    /// up to dugite-ledger as a Phase-2 `BadTranslation`, causing the tx
    /// to be rejected pre-mempool and pre-forge — matching the way
    /// cardano-node would reject it at block-apply.
    #[error("time translation past horizon: slot={slot} horizon={horizon}")]
    TimeTranslationPastHorizon { slot: u64, horizon: u64 },
    /// A Byron-address output cannot be put in a PlutusV1 script context.
    /// Mirrors Haskell `BabbageContextError`'s `ByronTxOutInContext`
    /// (`Babbage/TxInfo.hs`), raised by `transTxOutV1` for a spending input,
    /// a reference input or a created output. A `CollectErrors
    /// [BadTranslation ..]` failure: it rejects the tx whatever `is_valid` says.
    #[error("ByronTxOutInContext: a Byron-address output ({0}) cannot be translated into a Plutus V1 script context")]
    ByronTxOutInContext(TxOutSource),
    /// A typed Conway context-translation refusal; see [`ContextError`].
    #[error("{0}")]
    Context(ContextError),
    /// `SubTxContextError txId error`: a guard of the top level is shown every sub-transaction,
    /// and this one has no context.
    #[error("sub-transaction {} (SubTxContextError): {error}", hex::encode(tx_id))]
    InSubTransaction {
        /// The id of the sub-transaction.
        tx_id: [u8; 32],
        /// Why.
        error: Box<PhaseTwoError>,
    },
}

impl PhaseTwoError {
    /// The refusal to translate the transaction for a script, if that is what this is; else the
    /// error itself.
    pub fn into_context_error(self) -> Result<ContextError, Self> {
        match self {
            PhaseTwoError::Context(error) => Ok(error),
            PhaseTwoError::ByronTxOutInContext(source) => {
                Ok(ContextError::ByronTxOutInContext(source))
            }
            PhaseTwoError::TimeTranslationPastHorizon { slot, horizon } => {
                Ok(ContextError::TimeTranslationPastHorizon { slot, horizon })
            }
            PhaseTwoError::InSubTransaction { tx_id, error } => match error.into_context_error() {
                Ok(error) => Ok(ContextError::InSubTransaction {
                    tx_id,
                    error: Box::new(error),
                }),
                Err(error) => Err(PhaseTwoError::InSubTransaction {
                    tx_id,
                    error: Box::new(error),
                }),
            },
            other => Err(other),
        }
    }

    /// Whether this is the CEK reporting a bug in dugite-uplc itself
    /// ([`crate::UplcError::Internal`]), which `run_cek` wraps as a
    /// `ScriptEvaluationFailed*`. It says nothing about the script: Haskell has
    /// no such outcome, so callers must not read it as the script failing.
    pub fn is_internal_bug(&self) -> bool {
        matches!(
            self,
            PhaseTwoError::ScriptEvaluationFailed(crate::UplcError::Internal(_))
                | PhaseTwoError::ScriptEvaluationFailedWithLogs {
                    error: crate::UplcError::Internal(_),
                    ..
                }
        )
    }

    /// Whether this error is a genuine **script-evaluation failure** —
    /// the CEK machine ran the script and the script failed.
    ///
    /// Mirrors the Haskell phase-2 partition (issues #733/#734):
    ///
    /// * `evalScripts` → `Fails`/`ValidationFailure` — the only outcome
    ///   that legitimises a tx declared `is_valid = false` (its collateral
    ///   is consumed at apply).  This includes undecodable script bytes,
    ///   which Haskell also treats as a script failure.
    /// * Everything else corresponds to `collectTwoPhaseScriptInputs` →
    ///   `CollectErrors` (`NoRedeemer`/`NoWitness`/`NoCostModel`/
    ///   `BadTranslation`): deterministic context/collection errors that
    ///   reject the transaction — and any block containing it —
    ///   **regardless** of the `is_valid` tag
    ///   (`UtxosFailure (CollectErrors …)` in Babbage/Conway).
    ///
    /// The match is exhaustive on purpose: a new variant must make a
    /// deliberate classification choice here or the crate fails to build.
    pub fn is_script_evaluation_failure(&self) -> bool {
        match self {
            PhaseTwoError::ScriptEvaluationFailed(_)
            | PhaseTwoError::ScriptEvaluationFailedWithLogs { .. } => true,
            PhaseTwoError::NotImplemented
            | PhaseTwoError::TxDecode(_)
            | PhaseTwoError::UtxoDecode(_)
            | PhaseTwoError::CostModelDecode(_)
            | PhaseTwoError::MissingScript(_)
            | PhaseTwoError::MissingDatum { .. }
            | PhaseTwoError::Internal(_)
            | PhaseTwoError::TimeTranslationPastHorizon { .. }
            | PhaseTwoError::ByronTxOutInContext(_)
            | PhaseTwoError::Context(_)
            | PhaseTwoError::InSubTransaction { .. } => false,
        }
    }
}

/// The redeemer trait callers implement to observe each redeemer
/// during evaluation (used by aiken-uplc to surface debug info).
/// We provide a no-op implementation by default so callers without
/// observation needs can pass `()`.
pub trait RedeemerObserver {
    fn on_redeemer(&mut self, redeemer_cbor: &[u8]);
}

impl RedeemerObserver for () {
    fn on_redeemer(&mut self, _redeemer_cbor: &[u8]) {}
}

/// Evaluate every Plutus redeemer in `tx_cbor` against the supplied
/// `utxos` map.
///
/// Returns one [`RedeemerResult`] per redeemer in the order the
/// redeemers appear in the tx witness set. If any redeemer fails,
/// the function returns `Err` immediately and does not continue to
/// subsequent redeemers (matches aiken-uplc's fail-fast semantics).
///
/// `run_phase_one` controls whether the function additionally
/// re-runs Phase-1 (structural) validation as a safety net before
/// any CEK invocation; dugite-ledger calls this with `true`.
///
/// `observer` is invoked once per redeemer with its raw CBOR bytes,
/// before the CEK evaluation. Pass `()` if you don't need this.
#[allow(clippy::too_many_arguments)] // mirrors the aiken-uplc interface + the protocol-version selector
pub fn eval_phase_two_raw<O: RedeemerObserver>(
    tx_cbor: &[u8],
    utxos: &[(Vec<u8>, Vec<u8>)],
    cost_models_cbor: Option<&[u8]>,
    initial_budget: (u64, u64),
    slot_config: SlotConfig,
    major_pv: u32,
    run_phase_one: bool,
    observer: &mut O,
) -> Result<Vec<RedeemerResult>, PhaseTwoError> {
    eval_phase_two_raw_for_era(
        None,
        tx_cbor,
        utxos,
        cost_models_cbor,
        initial_budget,
        slot_config,
        major_pv,
        run_phase_one,
        observer,
    )
}

/// [`eval_phase_two_raw`] for a transaction whose era the caller knows.
///
/// `era = Some(era)` decodes the transaction under THAT era's grammar and labels it with
/// that era, which is what the script-context builder gates on (Alonzo's lenient V1
/// Byron handling, Babbage's V1 reference-input restriction, Dijkstra's native-script
/// tag 6). `None` keeps the newest-first Conway/Babbage/Alonzo probe for tools that do
/// not know the era; see [`decode_tx_multi_era`].
#[allow(clippy::too_many_arguments)]
pub fn eval_phase_two_raw_for_era<O: RedeemerObserver>(
    era: Option<dugite_primitives::era::Era>,
    tx_cbor: &[u8],
    utxos: &[(Vec<u8>, Vec<u8>)],
    cost_models_cbor: Option<&[u8]>,
    initial_budget: (u64, u64),
    slot_config: SlotConfig,
    major_pv: u32,
    _run_phase_one: bool,
    observer: &mut O,
) -> Result<Vec<RedeemerResult>, PhaseTwoError> {
    // `major_pv` selects the PlutusV1/V2 `BuiltinSemanticsVariant` (VariantA
    // pre-Conway, VariantB at PV9+) for the per-builtin cost model — see
    // `cost_apply::apply_v1`/`apply_v2`. Threaded through to
    // `resolve_applied_costs`.
    // Wire-up checklist:
    //   1. Decode tx via dugite-serialization                ── DONE (UPLC-9 part 1)
    //   2. Decode UTxO entries                               ── DONE (UPLC-9 part 1)
    //   3. Parse cost models per Plutus version              ── DONE (UPLC-9 part 2)
    //   4. Build per-version TxInfo                          ── DONE (UPLC-9 part 3a-3e)
    //   5. For each redeemer:                                ── DONE (UPLC-9 part 4a-4c)
    //      a. Resolve script (witness set or reference input)
    //      b. Resolve datum (V1/V2 only)
    //      c. Build ScriptContext + encode to Data
    //      d. Apply args + evaluate via CEK with budget tracker
    //      e. Push RedeemerResult
    let decoded = decode_phase_two_inputs(era, tx_cbor, utxos, cost_models_cbor)?;

    let initial_ex_budget = crate::machine::ExBudget {
        cpu: initial_budget.0 as i64,
        mem: initial_budget.1 as i64,
    };

    // The per-redeemer cap below is part of the verdict (cardano-node's
    // `evaluateScriptRestricting`), so no switch, in the environment or elsewhere, lifts it.
    // `DUGITE_PHASE2_UNCAPPED` once did, #1220.
    with_collected(&decoded, &slot_config, major_pv, |collected| {
        let of_levels = collected
            .redeemers
            .iter()
            .enumerate()
            .flat_map(|(level, redeemers)| redeemers.iter().map(move |r| (level, r)));
        let mut results: Vec<RedeemerResult> = Vec::new();
        let mut last = 0;
        for (level, resolved_r) in of_levels {
            if level != last {
                let (before, after) = collected.caches.split_at_mut(level);
                before[last].hand_log_limit_to(&mut after[0]);
                last = level;
            }
            // The observer wants the raw redeemer CBOR — but the wire
            // form of a redeemer is `[tag, idx, data, ex_units]` (Alonzo)
            // or a map entry (Conway). We don't have the raw bytes here,
            // so we re-encode the redeemer's Data payload as a minimal
            // observable proxy. The observer is only used for logging;
            // tests that need byte-exact CBOR should hook
            // `tx.witness_set.raw_redeemers_cbor` instead.
            let redeemer_data_translated =
                crate::tx_info_populate::plutus_data_to_data(resolved_r.redeemer_data);
            let redeemer_proxy_cbor = redeemer_data_translated.to_cbor().unwrap_or_default();
            observer.on_redeemer(&redeemer_proxy_cbor);

            // Cap each script's CEK at the redeemer's DECLARED exUnits, exactly
            // as cardano-node does: `evaluateScriptRestricting` runs the machine
            // in `restricting (ExRestrictingBudget <declared exUnits>)` mode, so
            // the script halts the instant it would exceed its declared budget
            // (`CekOutOfExError`) — it is NOT run with `maxTxExUnits` and then
            // compared after the fact. Running with the (much larger) tx-level
            // budget let a script execute far past what cardano-node permits and
            // allocate memory proportional to `maxTxExUnits` (issue #26: ~34 GB
            // on one Alonzo script → swap thrash). `declared_ex_units` is
            // `(mem, cpu)` from the wire; clamp into the tx-level ceiling as
            // defense-in-depth (phase-1 `ExUnitsTooBigUTxO` already guarantees
            // the per-tx sum ≤ maxTxExUnits, but we treat redeemer input as
            // adversarial). Cf. IntersectMBO/plutus
            // `PlutusLedgerApi.Common.Eval.evaluateScriptRestricting` and
            // cardano-ledger `Cardano.Ledger.Plutus.Language.evaluatePlutusRunnable`.
            // `i64::try_from(...).unwrap_or(i64::MAX)` (#844), not `as i64`: a
            // declared value >= 2^63 must saturate to `i64::MAX`, matching the
            // `redeemer_budget` conversion just below, rather than silently
            // wrapping to a negative number that could misclassify the
            // over-budget check further down.
            let declared_mem = i64::try_from(resolved_r.declared_ex_units.0).unwrap_or(i64::MAX);
            let declared_cpu = i64::try_from(resolved_r.declared_ex_units.1).unwrap_or(i64::MAX);
            let redeemer_budget = crate::machine::ExBudget {
                cpu: i64::try_from(resolved_r.declared_ex_units.1)
                    .unwrap_or(i64::MAX)
                    .min(initial_ex_budget.cpu),
                mem: i64::try_from(resolved_r.declared_ex_units.0)
                    .unwrap_or(i64::MAX)
                    .min(initial_ex_budget.mem),
            };
            let outcome = crate::eval_redeemer::eval_resolved_redeemer(
                collected.levels[level],
                &decoded.utxos,
                resolved_r,
                &slot_config,
                redeemer_budget,
                decoded.cost_models.as_ref(),
                major_pv,
                &mut collected.caches[level],
            )?;

            // The restricting cap above already guarantees `consumed <= declared`
            // on success; this post-hoc check is retained as defense-in-depth and
            // to surface a precise error if a future change loosens the cap.
            if outcome.consumed.cpu > declared_cpu || outcome.consumed.mem > declared_mem {
                // Running past the declared budget is a SCRIPT failure
                // (Haskell `CekOutOfExError` under `evaluateScriptRestricting`),
                // not a context error — it legitimises is_valid=false (#734).
                // Production-unreachable: the restricting cap above already
                // bounds the run at the declared budget; kept defensively.
                return Err(PhaseTwoError::ScriptEvaluationFailed(
                    crate::UplcError::BudgetExhausted {
                        cpu_remaining: declared_cpu.saturating_sub(outcome.consumed.cpu),
                        mem_remaining: declared_mem.saturating_sub(outcome.consumed.mem),
                    },
                ));
            }

            results.push(RedeemerResult {
                redeemer_cbor: redeemer_proxy_cbor,
                consumed: outcome.consumed,
                tag: resolved_r.tag.clone(),
                index: resolved_r.index,
                sub_index: level.checked_sub(1),
                logs: outcome.logs,
            });
        }
        Ok(results)
    })
}

/// The levels of a transaction, the top level first, and what their scripts are run with.
struct Collected<'a> {
    levels: Vec<&'a Transaction>,
    /// By level.
    redeemers: Vec<Vec<ResolvedRedeemer<'a>>>,
    /// By level.
    caches: Vec<TxInfoCache>,
    /// The scripts and outputs that every level is resolved against.
    provided: std::rc::Rc<Provided<'a>>,
}

/// Gives `run` the redeemers of every level, once the context of each script could be made.
fn with_collected<R>(
    decoded: &DecodedPhaseTwoInputs,
    slot_config: &SlotConfig,
    major_pv: u32,
    run: impl FnOnce(&mut Collected) -> Result<R, PhaseTwoError>,
) -> Result<R, PhaseTwoError> {
    let subs = sub_levels(&decoded.tx);
    let mut collected = Collected::resolve(decoded, &subs, |redeemers| redeemers, major_pv)?;
    // COLLECT every script context BEFORE running any script. Haskell's
    // `collectPlutusScriptsWithContext` builds all `PlutusWithContext` first
    // (`Alonzo/Plutus/Evaluate.hs:142-184`) and `CollectErrors` rejects the tx whatever
    // `isValid` says (`Babbage/Rules/Utxos.hs:142-143`, `205-206`). Translating lazily
    // inside the evaluation loop let an earlier script that genuinely FAILS return before a
    // later script's translation was ever tried, admitting an `is_valid = false` tx that
    // Haskell rejects.
    //
    // Order: Haskell's `merge` folds `ltiScriptsUsed` left to right and, once one script
    // has failed, never translates a later one (`gg (Right _) (Left cs) = Left cs`), so the
    // translation error reported is the FIRST failing script's. `ltiScriptsUsed` follows
    // `getConwayScriptsNeeded` (`Conway/UTxO.hs:67-73`): spending, withdrawing,
    // certifying, minting, voting, proposing, each by ascending redeemer index.
    for level in 0..collected.levels.len() {
        let redeemers = &collected.redeemers[level];
        let mut collect_order: Vec<usize> = (0..redeemers.len()).collect();
        collect_order
            .sort_by_key(|&i| (collect_purpose_rank(&redeemers[i].tag), redeemers[i].index));
        for i in collect_order {
            collected.make_context(decoded, level, i, slot_config, major_pv)?;
        }
    }
    run(&mut collected)
}

/// The sub-transactions of a Dijkstra transaction as transactions of their own.
fn sub_levels(tx: &Transaction) -> Vec<Transaction> {
    if tx.era < dugite_primitives::era::Era::Dijkstra {
        return Vec::new();
    }
    let subs = tx.body.sub_transactions.iter();
    subs.map(|sub| sub.as_transaction(tx.is_valid)).collect()
}

impl<'a> Collected<'a> {
    /// The levels, the top level first: the order of its scripts (`Dijkstra/Rules/Utxos.hs`).
    /// Without a redeemer there are none. `of_a_sub` is given what became of the redeemers of
    /// each sub-transaction.
    fn resolve(
        decoded: &'a DecodedPhaseTwoInputs,
        subs: &'a [Transaction],
        of_a_sub: impl Fn(
            Result<Vec<ResolvedRedeemer<'a>>, PhaseTwoError>,
        ) -> Result<Vec<ResolvedRedeemer<'a>>, PhaseTwoError>,
        major_pv: u32,
    ) -> Result<Self, PhaseTwoError> {
        let provided = std::rc::Rc::new(Provided::new(&decoded.tx, &decoded.utxos));
        let mut collected = Collected {
            levels: Vec::new(),
            redeemers: Vec::new(),
            caches: Vec::new(),
            provided: std::rc::Rc::clone(&provided),
        };
        if subs
            .iter()
            .chain([&decoded.tx])
            .all(|level| level.witness_set.redeemers.is_empty())
        {
            return Ok(collected);
        }
        collected.levels = std::iter::once(&decoded.tx).chain(subs).collect();
        for (index, level) in collected.levels.iter().enumerate() {
            let redeemers = resolve_level(level, std::rc::Rc::clone(&provided), major_pv);
            collected.redeemers.push(if index == 0 {
                redeemers?
            } else {
                of_a_sub(redeemers)?
            });
        }
        // Amortizes the per-language `TxInfo` build across every redeemer of
        // this tx that shares a language (#838) — see
        // `crate::eval_redeemer::TxInfoCache`'s doc comment. Without this, a
        // Plutus-dense tx rebuilds (and re-resolves every OTHER redeemer while
        // doing so) the same TxInfo once per redeemer, which is O(n²) in the
        // redeemer count.
        collected.caches.push(TxInfoCache::new());
        let caches = (0..subs.len()).map(TxInfoCache::of_sub);
        collected.caches.extend(caches);
        Ok(collected)
    }

    /// Makes what the script of one redeemer of a level is shown.
    fn make_context(
        &mut self,
        decoded: &DecodedPhaseTwoInputs,
        level: usize,
        redeemer: usize,
        slot_config: &SlotConfig,
        major_pv: u32,
    ) -> Result<(), PhaseTwoError> {
        let r = &self.redeemers[level][redeemer];
        let language = match r.language {
            ScriptLanguage::PlutusV1 => 1,
            ScriptLanguage::PlutusV2 => 2,
            ScriptLanguage::PlutusV3 => 3,
            ScriptLanguage::PlutusV4 => 4,
        };
        if language == 4 {
            let make = |level: usize, cache: &mut TxInfoCache| {
                let redeemers = &self.redeemers[level];
                let provided = &self.provided;
                cache.build_v4(
                    self.levels[level],
                    redeemers,
                    provided,
                    slot_config,
                    major_pv,
                )
            };
            make(level, &mut self.caches[level])?;
            if level == 0 && r.tag == dugite_primitives::transaction::RedeemerTag::Guarding {
                let (top, rest) = self.caches.split_at_mut(1);
                let subs = &self.levels[1..];
                for (index, cache) in rest.iter_mut().enumerate() {
                    make(index + 1, cache).map_err(|error| PhaseTwoError::InSubTransaction {
                        tx_id: subs[index].hash.0,
                        error: Box::new(error),
                    })?;
                }
                let infos = rest.iter().filter_map(|cache| cache.v4.as_ref());
                let subs: Vec<_> = subs.iter().copied().zip(infos).collect();
                top[0].build_top(self.levels[0], &subs, &r.script_hash, slot_config)?;
            }
            Ok(())
        } else if level > 0 {
            Err(PhaseTwoError::Context(
                ContextError::UnsupportedScriptInSubTx {
                    language,
                    tx_id: self.levels[level].hash.to_hex(),
                },
            ))
        } else {
            crate::eval_redeemer::collect_redeemer_context(
                self.levels[0],
                &decoded.utxos,
                r,
                slot_config,
                &mut self.caches[0],
                major_pv,
            )
        }
    }
}

/// What became of one redeemer, as [`evaluate_each_redeemer`] gives it.
#[derive(Debug)]
pub struct RedeemerEvaluation {
    /// The redeemer's purpose.
    pub tag: dugite_primitives::transaction::RedeemerTag,
    /// The redeemer's index.
    pub index: u32,
    /// What the script used, or why there is no such thing.
    pub result: Result<ExBudget, PhaseTwoError>,
    /// What the script used, also if it failed; nothing if it was not run.
    pub spent: ExBudget,
    /// The script's trace output.
    pub logs: Vec<String>,
}

/// Runs the scripts of the top level's redeemers, each whatever becomes of the others: a report, not
/// a verdict. So does `evalTxExUnitsWithLogs` (cardano-ledger 12.0.1 `Alonzo/Plutus/Evaluate.hs`
/// L316-397): the redeemers of the sub-transactions are not run, and matter only for what a guard is
/// shown. The units that the redeemers declare are ignored, as there.
///
/// Haskell lets every script use the whole of `max_units` (cpu, mem). Here they share it, in the
/// order of the redeemers: anybody may ask for a report, and a request must not cost the number of
/// its redeemers times the limit. The report differs from Haskell's only when the scripts, the
/// failing ones included, need more than `max_units` together: then the script that runs over what
/// is left fails, and those after it once nothing is left. If they all pass on their own, no block
/// can hold that transaction either (`ExUnitsTooBigUTxO`); if one of them runs away, those after it
/// are told only once it is mended.
///
/// An error is about all of them: an input that cannot be decoded, a redeemer of the top level that
/// has no script or purpose.
pub fn evaluate_each_redeemer(
    era: Option<dugite_primitives::era::Era>,
    tx_cbor: &[u8],
    utxos: &[(Vec<u8>, Vec<u8>)],
    cost_models_cbor: Option<&[u8]>,
    max_units: (u64, u64),
    slot_config: SlotConfig,
    major_pv: u32,
) -> Result<Vec<RedeemerEvaluation>, PhaseTwoError> {
    use dugite_primitives::transaction::RedeemerTag;
    let decoded = decode_phase_two_inputs(era, tx_cbor, utxos, cost_models_cbor)?;
    let subs = sub_levels(&decoded.tx);
    let unresolved = std::cell::RefCell::new(None);
    let of_a_sub = |redeemers: Result<_, PhaseTwoError>| {
        Ok(redeemers.unwrap_or_else(|error| {
            *unresolved.borrow_mut() = Some(error.to_string());
            Vec::new()
        }))
    };
    let mut collected = Collected::resolve(&decoded, &subs, of_a_sub, major_pv)?;
    let count = collected.redeemers.first().map_or(0, Vec::len);
    let limit = |max: u64| i64::try_from(max).unwrap_or(i64::MAX);
    let mut left = ExBudget {
        cpu: limit(max_units.0),
        mem: limit(max_units.1),
    };
    let mut evaluations = Vec::with_capacity(count);
    for i in 0..count {
        let guards = collected.redeemers[0][i].tag == RedeemerTag::Guarding;
        let made = match &*unresolved.borrow() {
            _ if left.cpu <= 0 || left.mem <= 0 => Err(PhaseTwoError::ScriptEvaluationFailed(
                crate::UplcError::BudgetExhausted {
                    cpu_remaining: left.cpu,
                    mem_remaining: left.mem,
                },
            )),
            // A guard is shown the redeemers of the sub-transactions.
            Some(why) if guards => Err(PhaseTwoError::Internal(why.clone())),
            _ => collected.make_context(&decoded, 0, i, &slot_config, major_pv),
        };
        let r = &collected.redeemers[0][i];
        let before = collected.caches[0].spent;
        let outcome = made.and_then(|()| {
            crate::eval_redeemer::eval_resolved_redeemer(
                &decoded.tx,
                &decoded.utxos,
                r,
                &slot_config,
                left,
                decoded.cost_models.as_ref(),
                major_pv,
                &mut collected.caches[0],
            )
        });
        let after = collected.caches[0].spent;
        let spent = ExBudget {
            cpu: after.cpu.saturating_sub(before.cpu),
            mem: after.mem.saturating_sub(before.mem),
        };
        left.cpu = left.cpu.saturating_sub(spent.cpu);
        left.mem = left.mem.saturating_sub(spent.mem);
        let (result, logs) = match outcome {
            Ok(outcome) => (Ok(outcome.consumed), outcome.logs),
            Err(PhaseTwoError::ScriptEvaluationFailedWithLogs { error, logs }) => {
                (Err(PhaseTwoError::ScriptEvaluationFailed(error)), logs)
            }
            Err(error) => (Err(error), Vec::new()),
        };
        evaluations.push(RedeemerEvaluation {
            tag: r.tag.clone(),
            index: r.index,
            result,
            spent,
            logs,
        });
    }
    Ok(evaluations)
}

/// A script's context, as [`script_contexts`] gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptContext {
    /// The place of the sub-transaction that the script runs for; `None` is the top level.
    pub sub_index: Option<usize>,
    /// The redeemer's purpose.
    pub tag: dugite_primitives::transaction::RedeemerTag,
    /// The redeemer's index.
    pub index: u32,
    /// The last argument of the script.
    pub context: crate::data::Data,
}

/// The context of every script of a transaction, without running any: what
/// [`eval_phase_two_raw_for_era`] gives the scripts.
pub fn script_contexts(
    era: Option<dugite_primitives::era::Era>,
    tx_cbor: &[u8],
    utxos: &[(Vec<u8>, Vec<u8>)],
    slot_config: SlotConfig,
    major_pv: u32,
) -> Result<Vec<ScriptContext>, PhaseTwoError> {
    let decoded = decode_phase_two_inputs(era, tx_cbor, utxos, None)?;
    with_collected(&decoded, &slot_config, major_pv, |collected| {
        let levels = collected.levels.iter().zip(&collected.redeemers);
        let mut contexts = Vec::new();
        for (index, ((level, redeemers), cache)) in levels.zip(&mut collected.caches).enumerate() {
            for r in redeemers {
                let (context, _) = crate::eval_redeemer::build_script_context(
                    cache,
                    level,
                    &decoded.utxos,
                    r,
                    &slot_config,
                    major_pv,
                )?;
                contexts.push(ScriptContext {
                    sub_index: index.checked_sub(1),
                    tag: r.tag.clone(),
                    index: r.index,
                    context,
                });
            }
        }
        Ok(contexts)
    })
}

/// Position of a redeemer's purpose in Haskell's `ScriptsNeeded` list
/// (`getConwayScriptsNeeded`, `Conway/UTxO.hs:67-73`; Alonzo/Babbage
/// `getAlonzoScriptsNeeded`, `Alonzo/UTxO.hs:318-322`, are the same without the last two).
fn collect_purpose_rank(tag: &dugite_primitives::transaction::RedeemerTag) -> u8 {
    use dugite_primitives::transaction::RedeemerTag;
    match tag {
        RedeemerTag::Spend => 0,
        RedeemerTag::Reward => 1,
        RedeemerTag::Cert => 2,
        RedeemerTag::Mint => 3,
        RedeemerTag::Vote => 4,
        RedeemerTag::Propose => 5,
        RedeemerTag::Guarding => 6,
    }
}

/// Decode the wire-format inputs (`tx_cbor` + resolved-UTxO pairs + cost
/// models) the ledger hands to [`eval_phase_two_raw`].
///
/// The transaction is decoded by trying eras Conway → Babbage → Alonzo in turn
/// (which covers every era that admits Plutus scripts). The first success
/// wins, and the decoded `Transaction::era` is then used as the era hint for
/// every UTxO output the same caller supplies. Each input CBOR is decoded
/// era-agnostically (the `[tx_hash(32), index]` shape is era-invariant from
/// Shelley onwards).
///
/// `cost_models_cbor` is parsed via [`crate::cost_models::decode_cost_models_cbor`]
/// when present. `None` means "no cost model configured" — downstream the CEK
/// machine falls back to the per-step default cost from `machine::cost`.
///
/// On failure, returns a [`PhaseTwoError`] variant naming exactly which part
/// could not be decoded (transaction body, input #N, output #N, or cost model)
/// so the caller's logs surface the offending entry.
pub(crate) fn decode_phase_two_inputs(
    era: Option<dugite_primitives::era::Era>,
    tx_cbor: &[u8],
    utxos: &[(Vec<u8>, Vec<u8>)],
    cost_models_cbor: Option<&[u8]>,
) -> Result<DecodedPhaseTwoInputs, PhaseTwoError> {
    let tx = decode_tx_multi_era(era, tx_cbor)?;
    let output_era_id = era_id_for_outputs(&tx);
    let mut decoded_utxos: Vec<(TransactionInput, TransactionOutput, Vec<u8>)> =
        Vec::with_capacity(utxos.len());
    for (idx, (input_cbor, output_cbor)) in utxos.iter().enumerate() {
        let input = dugite_serialization::decode_transaction_input(input_cbor)
            .map_err(|e| PhaseTwoError::UtxoDecode(format!("utxo #{idx} input: {e}")))?;
        let output = dugite_serialization::decode_transaction_output(output_era_id, output_cbor)
            .or_else(|first_err| {
                // Resolved UTxOs were validated when they entered the chain.
                // A Conway-spending tx may consume an output CREATED
                // pre-Conway whose raw bytes contain zero-quantity
                // multiasset entries; Haskell decoded that output at
                // creation time with prune semantics (decoder version < 9)
                // and never re-decodes, so its in-memory Value carries no
                // zeros.  Mirror that by retrying with the Babbage decoder
                // (prune semantics, accepts both legacy and post-Alonzo
                // output shapes) before failing — a spurious UtxoDecode
                // here must never become a block-fatal CollectError
                // (#730/#733).  Strictness for NEWLY CREATED outputs is
                // enforced when the creating tx itself is decoded, not
                // here.
                //
                // Alonzo (era 4) is retried too: its array-only decoder
                // rejects the map-shaped output that dugite re-encodes for a
                // genesis-seeded UTxO (`raw_cbor: None`, e.g. an initial-funds
                // or Byron-bootstrap output spent by an Alonzo tx).
                if output_era_id == 4 || output_era_id >= 6 {
                    dugite_serialization::decode_transaction_output(5, output_cbor)
                        .map_err(|_| first_err)
                } else {
                    Err(first_err)
                }
            })
            .map_err(|e| PhaseTwoError::UtxoDecode(format!("utxo #{idx} output: {e}")))?;
        decoded_utxos.push((input, output, output_cbor.clone()));
    }
    let cost_models = match cost_models_cbor {
        Some(bytes) => Some(decode_cost_models_cbor(bytes)?),
        None => None,
    };
    Ok(DecodedPhaseTwoInputs {
        tx,
        utxos: decoded_utxos,
        cost_models,
    })
}

/// Decode `tx_cbor` as a transaction of the era the caller knows it is in.
///
/// The era is the ledger's, never inferred from the bytes. A Babbage-era
/// transaction also decodes as a Conway one, so a newest-first probe labelled it
/// Conway and the script-context builder (which gates on `Transaction::era`)
/// applied Conway's relaxed PlutusV1 rules to it. In Haskell the `EraPlutusTxInfo`
/// instance is a type parameter, fixed by the era of the ledger state the tx is
/// applied in (`collectPlutusScriptsWithContext`, `Alonzo/Plutus/Evaluate.hs`), so
/// a tx in a Babbage block always gets Babbage's rules.
///
/// Every production caller passes `Some(era)` (`dugite-ledger`'s
/// `evaluate_plutus_scripts` and the parallel work items both pass `tx.era`).
/// `None` is only for tools that do not know the era (the diagnostic
/// `eval_phase_two_raw` entry point, the replay binary, examples); it keeps the
/// newest-first Conway/Babbage/Alonzo probe and, like any probe, may mislabel a
/// Babbage transaction.
fn decode_tx_multi_era(
    era: Option<dugite_primitives::era::Era>,
    tx_cbor: &[u8],
) -> Result<Transaction, PhaseTwoError> {
    // Dijkstra's raw_cbor is Conway-shaped, and decoding it as Conway would refuse
    // tag 6 (Dijkstra-only native script); the resolved outputs follow the tx's era
    // via `era_id_for_outputs`. `decode_transaction_for_era` handles every era.
    if let Some(era) = era {
        return dugite_serialization::decode_transaction_for_era(era, tx_cbor)
            .map_err(|e| PhaseTwoError::TxDecode(format!("era={era:?}: {e}")));
    }
    // Era ids in dispatch order: Conway, Babbage, Alonzo. Plutus is impossible in
    // Allegra/Mary/Shelley/Byron so we never attempt those.
    let mut last_err: Option<String> = None;
    for era_id in [6u16, 5, 4] {
        match dugite_serialization::decode_transaction(era_id, tx_cbor) {
            Ok(tx) => return Ok(tx),
            Err(e) => last_err = Some(format!("era_id={era_id}: {e}")),
        }
    }
    Err(PhaseTwoError::TxDecode(last_err.unwrap_or_else(|| {
        "phase-2 tx decode: no era accepted the bytes".to_string()
    })))
}

/// Map a decoded [`Transaction::era`] back to the `era_id` accepted by
/// [`dugite_serialization::decode_transaction_output`]. We restrict the
/// codomain to Plutus-capable eras and fall back to Conway for any future
/// era we have not yet enumerated — that is the safest default since Conway
/// outputs accept the legacy array form too.
fn era_id_for_outputs(tx: &Transaction) -> u16 {
    use dugite_primitives::era::Era;
    match tx.era {
        Era::Allegra => 2,
        Era::Mary => 3,
        Era::Alonzo => 4,
        Era::Babbage => 5,
        Era::Conway => 6,
        Era::Dijkstra => 7,
        // Byron / Shelley have no Plutus scripts. If we somehow end up here,
        // treat outputs as Conway (the most-permissive shape) so downstream
        // wiring can surface a meaningful failure rather than a panic.
        Era::Byron | Era::Shelley => 6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::era::Era;

    // ─────────────────────────────────────────────────────────────
    // CBOR builders (kept tiny — only what these tests need)
    // ─────────────────────────────────────────────────────────────

    fn minimal_conway_tx_cbor() -> Vec<u8> {
        // tx = [body, witness_set, is_valid, aux] with body = {0: [], 1: [], 2: fee}.
        // Matches the minimal-but-valid Conway tx the era_conway tests use.
        let mut tx = vec![0x84]; // array(4)
        tx.push(0xa3); // map(3): tx_body
        tx.push(0x00); // key 0 = inputs
        tx.push(0x80); // array(0)
        tx.push(0x01); // key 1 = outputs
        tx.push(0x80); // array(0)
        tx.push(0x02); // key 2 = fee
        tx.push(0x1a); // uint(u32)
        tx.extend(123_456u32.to_be_bytes());
        tx.push(0xa0); // map(0): witness_set
        tx.push(0xf5); // is_valid = true
        tx.push(0xf6); // aux_data = null
        tx
    }

    fn minimal_conway_tx_cbor_with_two_inputs() -> Vec<u8> {
        // Same minimal tx but with two declared inputs (we don't care about UTxO
        // resolution in this test — just shape parsing).
        // Inputs encoded as set-tagged-258 in Conway.
        let mut tx = vec![0x84];
        tx.push(0xa3);
        tx.push(0x00); // inputs
                       // tag 258: 0xd9 0x01 0x02
        tx.extend([0xd9, 0x01, 0x02]);
        tx.push(0x82); // array(2)
                       // input 0
        tx.push(0x82); // array(2)
        tx.push(0x58); // bytes(32)
        tx.push(32);
        tx.extend([0x11; 32]);
        tx.push(0x00); // index 0
                       // input 1
        tx.push(0x82);
        tx.push(0x58);
        tx.push(32);
        tx.extend([0x22; 32]);
        tx.push(0x01); // index 1
        tx.push(0x01); // outputs
        tx.push(0x80);
        tx.push(0x02); // fee
        tx.push(0x18);
        tx.push(99);
        tx.push(0xa0);
        tx.push(0xf5);
        tx.push(0xf6);
        tx
    }

    fn make_input_cbor(hash_byte: u8, idx: u32) -> Vec<u8> {
        let mut v = vec![0x82, 0x58, 0x20];
        v.extend(std::iter::repeat_n(hash_byte, 32));
        v.push(0x1a);
        v.extend(idx.to_be_bytes());
        v
    }

    fn make_conway_map_output_cbor(lovelace: u32) -> Vec<u8> {
        let mut out = vec![0xa2, 0x00, 0x58, 29, 0x60];
        out.extend([0xab; 28]);
        out.push(0x01);
        out.push(0x1a);
        out.extend(lovelace.to_be_bytes());
        out
    }

    fn default_slot_config() -> SlotConfig {
        SlotConfig {
            network_start_unix_seconds: 1_596_491_091,
            slot_zero_offset: 4_492_800,
            slot_length_ms: 1_000,
            safe_zone_horizon_slot: None,
        }
    }

    // ─────────────────────────────────────────────────────────────
    // Decode path
    // ─────────────────────────────────────────────────────────────

    #[test]
    fn decode_phase_two_inputs_lifts_minimal_conway_tx() {
        let tx_cbor = minimal_conway_tx_cbor();
        let decoded = decode_phase_two_inputs(None, &tx_cbor, &[], None).expect("decode");
        assert_eq!(decoded.tx.era, Era::Conway);
        assert_eq!(decoded.tx.body.fee.0, 123_456);
        assert!(decoded.utxos.is_empty());
    }

    /// The tx is labelled with the era the CALLER names, never with the newest
    /// era its bytes decode as: the same bytes are Babbage with `Some(Babbage)`
    /// and Conway with `Some(Conway)`; only the era-less probe picks Conway.
    #[test]
    fn decode_phase_two_inputs_labels_the_tx_with_the_callers_era() {
        let tx_cbor = minimal_conway_tx_cbor();
        for era in [Era::Alonzo, Era::Babbage, Era::Conway] {
            let decoded = decode_phase_two_inputs(Some(era), &tx_cbor, &[], None).expect("decode");
            assert_eq!(decoded.tx.era, era, "the real era must survive the decode");
        }
        let probed = decode_phase_two_inputs(None, &tx_cbor, &[], None).expect("decode");
        assert_eq!(
            probed.tx.era,
            Era::Conway,
            "the era-less probe is newest-first"
        );
    }

    /// A genesis-seeded UTxO (`raw_cbor: None`) is re-encoded as a MAP-shaped
    /// output whatever era the spending tx is in. An Alonzo tx resolves its
    /// outputs through the array-only Alonzo decoder, which rejects that map;
    /// the Babbage retry must therefore cover era 4 as well as era 6+.
    #[test]
    fn decode_phase_two_inputs_alonzo_tx_accepts_map_shaped_genesis_output() {
        let tx_cbor = minimal_conway_tx_cbor();
        let utxos = vec![(
            make_input_cbor(0x11, 0),
            make_conway_map_output_cbor(1_000_000),
        )];
        let decoded = decode_phase_two_inputs(Some(Era::Alonzo), &tx_cbor, &utxos, None)
            .expect("an Alonzo tx must resolve a map-shaped output via the Babbage retry");
        assert_eq!(decoded.tx.era, Era::Alonzo);
        assert_eq!(decoded.utxos[0].1.value.coin.0, 1_000_000);
    }

    #[test]
    fn decode_phase_two_inputs_decodes_each_utxo_entry() {
        let tx_cbor = minimal_conway_tx_cbor_with_two_inputs();
        let utxos = vec![
            (
                make_input_cbor(0x11, 0),
                make_conway_map_output_cbor(1_000_000),
            ),
            (
                make_input_cbor(0x22, 1),
                make_conway_map_output_cbor(2_500_000),
            ),
        ];
        let decoded = decode_phase_two_inputs(None, &tx_cbor, &utxos, None).expect("decode");
        assert_eq!(decoded.utxos.len(), 2);
        assert_eq!(decoded.utxos[0].0.index, 0);
        assert_eq!(decoded.utxos[0].1.value.coin.0, 1_000_000);
        assert_eq!(decoded.utxos[1].0.index, 1);
        assert_eq!(decoded.utxos[1].1.value.coin.0, 2_500_000);
        // raw output bytes are preserved verbatim for the downstream TxInfo builder.
        assert_eq!(decoded.utxos[0].2, utxos[0].1);
        assert_eq!(decoded.utxos[1].2, utxos[1].1);
    }

    #[test]
    fn decode_phase_two_inputs_reports_failing_utxo_index() {
        // Valid tx, two utxos — second one's output is malformed.
        let tx_cbor = minimal_conway_tx_cbor_with_two_inputs();
        let utxos = vec![
            (
                make_input_cbor(0x11, 0),
                make_conway_map_output_cbor(1_000_000),
            ),
            (make_input_cbor(0x22, 1), vec![0xff]), // bogus
        ];
        let err = decode_phase_two_inputs(None, &tx_cbor, &utxos, None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("utxo #1 output"),
            "error should name the failing entry: {msg}"
        );
    }

    #[test]
    fn decode_phase_two_inputs_reports_failing_input() {
        let tx_cbor = minimal_conway_tx_cbor();
        let utxos = vec![(vec![0xff], make_conway_map_output_cbor(1))];
        let err = decode_phase_two_inputs(None, &tx_cbor, &utxos, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("utxo #0 input"), "got: {msg}");
    }

    #[test]
    fn decode_phase_two_inputs_rejects_empty_tx_cbor() {
        let err = decode_phase_two_inputs(None, &[], &[], None).unwrap_err();
        assert!(matches!(err, PhaseTwoError::TxDecode(_)));
    }

    #[test]
    fn decode_phase_two_inputs_rejects_garbage_tx_cbor() {
        // None of the post-Alonzo era decoders accept a bare break byte.
        let err = decode_phase_two_inputs(None, &[0xff], &[], None).unwrap_err();
        assert!(matches!(err, PhaseTwoError::TxDecode(_)));
    }

    // ─────────────────────────────────────────────────────────────
    // cost_models wire-through (UPLC-9 part 2)
    // ─────────────────────────────────────────────────────────────

    #[test]
    fn decode_phase_two_inputs_threads_cost_models_when_supplied() {
        use dugite_primitives::transaction::CostModels as PrimCostModels;
        let prim = PrimCostModels {
            plutus_v1: Some(vec![1, 2, 3]),
            plutus_v2: Some(vec![4, 5]),
            plutus_v3: Some(vec![6]),
            // V4 not exercised here — covered by cost_models.rs decode tests.
            plutus_v4: None,
            ..Default::default()
        };
        let cm_cbor = prim.to_cbor().unwrap();
        let tx_cbor = minimal_conway_tx_cbor();
        let decoded = decode_phase_two_inputs(None, &tx_cbor, &[], Some(&cm_cbor)).expect("decode");
        let cm = decoded.cost_models.expect("cost_models present");
        assert_eq!(cm.plutus_v1.as_deref(), Some(&[1i64, 2, 3][..]));
        assert_eq!(cm.plutus_v2.as_deref(), Some(&[4i64, 5][..]));
        assert_eq!(cm.plutus_v3.as_deref(), Some(&[6i64][..]));
    }

    #[test]
    fn decode_phase_two_inputs_none_cost_models_yields_none() {
        let tx_cbor = minimal_conway_tx_cbor();
        let decoded = decode_phase_two_inputs(None, &tx_cbor, &[], None).expect("decode");
        assert!(decoded.cost_models.is_none());
    }

    #[test]
    fn decode_phase_two_inputs_surfaces_cost_model_decode_failure() {
        let tx_cbor = minimal_conway_tx_cbor();
        // Bare break byte — not a map; decode_cost_models_cbor must fail.
        let err = decode_phase_two_inputs(None, &tx_cbor, &[], Some(&[0xff])).unwrap_err();
        assert!(matches!(err, PhaseTwoError::CostModelDecode(_)));
    }

    #[test]
    fn eval_phase_two_raw_surfaces_cost_model_decode_failure() {
        let tx_cbor = minimal_conway_tx_cbor();
        let result = eval_phase_two_raw(
            &tx_cbor,
            &[],
            Some(&[0xff]),
            (1, 1),
            default_slot_config(),
            9,
            true,
            &mut (),
        );
        assert!(matches!(result, Err(PhaseTwoError::CostModelDecode(_))));
    }

    // ─────────────────────────────────────────────────────────────
    // eval_phase_two_raw — still NotImplemented after decode lands
    // ─────────────────────────────────────────────────────────────

    #[test]
    fn eval_phase_two_raw_with_no_redeemers_returns_empty_results() {
        // With a valid tx that has no redeemers (no Plutus scripts being
        // executed), the function must return an empty `Ok(vec![])` rather
        // than the `NotImplemented` stub that earlier UPLC-9 parts surfaced.
        let tx_cbor = minimal_conway_tx_cbor();
        let result = eval_phase_two_raw(
            &tx_cbor,
            &[],
            None,
            (10_000_000, 10_000_000),
            default_slot_config(),
            9,
            true,
            &mut (),
        )
        .expect("phase_two on a no-redeemer tx must succeed");
        assert!(result.is_empty(), "expected empty results, got {result:?}");
    }

    #[test]
    fn eval_phase_two_raw_surfaces_tx_decode_failure() {
        // Empty/garbage tx must surface as TxDecode (not NotImplemented and
        // not a panic). This is the adversarial-input guarantee from
        // lib.rs §1.
        let result = eval_phase_two_raw(
            &[],
            &[],
            None,
            (1, 1),
            default_slot_config(),
            9,
            true,
            &mut (),
        );
        assert!(matches!(result, Err(PhaseTwoError::TxDecode(_))));
    }

    #[test]
    fn eval_phase_two_raw_surfaces_utxo_decode_failure() {
        // Valid tx but malformed utxo output: must surface as UtxoDecode.
        let tx_cbor = minimal_conway_tx_cbor();
        let result = eval_phase_two_raw(
            &tx_cbor,
            &[(make_input_cbor(0xaa, 0), vec![0xff])],
            None,
            (1, 1),
            default_slot_config(),
            9,
            true,
            &mut (),
        );
        assert!(matches!(result, Err(PhaseTwoError::UtxoDecode(_))));
    }

    // ─────────────────────────────────────────────────────────────
    // era → output_id mapping
    // ─────────────────────────────────────────────────────────────

    #[test]
    fn era_id_for_outputs_covers_plutus_eras() {
        let mut tx =
            dugite_serialization::decode_transaction(6, &minimal_conway_tx_cbor()).unwrap();
        tx.era = Era::Alonzo;
        assert_eq!(era_id_for_outputs(&tx), 4);
        tx.era = Era::Babbage;
        assert_eq!(era_id_for_outputs(&tx), 5);
        tx.era = Era::Conway;
        assert_eq!(era_id_for_outputs(&tx), 6);
        tx.era = Era::Dijkstra;
        assert_eq!(era_id_for_outputs(&tx), 7);
    }

    #[test]
    fn era_id_for_outputs_falls_back_to_conway_for_non_plutus_eras() {
        let mut tx =
            dugite_serialization::decode_transaction(6, &minimal_conway_tx_cbor()).unwrap();
        for non_plutus_era in [Era::Byron, Era::Shelley] {
            tx.era = non_plutus_era;
            assert_eq!(era_id_for_outputs(&tx), 6, "era={non_plutus_era:?}");
        }
    }

    /// Haskell partitions phase-2 outcomes into script-evaluation failures
    /// (`evalScripts` → `Fails`, which legitimise `is_valid=false`) and
    /// collection/context errors (`collectTwoPhaseScriptInputs` →
    /// `CollectErrors`: `NoRedeemer`/`NoWitness`/`NoCostModel`/
    /// `BadTranslation`, which reject the tx/block REGARDLESS of the
    /// `is_valid` tag).  `is_script_evaluation_failure` must encode that
    /// partition exactly (issues #733/#734).
    #[test]
    fn phase_two_error_classification_matches_haskell_partition() {
        use crate::UplcError;
        // Script-evaluation failures (Haskell `Fails`/ValidationFailure).
        assert!(
            PhaseTwoError::ScriptEvaluationFailed(UplcError::ScriptError)
                .is_script_evaluation_failure()
        );
        assert!(PhaseTwoError::ScriptEvaluationFailedWithLogs {
            error: UplcError::BudgetExhausted {
                cpu_remaining: -1,
                mem_remaining: 0,
            },
            logs: vec!["trace".into()],
        }
        .is_script_evaluation_failure());
        // Collection/context errors (Haskell `CollectErrors`) — must NOT
        // legitimise is_valid=false.
        assert!(!PhaseTwoError::TxDecode("bad".into()).is_script_evaluation_failure());
        assert!(!PhaseTwoError::UtxoDecode("zeros".into()).is_script_evaluation_failure());
        assert!(!PhaseTwoError::CostModelDecode("bad".into()).is_script_evaluation_failure());
        assert!(!PhaseTwoError::MissingScript("h".into()).is_script_evaluation_failure());
        assert!(!PhaseTwoError::MissingDatum { hash: "h".into() }.is_script_evaluation_failure());
        assert!(!PhaseTwoError::TimeTranslationPastHorizon {
            slot: 728,
            horizon: 400
        }
        .is_script_evaluation_failure());
        assert!(!PhaseTwoError::Internal("ctx".into()).is_script_evaluation_failure());
        assert!(!PhaseTwoError::NotImplemented.is_script_evaluation_failure());
    }

    // ─────────────────────────────────────────────────────────────
    // Trivia coverage retained from the API skeleton
    // ─────────────────────────────────────────────────────────────

    #[test]
    fn unit_redeemer_observer_is_no_op() {
        let mut obs = ();
        obs.on_redeemer(&[0xde, 0xad]);
    }

    #[test]
    fn slot_config_is_copy() {
        let sc = default_slot_config();
        let _sc2 = sc;
        let _sc3 = sc;
    }
}
