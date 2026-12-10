//! Block application logic: thin orchestrator dispatching to `EraRulesImpl`.
//!
//! This module contains the core block processing pipeline for the Dugite ledger,
//! implemented as a thin orchestrator that delegates era-specific logic to
//! [`EraRulesImpl`](crate::eras::EraRulesImpl) while retaining cross-cutting
//! concerns (validation, epoch transitions) inline.
//!
//! The orchestrator is responsible for:
//!
//! - Verifying block connectivity (prev_hash chain)
//! - Detecting and dispatching HFC era boundary transformations (`on_era_transition`)
//! - Detecting and triggering epoch transitions (via existing `process_epoch_transition`)
//! - Dispatching block body validation (`validate_block_body`)
//! - Phase-1 and Phase-2 (Plutus) transaction validation (ValidateAll mode)
//! - Dispatching per-transaction apply logic to era rules
//! - Pre-Conway protocol parameter update proposal collection
//! - Dispatching nonce evolution and block production tracking (`evolve_nonce`)

use super::{BlockValidationMode, LedgerError, LedgerState};
use crate::eras::byron::{apply_byron_block, ByronApplyMode, ByronTxEnv};
use crate::eras::{EraRules, EraRulesImpl, RuleContext};
use crate::ledger_seq::{BlockFieldsDelta, LedgerDelta};
#[cfg(not(feature = "parallel-verification"))]
use crate::plutus::evaluate_plutus_scripts;
use crate::plutus::Phase2WorkItem;
#[cfg(feature = "parallel-verification")]
use crate::plutus::{capture_phase2_work_item, run_phase2_parallel};
use crate::utxo_diff::UtxoDiff;
use crate::validation::{calculate_ref_script_size, ValidationError};
use dugite_primitives::block::{Block, Point};
use dugite_primitives::era::Era;
use dugite_primitives::time::EpochNo;
use dugite_primitives::value::Lovelace;
use std::sync::Arc;
use tracing::{debug, error, trace, warn};

/// Maximum total reference script size allowed in a single transaction.
///
/// Source: Haskell `ppMaxRefScriptSizePerTxG = L.to . const $ 200 * 1024`
/// (Conway PParams). Also hardcoded, not a governance-updateable protocol parameter.
///
/// Enforced in `apply_block` for `ValidateAll` mode: any transaction whose
/// combined spending-input + reference-input script_ref byte count exceeds this
/// limit is rejected with [`LedgerError::BlockTxValidationFailed`].
const MAX_REF_SCRIPT_SIZE_PER_TX: u64 = 200 * 1024; // 200 KiB

/// Whether a string-carried Phase-2 collection error (`Phase2CollectError`)
/// refuses a block of `era`.
///
/// Babbage and Conway raise every `CollectErrors` member
/// (`Babbage/Rules/Utxos.hs` L139-155 `expectScriptsToPass`, L201-215
/// `babbageEvalScriptsTxInvalid`). Alonzo's `scriptsTransition`
/// (`Alonzo/Rules/Utxos.hs` L168-187) filters out only `BadTranslation`, so the
/// one Alonzo-fatal member, `NoCostModel`, is carried by the typed
/// [`ValidationError::Phase2NoCostModel`] and handled separately (fatal in every
/// era). What stays tolerated in Alonzo among the string-carried errors is the
/// time translation that Alonzo never arms, and dugite's own decode and context
/// failures, which no Haskell `CollectError` corresponds to.
fn collect_error_is_block_fatal(era: Era) -> bool {
    phase2_collect_fatal_enabled() && era >= Era::Babbage
}

/// Whether a phase-2 collection error (Haskell `UtxosFailure CollectErrors`)
/// is BLOCK-FATAL at apply (#733). Default true — the Haskell-faithful
/// behaviour for Babbage+ blocks. `DUGITE_PHASE2_APPLY_FATAL=0` reverts to
/// warn-and-trust as an operational escape hatch (e.g. to keep syncing past
/// a suspected false fatality while it is reported). Read once per process
/// for determinism. cardano-node has no such switch, so turning it off logs a
/// WARN the first time it is read: a verdict that differs from cardano-node's
/// must never be silent (#1220).
pub fn phase2_collect_fatal_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = std::env::var("DUGITE_PHASE2_APPLY_FATAL")
            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(true);
        if !enabled {
            warn!(
                "DUGITE_PHASE2_APPLY_FATAL is off: a fetched Babbage-or-later block whose \
                 transaction fails Phase-2 script collection is APPLIED instead of refused. \
                 cardano-node refuses such a block; this ledger may diverge from the chain. \
                 Unset it for a node that judges or produces blocks."
            );
        }
        enabled
    })
}

/// Operator survey switch, default OFF: `DUGITE_PHASE1_COUNT_AND_CONTINUE=1`
/// applies a block whose transactions fail Phase-1 validation, or whose
/// `is_valid` tag contradicts the Plutus evaluation of its scripts, instead of
/// refusing it, and logs and counts every such transaction
/// ([`PHASE1_DIVERGENCES_COUNTED`], exported as
/// `dugite_phase1_divergences_counted_total`, and
/// [`PHASE2_TAG_MISMATCHES_COUNTED`], exported as
/// `dugite_phase2_tag_mismatches_counted_total`). One sync then lists every
/// block the default would halt on, instead of stopping at the first.
///
/// A tag mismatch is Haskell `ValidationTagMismatch` (`FailedUnexpectedly` for
/// `is_valid = true` with failing scripts, `PassedUnexpectedly` for
/// `is_valid = false` with passing scripts). By default it refuses the block
/// ([`LedgerError::ValidationTagMismatch`]). It is the only operator escape
/// for a block dugite's evaluator contradicts: `DUGITE_PHASE2_APPLY_FATAL=0`
/// covers the Phase-2 collection error only, because it would leave no trace in
/// the database that the ledger may have diverged.
///
/// "Phase-1" here is every validator error that is not a Phase-2 outcome. That
/// includes the missing-redeemer and missing-script-witness failures of #1288
/// (`MissingSpendRedeemer` and the other `Missing*Redeemer`s,
/// `MissingScriptWitness`). This is correct: Haskell raises them in `UTXOW`
/// (`hasExactSetOfRedeemers`, `babbageMissingScripts`), which is Phase-1, so they
/// are counted and continued like any other Phase-1 failure.
///
/// This is NOT cardano-node behaviour: a block cardano-node refuses is
/// accepted, and the ledger may diverge from that point. It is for surveying a
/// chain for false rejections, never for a node that forges or serves others.
/// The node refuses to start with it and block-producer credentials, and the
/// first counted failure writes [`PHASE1_SURVEY_TAINT_FILE`] into the database,
/// after which a start without the switch is refused: **a database surveyed with
/// any hits must be discarded**, because its ledger state, snapshots included,
/// may hold the effects of blocks the chain rejects.
///
/// It is narrower than `DUGITE_TRUSTED_CATCHUP=1`, which skips validation of
/// fetched blocks entirely: every block is still validated, the block-fatal
/// Phase-2 collection error is unchanged, and decode, header and body checks
/// still refuse. Read once per process.
pub fn phase1_count_and_continue_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let on = parse_count_and_continue_switch(
            std::env::var("DUGITE_PHASE1_COUNT_AND_CONTINUE")
                .ok()
                .as_deref(),
        );
        if on {
            warn!(
                "DUGITE_PHASE1_COUNT_AND_CONTINUE is set: a fetched block whose \
                 transactions fail Phase-1 validation, or whose is_valid tag contradicts \
                 the Plutus evaluation of their scripts, is APPLIED, and each failure is \
                 logged and counted. cardano-node refuses such a block; this ledger may \
                 diverge from the chain. Use it only to survey a chain, and discard the \
                 database if anything was counted."
            );
        }
        on
    })
}

/// The value of `DUGITE_PHASE1_COUNT_AND_CONTINUE`, read strictly: only `1`
/// or `true` (any case) turn it on. Anything else, a padded value included,
/// leaves the default, block-fatal behaviour.
pub fn parse_count_and_continue_switch(value: Option<&str>) -> bool {
    value.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Phase-1 failures of confirmed-block transactions counted under
/// [`phase1_count_and_continue_enabled`]. A counted transaction's block is
/// normally applied, but it can still be refused for another reason (a
/// Babbage+ Phase-2 collection error, or a later check), so this counts
/// failures, not applied blocks. Always 0 by default.
pub static PHASE1_DIVERGENCES_COUNTED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Phase-2 `is_valid` tag mismatches of confirmed-block transactions counted
/// under [`phase1_count_and_continue_enabled`] (either polarity). As for
/// [`PHASE1_DIVERGENCES_COUNTED`], a counted transaction's block is normally
/// applied but may still be refused for another reason, so this counts
/// mismatches, not applied blocks. Always 0 by default.
pub static PHASE2_TAG_MISMATCHES_COUNTED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The file the first counted Phase-1 failure writes into the database
/// directory: the database has been surveyed with hits, and its ledger may
/// have diverged. The node refuses to start on it without the switch.
pub const PHASE1_SURVEY_TAINT_FILE: &str = "phase1-survey-tainted";

/// Where [`PHASE1_SURVEY_TAINT_FILE`] is written: set by the node at start-up.
static PHASE1_SURVEY_TAINT_PATH: std::sync::OnceLock<std::path::PathBuf> =
    std::sync::OnceLock::new();

/// Tell the ledger which database directory to mark when a Phase-1 failure
/// is counted. Only the first call has an effect.
pub fn set_phase1_survey_database(database_path: &std::path::Path) {
    let _ = PHASE1_SURVEY_TAINT_PATH.set(database_path.join(PHASE1_SURVEY_TAINT_FILE));
}

/// Write the taint marker, once per process, naming the first counted failure.
/// `what` completes "transaction X (slot N) ...".
fn mark_phase1_survey_taint(tx_hash: &str, slot: u64, what: &str) {
    static WRITTEN: std::sync::Once = std::sync::Once::new();
    WRITTEN.call_once(|| {
        let Some(path) = PHASE1_SURVEY_TAINT_PATH.get() else {
            return;
        };
        let body = format!(
            "A block whose transaction {tx_hash} (slot {slot}) {what} was applied under \
             DUGITE_PHASE1_COUNT_AND_CONTINUE=1. This database's ledger may diverge from the \
             chain: discard it and resync.\n"
        );
        if let Err(e) = std::fs::write(path, body) {
            error!(
                path = %path.display(),
                "Failed to write the Phase-1 survey taint marker: {e}. Discard this \
                 database by hand: its ledger may diverge from the chain."
            );
        }
    });
}

/// `true` for the validator errors that describe the Phase-2 (Plutus)
/// outcome rather than a Phase-1 predicate: the `is_valid` tag disagreeing
/// with evaluation, a collection error, or a dugite-CEK panic.
fn is_phase2_outcome_error(e: &ValidationError) -> bool {
    matches!(
        e,
        ValidationError::ScriptFailed(_)
            | ValidationError::IsValidTagMismatch { .. }
            | ValidationError::Phase2CollectError(_)
            | ValidationError::Phase2ByronTxOutInContext(_)
            | ValidationError::Phase2ContextError(_)
            | ValidationError::Phase2NoCostModel { .. }
            | ValidationError::Phase2EvalPanic(_)
    )
}

/// How a confirmed transaction's `is_valid` tag contradicts the Plutus
/// evaluation of its scripts (Haskell `TagMismatchDescription`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum TagMismatch {
    /// `is_valid = true`, but the scripts fail (`FailedUnexpectedly`). Carries
    /// the evaluator's message.
    FailedUnexpectedly(String),
    /// `is_valid = false`, but the scripts pass (`PassedUnexpectedly`).
    PassedUnexpectedly,
}

/// The tag mismatch, if any, that a transaction's Phase-2 evaluation result
/// shows. Only a script EVALUATION outcome speaks to the tag: a collection
/// error (`CollectErrors`, decided by the callers) and a dugite CEK panic
/// (`EvalPanic`, not an outcome Haskell has) are neither a pass nor a fail,
/// so they never yield a mismatch here.
///
/// Haskell, cardano-ledger 95b369053fd3 (the node 11.2.x ledger):
/// `Babbage/Rules/Utxos.hs` L139-155 `expectScriptsToPass` (Conway
/// `conwayEvalScriptsTxValid` calls it, `Conway/Rules/Utxos.hs` L248) raises
/// `ValidationTagMismatch (IsValid True) (FailedUnexpectedly …)` on `Fails`;
/// L201-215 `babbageEvalScriptsTxInvalid` raises
/// `ValidationTagMismatch (IsValid False) PassedUnexpectedly` on `Passes`.
#[cfg(any(feature = "parallel-verification", test))]
fn phase2_tag_mismatch(
    is_valid: bool,
    result: &Result<(), crate::plutus::PlutusError>,
) -> Option<TagMismatch> {
    match (is_valid, result) {
        (true, Err(crate::plutus::PlutusError::EvalFailed(msg))) => {
            Some(TagMismatch::FailedUnexpectedly(msg.clone()))
        }
        (false, Ok(())) => Some(TagMismatch::PassedUnexpectedly),
        _ => None,
    }
}

/// Decide what a block apply does with a tag mismatch of a transaction of a
/// block received from a peer (#1188: both polarities used to be logged and
/// trusted, which let a block producer spend a script-locked UTxO with a failing
/// script, or take the collateral for a passing one): refuse the block, as Haskell does (the
/// `ValidationTagMismatch` is a `UTXOS` predicate failure, so `LEDGER`,
/// `LEDGERS` and `BBODY` fail and `applyBlockEither` returns `Left`), unless
/// the operator survey switch is on, which logs, counts and applies the block
/// as tagged.
fn reject_or_count_tag_mismatch(
    block: &Block,
    tx: &dugite_primitives::transaction::Transaction,
    mismatch: TagMismatch,
    count_and_continue: bool,
) -> Result<(), LedgerError> {
    let (block_flag, detail) = match &mismatch {
        TagMismatch::FailedUnexpectedly(msg) => (true, format!("FailedUnexpectedly: {msg}")),
        TagMismatch::PassedUnexpectedly => (false, "PassedUnexpectedly".to_string()),
    };
    if !count_and_continue {
        return Err(LedgerError::ValidationTagMismatch {
            slot: block.slot().0,
            tx_hash: tx.hash.to_hex(),
            block_flag,
            eval_result: !block_flag,
            detail,
        });
    }
    PHASE2_TAG_MISMATCHES_COUNTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    mark_phase1_survey_taint(
        &tx.hash.to_hex(),
        block.slot().0,
        "contradicts its is_valid tag (ValidationTagMismatch)",
    );
    error!(
        tx_hash = %tx.hash.to_hex(),
        slot = block.slot().0,
        block = block.block_number().0,
        era = ?block.era,
        is_valid = block_flag,
        mismatch = %detail,
        "Phase-2 is_valid tag mismatch on confirmed block (count-and-continue)"
    );
    Ok(())
}

/// Decide what a `ValidateAll` block apply does with the validator's errors
/// for one transaction of a block received from a peer.
///
/// **Every Phase-1 error rejects the whole block.** Haskell applies a block
/// body through `BBODY` → `LEDGERS` → `LEDGER`, folding each transaction over
/// the state left by the previous one
/// (`Cardano.Ledger.Shelley.Rules.Ledgers.ledgersTransition`:
/// `foldM (\ !curLedgerState (ix, tx) -> … trans @(EraRule "LEDGER" era) …)`),
/// and any predicate failure in that tree makes the block a `Left`
/// (`Cardano.Ledger.Shelley.API.Validation.applyBlockEither`:
/// `f : fs -> Left $ BlockTransitionError $ f :| fs`). ouroboros-consensus
/// applies every block it has not validated before with `STS.ValidateAll`
/// (`Ouroboros.Consensus.Ledger.Abstract.defaultApplyBlockLedgerResult`);
/// only re-application of an already-validated block uses `ValidateNone`,
/// which is dugite's [`BlockValidationMode::ApplyOnly`]. There is no
/// tolerated Phase-1 class, and no "missing input" tolerance: the UTxO the
/// block is validated against is the full state reached by applying every
/// predecessor, so an unresolved input means the block (or the local state)
/// is wrong. Sources: cardano-ledger `f649f975`, ouroboros-consensus
/// 4.2.1.0 `82ecba32`.
///
/// Phase-2 outcomes: a Babbage+ collection error is block-fatal (Haskell
/// `UtxosFailure (CollectErrors …)`, raised for either tag), and so is an
/// `is_valid` disagreement with the evaluation (Haskell
/// `ValidationTagMismatch`, see [`phase2_tag_mismatch`]) unless the survey
/// switch counts it. A CEK panic, and a collection error that is not fatal here
/// (an Alonzo block, `DUGITE_PHASE2_APPLY_FATAL=0`), are neither a pass nor a
/// fail of the scripts: they are logged and the block is trusted.
fn reject_or_tolerate_confirmed_tx_errors(
    block: &Block,
    tx: &dugite_primitives::transaction::Transaction,
    errors: Vec<ValidationError>,
) -> Result<(), LedgerError> {
    reject_or_tolerate_confirmed_tx_errors_with(
        block,
        tx,
        errors,
        phase1_count_and_continue_enabled(),
    )
}

/// [`reject_or_tolerate_confirmed_tx_errors`] with the survey switch passed
/// in, so both settings are testable in one process.
fn reject_or_tolerate_confirmed_tx_errors_with(
    block: &Block,
    tx: &dugite_primitives::transaction::Transaction,
    mut errors: Vec<ValidationError>,
    count_and_continue: bool,
) -> Result<(), LedgerError> {
    if errors.iter().any(|e| !is_phase2_outcome_error(e)) {
        let err_str: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
        if count_and_continue {
            PHASE1_DIVERGENCES_COUNTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            mark_phase1_survey_taint(
                &tx.hash.to_hex(),
                block.slot().0,
                "fails Phase-1 validation",
            );
            error!(
                tx_hash = %tx.hash.to_hex(),
                slot = block.slot().0,
                block = block.block_number().0,
                era = ?block.era,
                errors = %err_str.join("; "),
                "Phase-1 validation divergence on confirmed block (count-and-continue)"
            );
            // The Phase-2 outcomes of the same tx are still decided below.
            errors.retain(is_phase2_outcome_error);
        } else {
            return Err(LedgerError::BlockTxValidationFailed {
                slot: block.slot().0,
                tx_hash: tx.hash.to_hex(),
                errors: err_str.join("; "),
            });
        }
    }
    for e in &errors {
        match e {
            ValidationError::Phase2CollectError(msg) if collect_error_is_block_fatal(block.era) => {
                return Err(LedgerError::Phase2CollectErrors {
                    slot: block.slot().0,
                    tx_hash: tx.hash.to_hex(),
                    error: msg.clone(),
                });
            }
            // The typed twin of `Phase2CollectError`: identical fatality
            // (`NoCostModel` is fatal in every era that has Plutus, like its
            // string-carried predecessor).
            ValidationError::Phase2NoCostModel { .. } if phase2_collect_fatal_enabled() => {
                return Err(LedgerError::Phase2CollectErrors {
                    slot: block.slot().0,
                    tx_hash: tx.hash.to_hex(),
                    error: e.to_string(),
                });
            }
            // The typed twin of `Phase2CollectError` for the Conway context refusals:
            // the same fatality, decided by the same predicate.
            ValidationError::Phase2ContextError(_) if collect_error_is_block_fatal(block.era) => {
                return Err(LedgerError::Phase2CollectErrors {
                    slot: block.slot().0,
                    tx_hash: tx.hash.to_hex(),
                    error: e.to_string(),
                });
            }
            ValidationError::Phase2ByronTxOutInContext(_)
                if block.era >= Era::Babbage && phase2_collect_fatal_enabled() =>
            {
                return Err(LedgerError::Phase2CollectErrors {
                    slot: block.slot().0,
                    tx_hash: tx.hash.to_hex(),
                    error: e.to_string(),
                });
            }
            // `is_valid = true` and the scripts fail. The validator raises this
            // only for a tx it evaluated itself (a build without
            // `parallel-verification`); the parallel build decides it in
            // `apply_phase2_outcomes`.
            ValidationError::ScriptFailed(msg) => reject_or_count_tag_mismatch(
                block,
                tx,
                TagMismatch::FailedUnexpectedly(msg.clone()),
                count_and_continue,
            )?,
            // `is_valid = false` and the scripts pass. The caller strips this
            // for an `is_valid = false` tx (its Phase-2 verdict is decided by
            // the branch after Phase-1), so it only arrives here from a caller
            // that does not: refuse it all the same.
            ValidationError::IsValidTagMismatch { .. } => reject_or_count_tag_mismatch(
                block,
                tx,
                TagMismatch::PassedUnexpectedly,
                count_and_continue,
            )?,
            other => {
                // Alonzo collection error (time translation never arms the
                // horizon there) or a dugite-CEK panic: the scripts neither
                // passed nor failed, so there is no tag to contradict.
                warn!(
                    tx_hash = %tx.hash.to_hex(),
                    slot = block.slot().0,
                    error = %other,
                    "Phase-2 evaluation could not complete on a confirmed block — \
                     trusting on-chain consensus"
                );
            }
        }
    }
    Ok(())
}

/// Apply the result of a block's Phase-2 (Plutus) evaluation: convert the
/// per-tx [`Phase2Outcome`]s into the block-fatal rejection decision (a
/// Babbage+ collection error, or an `is_valid` tag that contradicts the
/// evaluation), exactly as Step 8d does inline.
///
/// Extracted so the deferred bulk-sync path can reproduce the identical
/// fatality decision after pooling+evaluating work items across many blocks
/// (see [`LedgerState::apply_block_defer_phase2`]). It is a **pure function of
/// `(block, outcomes)`** — it mutates no ledger state (state is already applied
/// in Step 8b), so deferring *when* it runs cannot change *what* it decides.
///
/// Returns `Err(Phase2CollectErrors)` for a block-fatal collection error,
/// `Err(ValidationTagMismatch)` for a tag mismatch (either polarity) and
/// `Ok(())` otherwise. Under the survey switch
/// ([`phase1_count_and_continue_enabled`]) a tag mismatch is counted and the
/// block continues.
#[cfg(feature = "parallel-verification")]
pub fn apply_phase2_outcomes(
    block: &Block,
    outcomes: Vec<crate::plutus::Phase2Outcome>,
) -> Result<(), LedgerError> {
    apply_phase2_outcomes_with(block, outcomes, phase1_count_and_continue_enabled())
}

/// [`apply_phase2_outcomes`] with the survey switch passed in, so both settings
/// are testable in one process.
#[cfg(feature = "parallel-verification")]
fn apply_phase2_outcomes_with(
    block: &Block,
    outcomes: Vec<crate::plutus::Phase2Outcome>,
    count_and_continue: bool,
) -> Result<(), LedgerError> {
    for outcome in outcomes {
        // Look up the transaction by index. Duplicate txs were skipped during
        // the loop (not added to work_items), so every outcome.tx_idx is valid.
        let tx = match block.transactions.get(outcome.tx_idx) {
            Some(t) => t,
            None => continue,
        };
        // A phase-2 COLLECTION error is block-fatal in Babbage+ regardless
        // of the is_valid tag — Haskell raises `UtxosFailure (CollectErrors …)`
        // before any script runs, so every honest node rejects this block.
        // Carve-outs: CEK panics (not a Haskell error class — correction 3) and
        // UTxO-gap work items (inputs unresolved during best-effort partial
        // replay — correction 4) stay warn-and-trust. Alonzo blocks never arm
        // the time-translation horizon (correction 2) and keep warn-only
        // semantics for the remaining collect classes (no false fatality).
        //
        // `NoCostModel` is NOT decided here: the validator raises it before any
        // script runs (`Phase2CollectError`, handled in
        // `reject_or_tolerate_confirmed_tx_errors_with`, which refuses it in
        // Alonzo as well). Only errors the evaluator raises reach this function,
        // and those stay warn-only in Alonzo.
        if let Err(e) = &outcome.result {
            if e.is_eval_panic() {
                warn!(
                    tx_hash = %tx.hash.to_hex(),
                    slot = block.slot().0,
                    error = %e,
                    "Phase-2 evaluator PANIC on confirmed block — trusting \
                     on-chain consensus (dugite CEK robustness gap; never \
                     block-fatal at apply)"
                );
                continue;
            }
            if e.is_collect_error()
                && block.era >= Era::Babbage
                && outcome.utxo_complete
                && phase2_collect_fatal_enabled()
            {
                return Err(LedgerError::Phase2CollectErrors {
                    slot: block.slot().0,
                    tx_hash: tx.hash.to_hex(),
                    error: e.to_string(),
                });
            }
        }
        // The scripts ran to a verdict that the tag contradicts: the block is
        // invalid on every honest node. The tx was already applied as tagged in
        // Step 8b, so under the survey switch the ledger continues exactly as it
        // did when this was warn-and-trust. The dump written by
        // `run_phase2_parallel` (`DUGITE_PHASE2_DUMP_DIR`) is the offline repro
        // for a CEK that is over-permissive (`is_valid=false`) or over-strict
        // (`is_valid=true`).
        if let Some(mismatch) = phase2_tag_mismatch(outcome.is_valid, &outcome.result) {
            reject_or_count_tag_mismatch(block, tx, mismatch, count_and_continue)?;
            continue;
        }
        // The scripts failed and the tag says `is_valid = false`: the evaluation
        // COMPLETED and agrees with the chain (Haskell `babbageEvalScriptsTxInvalid`
        // on `Fails`), the expected shape of every such transaction. It is not a
        // "could not complete", and logging it as one buried the evaluations that
        // really could not finish. (`is_valid = true` with failing scripts is a
        // mismatch, decided above.)
        if !outcome.is_valid {
            if let Err(crate::plutus::PlutusError::EvalFailed(msg)) = &outcome.result {
                debug!(
                    tx_hash = %tx.hash.to_hex(),
                    slot = block.slot().0,
                    error = %msg,
                    "Phase-2 scripts failed as the is_valid=false tag says"
                );
                continue;
            }
        }
        // No verdict: a collection error that was not fatal above (an Alonzo
        // block, an incomplete UTxO, or `DUGITE_PHASE2_APPLY_FATAL=0`). The
        // scripts neither passed nor failed, so no tag is contradicted.
        if let Err(e) = outcome.result {
            warn!(
                tx_hash = %tx.hash.to_hex(),
                slot = block.slot().0,
                is_valid = outcome.is_valid,
                error = %e,
                "Phase-2 evaluation could not complete on a confirmed block — \
                 trusting on-chain consensus"
            );
        }
    }
    Ok(())
}

impl LedgerState {
    /// Build a read-only rule context for era rule dispatch.
    ///
    /// Assembles all the immutable per-block parameters that era rules need
    /// without requiring a `&mut self` borrow.
    ///
    /// NOTE: Cannot be used inside the per-tx loop of `apply_block` because it
    /// borrows `&self` (including `&self.epochs.protocol_params`) which conflicts
    /// with the `&mut self.epochs` needed for `apply_valid_tx`. Use inline
    /// `RuleContext` construction with `cached_params` instead.
    #[allow(dead_code)]
    fn build_rule_context<'a>(&'a self, block: &Block, tx_index: u64) -> RuleContext<'a> {
        RuleContext {
            params: &self.epochs.protocol_params,
            current_slot: block.slot().0,
            current_epoch: self.epoch,
            era: block.era,
            slot_config: Some(&self.slot_config),
            node_network: self.node_network,
            genesis_delegates: &self.genesis_delegates,
            update_quorum: self.update_quorum,
            epoch_length: self.epoch_length,
            shelley_transition_epoch: self.shelley_transition_epoch,
            byron_epoch_length: self.byron_epoch_length,
            stability_window: self.randomness_stabilisation_window,
            stability_window_3kf: self.stability_window_3kf,
            randomness_stabilisation_window: self.randomness_stabilisation_window,
            tx_index,
            conway_genesis: self.conway_genesis_init.as_ref(),
            max_lovelace_supply: self.max_lovelace_supply,
        }
    }

    /// Apply a block to the ledger state.
    ///
    /// This is the **thin orchestrator** that dispatches era-specific transaction
    /// processing to [`EraRulesImpl`] while retaining cross-cutting concerns
    /// (validation, epoch transitions, nonce evolution) inline.
    ///
    /// When `mode` is `ValidateAll`, each transaction is independently validated
    /// (Phase-1 + Phase-2 Plutus evaluation) and the result is compared against
    /// the block producer's `is_valid` flag. A mismatch rejects the block.
    pub fn apply_block(
        &mut self,
        block: &Block,
        mode: BlockValidationMode,
    ) -> Result<(), LedgerError> {
        // Default path: apply state AND drain Phase-2 inline (byte-identical to
        // the historic behaviour). The returned work-item vec is always empty.
        self.apply_block_impl(block, mode, false)?;
        Ok(())
    }

    /// Apply a block's STATE in-order but **defer** the Phase-2 (Plutus) drain,
    /// returning the captured [`Phase2WorkItem`]s instead of evaluating them.
    ///
    /// Bulk-sync CPU-saturation lever: each [`Phase2WorkItem`] is fully
    /// self-contained (resolved UTxO CBOR + script + per-block `cost_models_cbor`
    /// / `slot_config` / `protocol_major`), so items captured here can be pooled
    /// across many blocks and evaluated together on a rayon pool to fill all
    /// cores — a single block's ~2-3 redeemers can never saturate a 12-core host.
    ///
    /// **Byte-exact contract:** ledger STATE is mutated identically to
    /// [`apply_block`] (Plutus never writes state — it only gates acceptance), so
    /// the caller MUST later run [`apply_phase2_outcomes`] on the drained outcomes
    /// to reproduce the exact block-fatal rejection decision before the block is
    /// exposed. Deferring *when* Plutus runs cannot change *what* it decides
    /// (the fatality verdict is a pure function of the self-contained outcomes).
    pub fn apply_block_defer_phase2(
        &mut self,
        block: &Block,
        mode: BlockValidationMode,
    ) -> Result<Vec<Phase2WorkItem>, LedgerError> {
        self.apply_block_impl(block, mode, true)
    }

    /// Implementation shared by [`apply_block`] (inline drain) and
    /// [`apply_block_defer_phase2`] (deferred drain). When `defer_phase2` is
    /// `true`, Step 8d's `run_phase2_parallel` + fatality loop is skipped and the
    /// captured `phase2_work_items` are returned for later pooled evaluation;
    /// when `false`, the drain runs inline and an empty vec is returned.
    ///
    /// **A rejected `ValidateAll` block leaves the UTxO set as it found it.**
    /// The body below mutates the state transaction by transaction, so an
    /// `Err` part-way through a block would otherwise keep the effects of
    /// the transactions (and the epoch tick, and any era translation) that
    /// ran before the failing step. Haskell's block application is a pure
    /// function: `applyBlockEither` returns `Left` and the ticked,
    /// partially-applied state is discarded
    /// (`Cardano.Ledger.Shelley.API.Validation`, cardano-ledger
    /// `f649f975`). The UTxO set is undone here, through its undo journal;
    /// every other sub-state is undone by the caller, which holds the
    /// [`crate::ledger_seq::LedgerSeq`] whose tip is the pre-block state
    /// ([`Self::restore_after_failed_apply`]). `ApplyOnly` re-applies our
    /// own already-validated blocks and keeps the unjournaled fast path.
    fn apply_block_impl(
        &mut self,
        block: &Block,
        mode: BlockValidationMode,
        defer_phase2: bool,
    ) -> Result<Vec<Phase2WorkItem>, LedgerError> {
        let journal =
            mode == BlockValidationMode::ValidateAll && !self.utxo.utxo_set.journal_is_open();
        if journal {
            self.utxo.utxo_set.begin_journal();
        }
        let result = self.apply_block_impl_unjournaled(block, mode, defer_phase2);
        if journal {
            if result.is_ok() {
                self.utxo.utxo_set.commit_journal();
            } else {
                self.utxo.utxo_set.rollback_journal();
            }
        }
        result
    }

    fn apply_block_impl_unjournaled(
        &mut self,
        block: &Block,
        mode: BlockValidationMode,
        defer_phase2: bool,
    ) -> Result<Vec<Phase2WorkItem>, LedgerError> {
        trace!(
            slot = block.slot().0,
            block_no = block.block_number().0,
            era = ?block.era,
            txs = block.transactions.len(),
            hash = %block.header.header_hash.to_hex(),
            "Ledger: applying block"
        );

        // #733: consume the one-shot apply-time phase-2 horizon set by the
        // async caller at the PRE-block ledger tip (corrections 5/6 — a
        // deterministic per-block snapshot, never a `try_read` inside
        // apply). Taken unconditionally so a stale value can never leak
        // into a later block. Alonzo gate (correction 2): Haskell's Alonzo
        // UTXOS translates time via the linearly-extended EpochInfo and
        // filters `BadTranslation` out of CollectErrors
        // (`isNotBadTranslation`, Alonzo/Rules/Utxos.hs) — past-horizon is
        // structurally non-fatal there, so the horizon only arms for
        // Babbage+ blocks.
        let phase2_horizon = self.phase2_apply_horizon.take();
        let phase2_slot_config = {
            let mut sc = self.slot_config;
            sc.safe_zone_horizon_slot = if block.era >= Era::Babbage {
                phase2_horizon
            } else {
                None
            };
            sc
        };
        let _ = &phase2_slot_config; // used by the ValidateAll tx loop below

        // ── Step 1: Verify block connects to current tip ──────────────────
        //
        // A block must have `prev_hash == ledger.tip.hash`; otherwise it
        // belongs to a different chain and applying it would silently corrupt
        // ledger state. The correct handling of a prev_hash mismatch at the
        // live tip is CHAIN SELECTION: rollback the ledger to the common
        // intersection and replay the winning fork. That happens in the sync
        // loop when ChainSelQueue returns `TriggeredFork` — it must NOT be
        // masked here.
        //
        // Historical note: earlier versions of this function accepted any
        // block whose `block_number` was `tip.block_number + 1` even when
        // `prev_hash` did not match, on the rationale that chunk-file replay
        // could produce different CBOR hashes from the network path. That
        // bypass silently papered over fork switches and led to divergence
        // between VolatileDB.selected_chain and the ledger state — including
        // forged blocks being effectively orphaned from our own view (see
        // issue #439). The bypass is retained ONLY for `ApplyOnly` mode
        // (used during startup chunk-file replay, where the block source is
        // our own trusted ImmutableDB).
        //
        // The one legitimate cause of a Byron prev_hash mismatch during replay
        // is a MISSING EPOCH BOUNDARY BLOCK (EBB) in an ImmutableDB built by a
        // pre-fix dugite. On Byron, every pre-OBFT epoch starts with a
        // content-free EBB that shares its `block_no` with the predecessor
        // main block (EBBs do not increment the chain difficulty). The old
        // VolatileDB→ImmutableDB flush walked entries by
        // `block_no >= last_flushed + 1`, so an EBB was silently dropped
        // whenever a flush batch ended exactly at its predecessor (mainnet
        // Byron: epochs 112/135/145 at 1-in-FLUSH_BATCH_SIZE odds, plus the
        // genesis EBB at block_no 0 deterministically). The first block of
        // the next epoch then declares `prev_hash = <EBB hash>`, which cannot
        // match the last block the ledger holds. EBBs carry NO transactions
        // and NO ledger state, so the dropped block does not affect
        // UTxO/reserves/etc., and applying the canonical successor by
        // sequence number is correct. (The decoder's Byron header hash is
        // byte-exact — `decode_byron_main_block` hashes the captured raw
        // header bytes, matching Haskell `headerHashAnnotated`.)
        //
        // The flush no longer drops EBBs (`ChainDB::flush_to_immutable*` +
        // `VolatileDB::selected_chain_entries_bounded` admit same-block_no
        // EBBs), so a fresh sync/re-import stores the full Byron chain and
        // this fallback never fires. It is RETAINED as the safety net for
        // ImmutableDBs built before the fix, which still lack those EBBs
        // until re-imported. `ValidateAll` mode (used for every live block
        // and every forged block) must reject mismatches unconditionally.
        if self.tip.point != Point::Origin {
            if let Some(tip_hash) = self.tip.point.hash() {
                if block.prev_hash() != tip_hash {
                    let is_sequential_successor =
                        block.block_number().0 == self.tip.block_number.0 + 1;
                    match mode {
                        BlockValidationMode::ApplyOnly
                            if is_sequential_successor && block.era == Era::Byron =>
                        {
                            tracing::info!(
                                block_no = block.block_number().0,
                                tip_block = self.tip.block_number.0,
                                slot = block.slot().0,
                                tip_hash = %tip_hash.to_hex(),
                                got_prev = %block.prev_hash().to_hex(),
                                era = ?block.era,
                                "ApplyOnly (Byron): accepting block by sequence number despite \
                                 prev_hash mismatch — this block's prev_hash points at an \
                                 epoch-boundary block (EBB) that a pre-fix flush dropped from \
                                 the ImmutableDB (EBBs share their block_no with the \
                                 predecessor and were skipped at flush batch boundaries). \
                                 EBBs carry no ledger state, so applying the canonical \
                                 successor is correct. Re-import (mithril-import or \
                                 from-genesis re-sync) to restore the missing EBBs."
                            );
                        }
                        _ => {
                            return Err(LedgerError::BlockDoesNotConnect {
                                expected: tip_hash.to_hex(),
                                got: block.prev_hash().to_hex(),
                            });
                        }
                    }
                }
            }
        }

        // ── Step 1b: block era tag must match the ledger's era ────────────
        //
        // Every path to `self.era = block.era` (and to `on_era_transition`
        // below) goes through here, in every validation mode. See
        // `check_block_era` for the rule and the Haskell reference.
        self.check_block_era_for_mode(block, mode)?;

        // A chain whose FIRST block is already Conway (or later) never runs the
        // Babbage->Conway `on_era_transition`: `LedgerState::new` boots in
        // Conway, so `block.era > self.era` is false below and the flag that
        // transition sets stayed false (#1416). A genesis-at-Conway ledger in
        // Haskell holds a `ConwayInstantStake`, which has no pointer map, so
        // pointer-addressed outputs must never be counted. The flag reaches
        // `LedgerSeq` through `BlockFieldsDelta::ptr_stake_excluded`.
        //
        // This is the backstop: `init_fresh_ledger` sets the flag before the
        // genesis funds are seeded. It is edge-triggered and clears
        // `ptr_stake`, as `on_era_transition` and `apply_delta_to_state` do,
        // so a state that reaches here with the flag false and pointer stake
        // already counted cannot keep it. Same Origin spelling as the era-check
        // exemption in `check_block_era_inner`.
        if self.tip.point == Point::Origin
            && block.era >= Era::Conway
            && !self.epochs.ptr_stake_excluded
        {
            self.epochs.ptr_stake_excluded = true;
            self.epochs.ptr_stake.clear();
        }

        // #1412: drop any removals a previous, failed apply recorded from its
        // era transition; this block's own are recorded below at Step 2.
        self.utxo.diff_seq.era_transition_diff = UtxoDiff::new();

        // ── Step 2: HFC era boundary transformation ─────────────────────
        //
        // When the block era exceeds the current ledger era, dispatch
        // era-specific state transformations via the trait. For Conway this
        // includes discarding pointer-addressed UTxO stake (TranslateEra
        // equivalent) and resetting donations.
        if block.era > self.era {
            let transition_rules = EraRulesImpl::for_era(block.era);
            // Clone protocol_params to break the aliasing conflict between
            // the immutable borrow in RuleContext and &mut self.epochs.
            let transition_params = self.epochs.protocol_params.clone();
            let transition_ctx = RuleContext {
                params: &transition_params,
                current_slot: block.slot().0,
                current_epoch: self.epoch,
                era: block.era,
                slot_config: Some(&self.slot_config),
                node_network: self.node_network,
                genesis_delegates: &self.genesis_delegates,
                update_quorum: self.update_quorum,
                epoch_length: self.epoch_length,
                shelley_transition_epoch: self.shelley_transition_epoch,
                byron_epoch_length: self.byron_epoch_length,
                stability_window: self.randomness_stabilisation_window,
                stability_window_3kf: self.stability_window_3kf,
                randomness_stabilisation_window: self.randomness_stabilisation_window,
                tx_index: 0,
                conway_genesis: self.conway_genesis_init.as_ref(),
                max_lovelace_supply: self.max_lovelace_supply,
            };
            transition_rules.on_era_transition(
                self.era,
                &transition_ctx,
                &mut self.utxo,
                &mut self.certs,
                &mut self.gov,
                &mut self.consensus,
                &mut self.epochs,
            )?;
            self.record_era_transition(block);
        }

        // ── Step 3: Epoch transitions ─────────────────────────────────────
        //
        // When multiple epochs are skipped (e.g., after offline time or Mithril
        // import), process each intermediate epoch transition individually.
        // Dispatched through EraRulesImpl for the block's era (post-HFC).
        let block_epoch = EpochNo(self.epoch_of_slot(block.slot().0));
        // #1084: captured BEFORE the while loop below mutates `self.epoch`.
        // Byron's UPIEC arm (`upiec_epoch_transition`) must evaluate against
        // the FINAL epoch this tick reaches (`block_epoch`), matching
        // upstream's `applyChainTick` — which calls `epochTransition` ONCE
        // per tick with `nextEpoch = slotNumberEpoch slot`, never once per
        // intermediate epoch the catch-up loop below steps through (design
        // doc §2.2, open question §6a).
        let byron_tick_prev_epoch = self.epoch;

        // #977: `solidifyNextEpochPParams` runs FIRST, before the boundary or
        // the prediction — `validatingTickTransition` is
        //
        //     (curEpochNo, nes) <- solidifyNextEpochPParams nes0 slot
        //     nes' <- trans NEWEPOCH (TRC ((), nes, curEpochNo))
        //
        // so on a boundary block the solidify happens and is then overwritten
        // by the reset. That ordering is reproduced rather than optimised away:
        // it is only unobservable while the reset stays unconditional.
        if self.era != Era::Byron && self.epochs.protocol_params.protocol_version_major >= 9 {
            let first_slot_next_epoch = self.first_slot_of_epoch(block_epoch.0.saturating_add(1));
            crate::state::governance::solidify_next_epoch_pparams(
                block.slot().0,
                first_slot_next_epoch,
                self.stability_window_3kf,
                &mut self.gov,
            );
        }

        if block_epoch > self.epoch {
            debug!(
                "Ledger: epoch transition {} -> {} at slot {}",
                self.epoch.0,
                block_epoch.0,
                block.slot().0,
            );
            while self.epoch < block_epoch {
                let next_epoch = EpochNo(self.epoch.0.saturating_add(1));
                let epoch_rules = EraRulesImpl::for_era(block.era);
                let epoch_params = self.epochs.protocol_params.clone();
                let epoch_ctx = RuleContext {
                    params: &epoch_params,
                    current_slot: block.slot().0,
                    current_epoch: self.epoch,
                    era: block.era,
                    slot_config: Some(&self.slot_config),
                    node_network: self.node_network,
                    genesis_delegates: &self.genesis_delegates,
                    update_quorum: self.update_quorum,
                    epoch_length: self.epoch_length,
                    shelley_transition_epoch: self.shelley_transition_epoch,
                    byron_epoch_length: self.byron_epoch_length,
                    stability_window: self.randomness_stabilisation_window,
                    stability_window_3kf: self.stability_window_3kf,
                    randomness_stabilisation_window: self.randomness_stabilisation_window,
                    conway_genesis: self.conway_genesis_init.as_ref(),
                    max_lovelace_supply: self.max_lovelace_supply,
                    tx_index: 0,
                };
                // #615f: per-epoch-boundary full-state dump fires BEFORE
                // process_epoch_transition so it captures the END of the
                // just-ending epoch (matching Haskell's `currentEpoch=N`
                // last-block-of-N emission).  The post-boundary dump used
                // to label as `next_epoch` but reflected start-of-N+1
                // state, which is an OFF-BY-ONE relative to Haskell's
                // splitter (which takes last-per-epoch).
                //
                // We compute the upcoming RUPD here (without applying it)
                // so the dumper can expose `rewards.total_distributed`
                // as the rewards ABOUT TO BE applied at this boundary —
                // mirroring Haskell's `rewardUpdate` JSON field which
                // shows the queued (un-applied) RUPD.
                //
                // The boundary handler then runs and computes the same
                // RUPD again — compute_reward_update is pure, so this
                // double-compute is wasteful but byte-exact correct.
                #[cfg(feature = "epoch-state-debug")]
                {
                    let _reward_accounts_std: std::collections::HashMap<_, _> = self
                        .certs
                        .reward_accounts
                        .iter()
                        .map(|(k, v)| (*k, *v))
                        .collect();
                    // Mirror the boundary handler's pre-AVVM-reserves adjustment at
                    // the Shelley→Allegra boundary (see `pending_avvm_return`); a
                    // non-consuming read so `process_epoch_transition` still applies it.
                    let dbg_reward_reserves = Lovelace(
                        self.epochs
                            .reserves
                            .0
                            .saturating_sub(self.epochs.pending_avvm_return),
                    );
                    let upcoming_rupd = crate::state::rewards::compute_reward_update(
                        &self.epochs.prev_protocol_params,
                        &self.epochs.prev_d,
                        self.epochs.prev_protocol_version_major,
                        self.epochs.snapshots.go.as_ref(),
                        &self.epochs.snapshots.bprev_blocks_by_pool,
                        self.epochs.snapshots.ss_fee,
                        dbg_reward_reserves,
                        self.epochs.treasury,
                        &_reward_accounts_std,
                        self.epochs.rupd_addrs_rew.as_deref(),
                        self.epoch_length,
                        self.shelley_transition_epoch,
                        self.max_lovelace_supply,
                        &self.epochs.non_myopic,
                        self.epochs.rupd_monetary,
                        // Non-consuming clone, unlike the production call
                        // site's `.take()` — this debug dump runs BEFORE the
                        // real boundary handler and must not steal the
                        // in-flight fold the real computation still needs.
                        self.epochs.rupd_fold.fold.clone(),
                    );
                    crate::state::epoch_state_debug::maybe_dump(
                        self,
                        self.epoch.0,
                        block.slot().0,
                        Some(&upcoming_rupd),
                    );
                }

                epoch_rules.process_epoch_transition(
                    next_epoch,
                    &epoch_ctx,
                    &mut self.utxo,
                    &mut self.certs,
                    &mut self.gov,
                    &mut self.epochs,
                    &mut self.consensus,
                )?;
                self.epoch = next_epoch;
                // #11: the startStep-frozen fvAddrsRew set just consumed by this
                // boundary's RUPD is cleared so the new epoch re-captures it.
                // (Subsequent skipped-epoch boundaries see None → fall back to
                // boundary accounts, matching Haskell's forced startStep.)
                self.epochs.rupd_addrs_rew = None;
                // #1072: the pulser for the closed epoch has been consumed.
                // The new epoch starts with none, and re-arms only when a block
                // lands past its own 4k/f mark.
                self.epochs.rupd_pulser_started = false;
                self.epochs.rupd_monetary = None;
                // #1071: the wire mirror moves with the pair above.
                self.epochs.rupd_snapshot = None;
                // The consumed pulser's position goes with it, so the next
                // epoch's pulser starts at 0. This is the ONLY reset: a count
                // left over from this epoch would make a fold restored in the
                // next one replay this epoch's pulses on top of its own.
                self.epochs.rupd_pulses = 0;
            }
        } else if self.era != Era::Byron && self.epochs.protocol_params.protocol_version_major >= 9
        {
            // #977: `predictFuturePParams` runs on every NON-boundary tick.
            // Haskell's NEWEPOCH takes the boundary branch or this one, never
            // both — which is why this is an `else`.
            crate::state::governance::predict_future_pparams(&mut self.gov);
        }

        // #11 startStep capture: the first time this (Shelley+) epoch's
        // block slot crosses `epoch_first_slot + randomness_stabilisation_window`
        // (4k/f), freeze the registered reward-account credential set — BEFORE
        // applying this block's certificates. Mirrors Haskell's RUPD pulser
        // `FreeVars.fvAddrsRew = Map.keysSet(accounts)`, captured during TICK
        // (which precedes the block body). The next epoch boundary's
        // `compute_reward_update` uses this frozen set for the pv≤6 member +
        // leader reward prefilters instead of boundary-time accounts. pv≥7
        // bypasses the prefilter, so we skip the (potentially large) snapshot.
        //
        // PV GATE: the RUPD this freeze feeds is the one applied at the NEXT
        // boundary, which Haskell computes under prevPParams — i.e. THIS
        // epoch's previous-boundary params (`prev_protocol_version_major`),
        // NOT the current curPParams. Gating on curPParams skipped the freeze
        // during the Vasil epoch itself (ep365: cur=pv7, prev=pv6): Haskell's
        // pulser still ran the pv6 prefilter with its mid-epoch frozen set,
        // while dugite fell back to boundary-time accounts — accounts
        // deregistered between the 4k/f mark and the boundary were never
        // computed (left in reserves) where Haskell computes-then-routes them
        // to treasury. Observed live at mainnet 365→366: treasury short
        // 857600586 lovelace, reserves correspondingly high.
        // #1072: record that a RUPD pulser exists for this epoch. Haskell's
        // `ShelleyRUPD` leaves `SNothing` until a block arrives with
        // `determineRewardTiming /= RewardsTooEarly`; a boundary reached with
        // `SNothing` applies NO reward update at all. Ungated by protocol
        // version — unlike the pv≤6 `addrs_rew` prefilter below, this governs
        // whether the update happens AT ALL, in every era.
        if block.era != Era::Byron && !self.epochs.rupd_pulser_started {
            let window = crate::state::reward_pulser::RewardWindow::new(
                self.first_slot_of_epoch(self.epoch.0),
                self.randomness_stabilisation_window,
            );
            if window.classify(block.slot()) != crate::state::reward_pulser::RewardTiming::TooEarly
            {
                self.epochs.rupd_pulser_started = true;

                // Phase 1a: freeze the monetary step HERE, from the state as it
                // stands at the mark — Haskell's `startStep` reads
                // `casReserves`/`prevPParams`/`ssFee`/`nesBprev` at this instant,
                // not at the boundary.
                let pp = &self.epochs.prev_protocol_params;
                let blocks: u64 = self.epochs.snapshots.bprev_blocks_by_pool.values().sum();
                let monetary = crate::state::reward_pulser::start_step_monetary(
                    (pp.rho.numerator, pp.rho.denominator),
                    (pp.tau.numerator, pp.tau.denominator),
                    (self.epochs.prev_d.numerator, self.epochs.prev_d.denominator),
                    pp.active_slot_coeff_rational(),
                    self.epochs.reserves.0,
                    self.epochs.snapshots.ss_fee.0,
                    blocks,
                    self.epoch_length,
                    // The node's CONFIGURED supply, not the constant: they
                    // coincide on mainnet but a network with a different
                    // maxLovelaceSupply would freeze the wrong total_stake,
                    // and total_stake is sigma's denominator.
                    self.max_lovelace_supply,
                );
                self.epochs.rupd_monetary = Some(monetary);
                // This process froze the pulser, so the fold built from it is
                // the one cardano-node holds, credential for credential.
                self.epochs.rupd_fold = crate::state::reward_pulser::InFlightFold {
                    exact_from_mark: true,
                    ..Default::default()
                };
                // `startStep` builds an unpulsed pulser: `rupd_pulses` is
                // already 0, reset with the previous pulser at the boundary
                // (the only place it is reset; a pulser is only ever created
                // after one, or on a ledger that has never pulsed).

                // #1071: `nesRu` becomes `SJust (Pulsing snap pulser)` — the
                // WIRE mirror of the pair set above (see
                // `EpochSubState::rupd_snapshot`'s doc for why it is a
                // separate field). Its `likelihoods`/`leaders` are filled in
                // below, on the first pulse — they need the per-pool table,
                // which does not exist yet at this instant.
                self.epochs.rupd_snapshot =
                    Some(crate::state::reward_pulser::PulsingRewUpdate::Pulsing(
                        Box::new(crate::state::reward_pulser::RewardSnapShot {
                            fees: self.epochs.snapshots.ss_fee,
                            protocol_version: (
                                self.epochs.prev_protocol_version_major,
                                pp.protocol_version_minor,
                            ),
                            // `rewNonMyopic` — the OLD estimate, as it stood
                            // before THIS epoch's `updateNonMyopic` runs at the
                            // boundary.
                            non_myopic: self.epochs.non_myopic.clone(),
                            delta_r1: Lovelace(monetary.delta_r1),
                            r: Lovelace(monetary.r),
                            delta_t1: Lovelace(monetary.delta_t1),
                            likelihoods: std::collections::HashMap::new(),
                            leaders: std::collections::HashMap::new(),
                            free_vars: crate::state::reward_pulser::FreeVars {
                                // `fvAddrsRew`. Up to pv6 it is the member
                                // prefilter's set, filled in below by the same
                                // mechanism as `rupd_addrs_rew`. Above pv6 no
                                // reward reads it, so `rupd_addrs_rew` stays
                                // `None`; this wire-only copy is taken HERE, at
                                // the freeze, before this block's certificates
                                // apply — the instant `startStep` reads
                                // `accounts` — because the `Pulsing` arm of
                                // `nesRu` reports it and it cannot be rebuilt
                                // from the live accounts later.
                                addrs_rew: (self.epochs.prev_protocol_version_major > 6).then(
                                    || {
                                        std::sync::Arc::new(
                                            self.certs
                                                .reward_accounts
                                                .keys()
                                                .copied()
                                                .collect::<std::collections::HashSet<_>>(),
                                        )
                                    },
                                ),
                                total_stake: monetary.total_stake,
                                prot_ver: (
                                    self.epochs.prev_protocol_version_major,
                                    pp.protocol_version_minor,
                                ),
                            },
                        }),
                    ));
            }
        }

        // Phase 1b: freeze `fvAddrsRew` — and freeze it BEFORE the first pulse.
        //
        // Upstream cannot get this order wrong because it has no order to get
        // wrong: `startStep` builds the pulser and its `FreeVars` — including
        // `fvAddrsRew = Map.keysSet (accounts ^. accountsMapL)` — in ONE
        // expression (PulsingReward.hs:89-212, fvAddrsRew at :201), so no pulse
        // can possibly precede the capture. dugite splits creation from pulsing
        // into two statements, which makes their order load-bearing.
        //
        // It was the wrong way round, and that is #1074: the trigger block's
        // FIRST pulse folded `ceil(N/8640)` queue-head credentials while
        // `rupd_addrs_rew` was still `None`, i.e. with NO pv<=6 member
        // prefilter. On mainnet one credential deregistered before epoch 233's
        // mark was paid a member reward `rewardOnePoolMember` never creates
        // (Rewards.hs:315), and being unregistered at apply it was routed to
        // TREASURY — where Haskell leaves it in `deltaR2`, i.e. RESERVES.
        // Treasury high / reserves low by 70,698 / 163,916 / 62,209 lovelace at
        // boundaries 233->234, 234->235, 235->236, the first two exact.
        //
        // The `> startstep_slot` comparison matches `RewardWindow::classify`'s
        // `<= start_after => TooEarly`, so the capture lands on the same block
        // that starts the pulser — the instant Haskell freezes at.
        if block.era != Era::Byron
            && self.epochs.prev_protocol_version_major <= 6
            && self.epochs.rupd_addrs_rew.is_none()
        {
            let startstep_slot = self
                .first_slot_of_epoch(self.epoch.0)
                .saturating_add(self.randomness_stabilisation_window);
            if block.slot().0 > startstep_slot {
                let frozen: std::collections::HashSet<dugite_primitives::hash::Hash32> =
                    self.certs.reward_accounts.keys().copied().collect();
                // Mirror into the wire snapshot's `FreeVars.addrs_rew`
                // (#1071) rather than adding a second read path — the two
                // move together by construction, at the one site that
                // captures either.
                if let Some(snap_state) = self.epochs.rupd_snapshot.as_mut() {
                    snap_state.snapshot_mut().free_vars.addrs_rew =
                        Some(std::sync::Arc::new(frozen.clone()));
                }
                self.epochs.rupd_addrs_rew = Some(std::sync::Arc::new(frozen));
            }
        }

        // Phase 3: at most one pulse of the member fold per block, spreading
        // the ~2.55 s mainnet-scale boundary fold (Phase 0) across the
        // pulsing window. Note the block that FREEZES the pulser above (the
        // one that first crosses the 4k/f mark) performs ZERO pulses here —
        // `pulse_rupd_member_fold` builds the fold's initial state on that
        // call and returns without pulsing, matching Haskell's `startStep`,
        // which is a pure constructor. The first real pulse happens on the
        // NEXT block. See that function's doc for the full timing argument
        // (also covers the mirrored one-tick lag on completion).
        //
        // A no-op before the mark (`rupd_state` is None) and idempotent once
        // the balance is exhausted, so it is safe to call unconditionally on
        // every block rather than replicating the window classification here —
        // a second copy of that condition is the N-copies trap (#985/#1015).
        //
        // MUST run after the `fvAddrsRew` capture above. Both read state as it
        // stands before this block's certificates are applied, so the captured
        // set is identical either way; only the pulse's view of it changes.
        if block.era != Era::Byron {
            let prev_d = self.epochs.prev_d.clone();
            let pv = self.epochs.prev_protocol_version_major;
            let k = self.security_param;
            crate::state::rewards::pulse_rupd_member_fold(
                &mut self.epochs,
                &prev_d,
                pv,
                k,
                self.epoch_length,
            );
        }

        // #804: adopt any `GenesisKeyDelegation` certs that matured by this
        // block's slot into `genesis_delegates`. Mirrors Haskell's
        // `adoptGenesisDelegs`, run every block via TICK (NOT gated on an
        // epoch boundary) and BEFORE this block's own transactions are
        // applied — a cert enqueued in THIS block can never mature within
        // this same call, since maturity is always strictly in the future
        // (`slot + stability_window_3kf`).
        crate::eras::common::adopt_matured_genesis_delegs(
            block.slot().0,
            &mut self.future_gen_delegs,
            &mut self.genesis_delegates,
        );

        // ── BBODY rule: block body size equality check ────────────────────
        //
        // Haskell enforces `actual_body_bytes == header.body_size`.  We extract the
        // actual serialized body size from the raw CBOR wire bytes (indices 1..4 of
        // the inner block array) and compare against the header's claim.  This only
        // runs in ValidateAll mode and only when raw_cbor is available (i.e., blocks
        // received from the network, not constructed in-memory).
        // Closes #377.
        if mode == BlockValidationMode::ValidateAll {
            if let Some(ref raw) = block.raw_cbor {
                // Fail closed: a Shelley+ block whose body cannot be measured is not
                // accepted (Byron has no body size).
                if block.era != Era::Byron {
                    let actual_body_size =
                        dugite_serialization::compute_block_body_size_from_cbor(raw)
                            .ok_or(LedgerError::BlockBodyUnmeasurable)?;
                    let claimed = block.header.body_size;
                    if actual_body_size != claimed {
                        return Err(LedgerError::WrongBlockBodySize {
                            actual: actual_body_size,
                            claimed,
                        });
                    }
                }
            }
        }

        // -- Byron BBODY: header body-proof binding (#1214, #1099) ----------
        //
        // `Cardano.Chain.Block.Validation::updateBody` runs
        // `whenBlockValidation (validateBlockProofs b)` BEFORE the delegation,
        // UTxO and update state transitions: the proof in the header must
        // equal the proof recomputed from the body. Without it a peer can pair
        // an honest header with a substituted body. `ValidateAll` only
        // (`NoBlockValidation`, used for replay, skips it). Runs before the
        // Byron tick below so a rejected block leaves no partial state.
        // EBBs carry `byron == None` and have no such proof.
        if mode == BlockValidationMode::ValidateAll && block.era == Era::Byron {
            if let Some(aux) = block.byron.as_ref() {
                crate::eras::byron::verify_body_proof(aux, block.slot().0)?;
            }
        }

        // Allocate a per-block diff to record all UTxO inserts and deletes.
        // Seeded with the era transition's own UTxO removals (#1412), so the
        // diff — and with it rollback and `LedgerSeq` reconstruction — sees them.
        let mut block_diff = std::mem::take(&mut self.utxo.diff_seq.era_transition_diff);

        // ── Step 5: Byron early return ────────────────────────────────────
        //
        // Byron has no scripts, certificates, withdrawals, governance, or
        // multi-asset. Process via dedicated Byron path with per-tx sequential
        // application (earlier tx outputs visible to later txs in the same block).
        if block.era == Era::Byron {
            // #1084: the Byron consensus TICK — UPIEC (epoch transition) +
            // the delegation tick — runs BEFORE the block body, mirroring
            // `Cardano.Chain.Byron.API.Validation::applyChainTick`. EBBs flow
            // through this branch too (empty `transactions`, `block.byron ==
            // None`), and the tick still applies to them: `applyChainTick`
            // runs at every block's slot regardless of body shape.
            if byron_tick_prev_epoch < block_epoch {
                crate::eras::byron::upiec_epoch_transition(
                    &mut self.byron.update,
                    block_epoch.0,
                    self.byron_epoch_length,
                    self.byron.pbft.k,
                );
            }
            crate::eras::byron::tick_delegation(
                &mut self.byron.delegation,
                block.slot().0,
                block_epoch.0,
            );

            // `validateTxAux`'s environment is the ADOPTED protocol parameters
            // (`UTxO.Environment { protocolParameters = UPI.adoptedProtocolParameters
            // updateState }`, `Block/Validation.hs` L428-433): the fee policy and
            // `maxTxSize` as of this point of the block, i.e. after the epoch
            // tick above and before this block's own update payload.
            let tx_env = ByronTxEnv::from_adopted(&self.byron.update.adopted_protocol_parameters);
            let byron_mode = match mode {
                BlockValidationMode::ValidateAll => ByronApplyMode::ValidateAll,
                BlockValidationMode::ApplyOnly => ByronApplyMode::ApplyOnly,
            };

            // Process each Byron transaction one at a time so that outputs
            // created by an earlier transaction in the block are immediately
            // visible to later transactions (within-block spending chains).
            let mut total_byron_fees = Lovelace(0);
            // No duplicate-id skip: Haskell folds `updateUTxOTxWitness` over the
            // block's transactions in order (`UTxO/Validation.hs` L406-413). A second
            // transaction with the same id has the same inputs, which the first one
            // spent, so it fails as `TxValidationMissingInput` like any double spend.
            for tx in &block.transactions {
                let effect = apply_byron_block(
                    std::slice::from_ref(tx),
                    tx_env,
                    block.slot().0,
                    byron_mode,
                    self.network_magic,
                    |input| self.utxo.utxo_set.lookup(input),
                )
                .map_err(|e| LedgerError::BlockTxValidationFailed {
                    slot: e.slot,
                    tx_hash: e.tx_hash,
                    errors: e.reason.to_string(),
                })?;

                // Apply each tx's effects immediately so subsequent txs in the
                // same block see the correct UTxO state.
                for input in &effect.spent {
                    if let Some(spent_output) = self.utxo.utxo_set.lookup(input) {
                        block_diff.record_delete(input.clone(), spent_output);
                    }
                    self.utxo.utxo_set.remove(input);
                }
                for (input, output) in effect.created {
                    block_diff.record_insert(input.clone(), output.clone());
                    self.utxo.utxo_set.insert(input, output);
                }
                total_byron_fees.0 = total_byron_fees.0.saturating_add(effect.fees.0);
            }
            self.utxo.epoch_fees += total_byron_fees;

            // #1084: delegation payload, then update payload — matching
            // `Block/Validation.hs:362-448`'s `updateBody` order (steps 2 and
            // 4; UTxO is step 3, already applied above). `None` for an EBB
            // (no body). The update payload's resolver reads the delegation
            // map AS OF the tick (pre-payload) — design doc §2.4's ordering
            // subtlety, #1074's lesson in miniature: `updateEnv`'s
            // `delegationMap` is bound from the `BodyState`'s ORIGINAL
            // binding, not the one certificates in THIS block produce.
            if let Some(aux) = block.byron.as_ref() {
                let delegation_map_rev_pre_payload =
                    self.byron.delegation.delegation_map_rev.clone();

                // #1092: block signature + delegate-membership check
                // (`PBFT::updateChainDepState` steps 1/3), `ValidateAll`
                // only — block signatures are first-validation-only
                // upstream (`reupdateChainDepState` skips them on replay,
                // design doc §2.1/§8 item 4), so this must run BEFORE the
                // block's own certificates are folded into the delegation
                // map (same pre-payload snapshot the update payload's
                // resolver needs, for the identical reason).
                if byron_mode == ByronApplyMode::ValidateAll {
                    crate::eras::byron::verify_block_signature(
                        aux,
                        self.network_magic,
                        &delegation_map_rev_pre_payload,
                        block.slot().0,
                    )?;
                }

                // PBFT chain-dependent state (`PBFT::updateChainDepState`
                // steps 2/4/5, `reupdateChainDepState` on replay): the signer
                // is the GENESIS key the block's delegate currently holds the
                // delegation of, read from the SAME pre-payload map as the
                // signature check (upstream's ticked ledger view). `ValidateAll`
                // enforces slot monotonicity and the `floor(0.22 k)` window
                // threshold; replay only extends the window, as the next
                // validated block's counts depend on it. Regular blocks only:
                // an EBB (`byron == None`) never enters the window.
                let delegate_hash = crate::eras::byron::byron_key_hash(&aux.delegate_pubkey);
                match delegation_map_rev_pre_payload.get(&delegate_hash).copied() {
                    Some(genesis_key) => crate::eras::byron::pbft_update(
                        &mut self.byron.pbft,
                        block.slot().0,
                        genesis_key,
                        byron_mode == ByronApplyMode::ValidateAll,
                    )?,
                    // ValidateAll rejected this at `verify_block_signature`
                    // above. On replay upstream's `reupdateChainDepState`
                    // would `error`; the window is left as it was rather than
                    // halting a replay on a delegation-state divergence the
                    // next validated block will surface anyway.
                    None => warn!(
                        slot = block.slot().0,
                        "Byron replay: block delegate is not a registered genesis \
                         delegate — PBFT window not extended"
                    ),
                }

                crate::eras::byron::apply_delegation_payload(
                    &mut self.byron.delegation,
                    &self.byron.allowed_delegators,
                    aux,
                    block.slot().0,
                    block_epoch.0,
                    self.byron.pbft.k,
                    self.network_magic,
                    byron_mode,
                )?;
                crate::eras::byron::apply_update_payload(
                    &mut self.byron.update,
                    &self.byron.allowed_delegators,
                    &delegation_map_rev_pre_payload,
                    aux,
                    block.slot().0,
                    self.byron.pbft.k,
                    self.network_magic,
                    byron_mode,
                )?;
            }

            // Track block production (Byron uses OBFT, not VRF)
            if !block.header.issuer_vkey.is_empty() {
                let pool_id = dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey);
                *Arc::make_mut(&mut self.consensus.epoch_blocks_by_pool)
                    .entry(pool_id)
                    .or_insert(0) += 1;
            }
            self.consensus.epoch_block_count += 1;

            // Byron (PBFT/OBFT) does NOT maintain the TPraos `csLabNonce`: in
            // Haskell the Byron ChainDepState has no nonce fields, and
            // `translateChainDepStateByronToShelley` initialises `csLabNonce` to
            // `NeutralNonce`. Keeping `lab_nonce` at NeutralNonce (ZERO) here is
            // load-bearing: the first Shelley epoch-nonce TICKN (mainnet 207->208)
            // copies `lab_nonce` into `last_epoch_block_nonce`, and if that holds a
            // Byron prev-hash then η0(209) = candidate(208) ⭒ byron_hash instead of
            // candidate(208) ⭒ NeutralNonce, breaking VRF on the first epoch-209
            // block. The FIRST Shelley block is what first sets `lab_nonce` (see
            // common.rs / shelley evolve_nonce).
            self.consensus.lab_nonce = dugite_primitives::hash::Hash32::ZERO;

            self.tip = block.tip();
            if block.era > self.era {
                self.record_era_transition(block);
            }
            self.era = block.era;

            self.utxo.diff_seq.push_bounded(
                block.slot(),
                *block.hash(),
                block_diff,
                self.security_param as usize,
            );

            trace!(
                slot = block.slot().0,
                block_no = block.block_number().0,
                utxo_count = self.utxo.utxo_set.len(),
                epoch = self.epoch.0,
                "Ledger: Byron block applied successfully"
            );
            // Byron has no Phase-2; nothing to defer.
            return Ok(Vec::new());
        }

        // Byron -> Shelley: the PBFT window does not survive the transition
        // (`translateChainDepStateByronToShelley` carries no PBFT state). The
        // clear lands in this block's `byron_snapshot` delta (the substate is
        // content-diffed), so a rollback to before the boundary restores it.
        if !self.byron.pbft.signers.is_empty() {
            self.byron.pbft.clear();
        }

        // ══════════════════════════════════════════════════════════════════
        // Shelley+ era block processing via EraRulesImpl
        // ══════════════════════════════════════════════════════════════════

        let rules = EraRulesImpl::for_era(block.era);

        // ── Step 6: Block body validation (ExUnit budgets, ref scripts) ──
        //
        // Dispatched to era rules in ValidateAll mode. Each era checks its own
        // constraints (e.g., Alonzo+ ExUnit budgets, Conway+ ref script size
        // limits). In ApplyOnly mode (historical replay) these checks are
        // skipped — the block was already validated by the producing node.
        if mode == BlockValidationMode::ValidateAll {
            let body_ctx = RuleContext {
                params: &self.epochs.protocol_params,
                current_slot: block.slot().0,
                current_epoch: self.epoch,
                era: block.era,
                slot_config: Some(&self.slot_config),
                node_network: self.node_network,
                genesis_delegates: &self.genesis_delegates,
                update_quorum: self.update_quorum,
                epoch_length: self.epoch_length,
                shelley_transition_epoch: self.shelley_transition_epoch,
                byron_epoch_length: self.byron_epoch_length,
                stability_window: self.randomness_stabilisation_window,
                stability_window_3kf: self.stability_window_3kf,
                randomness_stabilisation_window: self.randomness_stabilisation_window,
                tx_index: 0,
                conway_genesis: self.conway_genesis_init.as_ref(),
                max_lovelace_supply: self.max_lovelace_supply,
            };
            rules.validate_block_body(block, &body_ctx, &self.utxo)?;
        }

        // Pre-compute cost_models CBOR once per block, for the ValidateAll phase-2
        // path only. All consumers (capture_phase2_work_item, the sequential
        // evaluate_plutus_scripts, and the parallel divergence checker) live inside
        // the `if mode == ValidateAll` block / are gated on ValidateAll — in
        // ApplyOnly mode phase-2 is suppressed (SKIP_PHASE2_EVAL), so the value
        // would be unused dead work on the bulk-sync hot path.
        let cost_models_cbor = if mode == BlockValidationMode::ValidateAll {
            self.epochs.protocol_params.cost_models.to_cbor()
        } else {
            None
        };

        // Track processed tx hashes to skip duplicates within a block
        let mut processed_tx_hashes =
            std::collections::HashSet::with_capacity(block.transactions.len());

        // ── Deferred-parallel Phase-2 work items ─────────────────────────
        //
        // When `parallel-verification` is enabled, the per-tx loop resolves
        // Plutus inputs sequentially (ordering-dependent: a tx may spend
        // outputs produced by an earlier tx in the same block) and defers the
        // expensive `eval_phase_two_raw` call to a parallel post-loop pass.
        //
        // Each work item is a self-contained struct (tx CBOR + resolved UTxO
        // pairs + budget params) captured while the UTxO set still reflects
        // the correct apply-point state for that transaction.
        //
        // The `SKIP_PHASE2_EVAL` thread-local is set to `true` before the
        // loop so `validate_transaction_with_pools` suppresses its own phase-2
        // call. Callers outside `apply_block` (mempool, tests) are unaffected.
        // Typically only a small fraction of txs have redeemers, so we start
        // with a zero-allocation Vec and let it grow on demand.
        #[cfg(feature = "parallel-verification")]
        let mut phase2_work_items: Vec<Phase2WorkItem> = Vec::new();
        // Without `parallel-verification` Phase-2 runs inline in the per-tx loop
        // and nothing is ever captured: the (empty) vec only types the return.
        #[cfg(not(feature = "parallel-verification"))]
        let phase2_work_items: Vec<Phase2WorkItem> = Vec::new();
        // Activate the phase-2 skip flag only in ValidateAll mode (the only
        // mode that calls `validate_transaction_with_context`). In ApplyOnly
        // mode, the flag would never be read, but we still set it for safety.
        // The RAII guard restores the previous flag value on every exit —
        // including the early `return Err` / `?` exits below and unwinding —
        // so a failed apply cannot leave Phase-2 suppressed on this thread
        // (#1193). Outside ValidateAll no guard exists, so an enclosing
        // guard's value is left untouched (nested calls, e.g. forging path).
        #[cfg(feature = "parallel-verification")]
        let phase2_skip_guard: Option<crate::validation::Phase2SkipGuard> =
            if mode == BlockValidationMode::ValidateAll {
                Some(crate::validation::Phase2SkipGuard::new())
            } else {
                None
            };

        // Cache block-level values for RuleContext construction inside the loop.
        // We cannot call self.build_rule_context() inside the loop because it
        // borrows &self (via &self.epochs.protocol_params) while we also need
        // &mut self.utxo/certs/gov/epochs. Clone protocol_params once per block
        // to break the aliasing conflict.
        let block_slot = block.slot().0;
        let block_era = block.era;
        let cached_params = self.epochs.protocol_params.clone();

        // ── Per-block timing instrumentation (#698) ──────────────────────
        //
        // Enable with `DUGITE_BLOCK_APPLY_TIMING=1`.  Records cumulative
        // time spent in each major step of the per-tx loop and emits one
        // `info!` log line per block summarising the breakdown.  Used to
        // identify which step (validation, era-rule apply, diff merge) is
        // the dominant cost at any given epoch / state size.
        let timing_enabled = std::env::var("DUGITE_BLOCK_APPLY_TIMING")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let block_start = if timing_enabled {
            Some(std::time::Instant::now())
        } else {
            None
        };
        let mut t_registry_build = std::time::Duration::ZERO;
        let mut t_validate = std::time::Duration::ZERO;
        let mut t_phase2 = std::time::Duration::ZERO;
        let mut t_apply = std::time::Duration::ZERO;
        let mut t_diff_merge = std::time::Duration::ZERO;
        let mut t_ctx_build = std::time::Duration::ZERO;
        let mut tx_count: usize = 0;
        let mut tx_valid_count: usize = 0;
        let mut tx_input_count: usize = 0;
        let mut tx_output_count: usize = 0;
        let mut tx_witness_count: usize = 0;
        let mut tx_redeemer_count: usize = 0;
        let registry_start = std::time::Instant::now();

        // ── Block-level validation registry snapshot ─────────────────────
        //
        // Phase-1 / Phase-2 validation needs read-only views of several
        // ledger registries (pool params, DRep set, committee state,
        // reward accounts, etc.).  These do NOT change during the tx
        // loop — cert/gov apply is the LAST step per tx (see Step 8b
        // below) and validation reads from the pre-tx snapshot, so we
        // build each registry exactly ONCE per block and share it across
        // every transaction via `Arc::clone` (O(1) refcount bump).
        //
        // Previously these were rebuilt from scratch per-tx (one
        // `.keys().copied().collect()` per registry), and the
        // ValidationContext deep-cloned every entry including the
        // ~90 k-entry `reward_accounts` HashMap — ~400 k hash-table
        // entries copied per block on Babbage/Conway preview.  That
        // memcpy alone dominated block-apply time on a fast machine
        // (100-200 ms / block ≈ ~2 blocks/sec end-to-end).  The
        // hoist + Arc share collapses that to micro-seconds per block.
        #[allow(clippy::type_complexity)]
        let (
            mut block_registered_pool_ids,
            mut block_registered_drep_ids,
            mut block_registered_vrf_keys,
            mut block_committee_member_keys,
            mut block_committee_resigned_keys,
            mut block_vote_delegation_keys,
            // `block_active_proposals` is `mut` so we can update it after each
            // proposal-containing tx.  Haskell's `LEDGER` rule processes txs
            // sequentially with updating state, so a vote in tx[j] on a proposal
            // submitted by tx[i] (i < j) in the same block is valid — after tx[i]
            // applies, the proposal is in `vsProposals` and tx[j] can reference it.
            // Without this update dugite logs spurious `GovActionsDoNotExist`
            // warnings for cross-tx same-block proposal+vote patterns.
            mut block_active_proposals,
            mut block_committee_authorized_hot_keys,
            mut block_committee_authorized_elected_hot_keys,
            // Retained for registry-builder signature compatibility; the
            // per-tx ValidationContext now clones the LIVE deposits map
            // (sequential LEDGERS semantics — see the reward-accounts note).
            _block_stake_key_deposits_snap,
            block_constitution_script_hash,
        ): (
            std::sync::Arc<std::collections::HashSet<dugite_primitives::hash::Hash28>>,
            std::sync::Arc<std::collections::HashSet<dugite_primitives::hash::Hash32>>,
            std::sync::Arc<crate::validation::VrfKeyRegistry>,
            std::sync::Arc<std::collections::HashSet<dugite_primitives::hash::Hash32>>,
            std::sync::Arc<std::collections::HashSet<dugite_primitives::hash::Hash32>>,
            std::sync::Arc<std::collections::HashSet<dugite_primitives::hash::Hash32>>,
            std::sync::Arc<
                std::collections::HashMap<
                    dugite_primitives::transaction::GovActionId,
                    crate::validation::ActiveProposal,
                >,
            >,
            std::sync::Arc<std::collections::HashSet<dugite_primitives::hash::Hash32>>,
            std::sync::Arc<std::collections::HashSet<dugite_primitives::hash::Hash32>>,
            imbl::HashMap<dugite_primitives::hash::Hash32, u64>,
            // #1028: doubly-optional guardrail — outer None = no constitution
            // enacted; Some(None) = enacted with NO guardrail (SNothing).
            Option<Option<dugite_primitives::hash::Hash28>>,
        ) = if mode == BlockValidationMode::ValidateAll {
            use std::collections::{HashMap, HashSet};
            use std::sync::Arc;

            // ── Per-source registry cache (bulk-sync apply-ceiling fix) ───────
            //
            // Rebuilding these derived registries from scratch every block was
            // ~51% of apply wall time on preview Conway blocks.  The THREE
            // expensive registries are memoized, each keyed on the structural
            // identity of its OWN source map (see `CachedValidationRegistry`):
            //   • `pools` + `vrf_keys` ← `certs.pool_params`  (Arc::ptr_eq)
            //   • `dreps`              ← `gov.dreps`           (imbl ptr_eq)
            //   • `vote_delegations`   ← `gov.vote_delegations`(imbl ptr_eq)
            // Per-source keying means a vote/proposal block (which bumps the
            // `governance` Arc + `proposals` map but leaves `dreps` /
            // `vote_delegations` structurally identical) still hits both big
            // caches.  The small registries below are cheap and rebuilt fresh.
            //
            // Byte-exact: identical source pointer ⟹ identical contents ⟹
            // identical registry; any mutation copy-on-writes a fresh root.
            let cached = self.cached_validation_registry.take();

            // `pools` + `vrf_keys` ← `certs.pool_params` (Arc ptr-eq).
            // BOTH sources must match, not just `pool_params` — see
            // `CachedValidationRegistry::vrf_key_hashes_src` (#1085).
            let pp_hit = cached
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(&c.pool_params_src, &self.certs.pool_params));
            let vrf_hit = cached
                .as_ref()
                .is_some_and(|c| c.vrf_key_hashes_src.ptr_eq(&self.certs.vrf_key_hashes));
            let pools = if pp_hit {
                Arc::clone(&cached.as_ref().expect("pp_hit implies Some").pools)
            } else {
                Arc::new(self.certs.pool_params.keys().copied().collect())
            };
            let vrf_keys: Arc<crate::validation::VrfKeyRegistry> = if pp_hit && vrf_hit {
                Arc::clone(&cached.as_ref().expect("hit implies Some").vrf_keys)
            } else {
                Arc::new(crate::validation::VrfKeyRegistry {
                    occurrences: self
                        .certs
                        .vrf_key_hashes
                        .iter()
                        .map(|(h, c)| (*h, *c))
                        .collect(),
                    pool_current_vrf: self
                        .certs
                        .pool_params
                        .values()
                        .map(|reg| (reg.pool_id, reg.vrf_keyhash))
                        .collect(),
                })
            };

            // `dreps` ← `gov.dreps` (imbl ptr-eq).
            let dreps_hit = cached
                .as_ref()
                .is_some_and(|c| c.dreps_src.ptr_eq(&self.gov.governance.dreps));
            let dreps: Arc<HashSet<dugite_primitives::hash::Hash32>> = if dreps_hit {
                Arc::clone(&cached.as_ref().expect("dreps_hit implies Some").dreps)
            } else {
                Arc::new(self.gov.governance.dreps.keys().copied().collect())
            };

            // `vote_delegations` ← `gov.vote_delegations` (imbl ptr-eq).
            let vd_hit = cached.as_ref().is_some_and(|c| {
                c.vote_delegations_src
                    .ptr_eq(&self.gov.governance.vote_delegations)
            });
            let vote_delegations: Arc<HashSet<dugite_primitives::hash::Hash32>> = if vd_hit {
                Arc::clone(
                    &cached
                        .as_ref()
                        .expect("vd_hit implies Some")
                        .vote_delegations,
                )
            } else {
                Arc::new(
                    self.gov
                        .governance
                        .vote_delegations
                        .keys()
                        .copied()
                        .collect(),
                )
            };

            // ── Small registries — cheap, always rebuilt fresh ────────────────
            // Current members ∪ `members_to_add` of live UpdateCommittee
            // proposals — Haskell GOVCERT accepts a CommitteeHotAuth from a
            // potential FUTURE member too (`isPotentialFutureMember`).
            let committee_members: Arc<HashSet<dugite_primitives::hash::Hash32>> =
                Arc::new(self.gov.governance.committee_auth_eligible_members());
            let committee_resigned: Arc<HashSet<dugite_primitives::hash::Hash32>> = Arc::new(
                self.gov
                    .governance
                    .committee_resigned
                    .keys()
                    .copied()
                    .collect(),
            );
            let active_proposals: Arc<
                HashMap<
                    dugite_primitives::transaction::GovActionId,
                    crate::validation::ActiveProposal,
                >,
            > = Arc::new(
                self.gov
                    .governance
                    .proposals
                    .iter()
                    .map(|(id, state)| {
                        (
                            id.clone(),
                            crate::validation::ActiveProposal {
                                gov_action: state.procedure.gov_action.clone(),
                                return_addr: state.procedure.return_addr.clone(),
                                deposit: state.procedure.deposit,
                                expires_after_epoch: state.expires_epoch,
                                proposed_in_epoch: state.proposed_epoch,
                            },
                        )
                    })
                    .collect(),
            );
            let committee_authorized_hot_keys: Arc<HashSet<dugite_primitives::hash::Hash32>> =
                Arc::new(self.gov.governance.committee_authorized_hot_keys());
            let committee_authorized_elected_hot_keys: Arc<
                HashSet<dugite_primitives::hash::Hash32>,
            > = Arc::new(self.gov.governance.committee_authorized_elected_hot_keys());
            // #1028: doubly-optional. `None` = no constitution enacted (context
            // unknown, check skipped); `Some(None)` = constitution enacted with
            // NO guardrail script (Haskell `SNothing`), against which a proposal
            // must also supply `SNothing`; `Some(Some(h))` = guardrail `h`.
            // Flattening these two `None`s is what let a guardrail-less
            // constitution accept any `policy_hash` at all.
            let constitution_script_hash: Option<Option<dugite_primitives::hash::Hash28>> = self
                .gov
                .governance
                .constitution
                .as_ref()
                .map(|c| c.script_hash);

            // Refresh the cache with the (possibly rebuilt) large registries and
            // their current source keys.  RHS reads only `&self` immutably and
            // local Arcs; the assignment target is a disjoint field.
            self.cached_validation_registry = Some(crate::state::CachedValidationRegistry {
                pool_params_src: Arc::clone(&self.certs.pool_params),
                vrf_key_hashes_src: self.certs.vrf_key_hashes.clone(),
                pools: Arc::clone(&pools),
                vrf_keys: Arc::clone(&vrf_keys),
                dreps_src: self.gov.governance.dreps.clone(),
                dreps: Arc::clone(&dreps),
                vote_delegations_src: self.gov.governance.vote_delegations.clone(),
                vote_delegations: Arc::clone(&vote_delegations),
            });

            (
                pools,
                dreps,
                vrf_keys,
                committee_members,
                committee_resigned,
                vote_delegations,
                active_proposals,
                committee_authorized_hot_keys,
                committee_authorized_elected_hot_keys,
                // O(1) imbl structural clone — pre-block snapshot for stake_key_deposits validation.
                self.certs.stake_key_deposits.clone(),
                constitution_script_hash,
            )
        } else {
            // ApplyOnly path doesn't enter the per-tx validation arm — we
            // still need to satisfy the type, so populate with cheap empties.
            use std::collections::{HashMap, HashSet};
            use std::sync::Arc;
            (
                Arc::new(HashSet::new()),
                Arc::new(HashSet::new()),
                Arc::new(crate::validation::VrfKeyRegistry::default()),
                Arc::new(HashSet::new()),
                Arc::new(HashSet::new()),
                Arc::new(HashSet::new()),
                Arc::new(HashMap::new()),
                Arc::new(HashSet::new()),
                Arc::new(HashSet::new()),
                imbl::HashMap::new(), // empty imbl::HashMap for stake_key_deposits
                None,
            )
        };
        // Enacted governance roots (Haskell `Proposals.pRoots`) for the
        // `InvalidPrevGovActionId` predicate. Captured ONCE per block, before
        // the tx loop: roots only advance when RATIFY enacts an action at an
        // epoch boundary, never mid-block, so every tx in this block validates
        // against the same roots. Chaining onto a proposal submitted earlier in
        // the same block is handled separately via `block_active_proposals`
        // (in-flight) and the same-tx index check inside the predicate.
        let block_enacted_gov_roots = std::sync::Arc::new(self.enacted_gov_roots());

        // NOTE: the per-tx ValidationContext below takes a FRESH O(1) imbl
        // clone of `self.certs.reward_accounts` for every transaction —
        // Haskell's LEDGERS rule applies txs SEQUENTIALLY, so tx N+1 must
        // validate against the post-tx-N state. A per-BLOCK snapshot here
        // false-positived `StakeKeyHasNonZeroBalance` on the common
        // withdraw-then-deregister same-block chain (observed: 39 spurious
        // divergence warnings during the mainnet ep345-351 sync while the
        // pots stayed byte-exact and the accounts were correctly drained).

        if timing_enabled {
            t_registry_build = registry_start.elapsed();
        }

        // ── Step 8: Per-transaction processing loop ───────────────────────
        for (tx_idx, tx) in block.transactions.iter().enumerate() {
            if !processed_tx_hashes.insert(tx.hash) {
                if mode == BlockValidationMode::ValidateAll {
                    return Err(LedgerError::BlockTxValidationFailed {
                        slot: block.slot().0,
                        tx_hash: tx.hash.to_hex(),
                        errors: "BadInputsUTxO: duplicate transaction hash in block".to_string(),
                    });
                }
                warn!(
                    tx_hash = %tx.hash.to_hex(),
                    slot = block.slot().0,
                    "Duplicate transaction hash in block, skipping"
                );
                continue;
            }
            if timing_enabled {
                tx_count += 1;
                if tx.is_valid {
                    tx_valid_count += 1;
                }
                tx_input_count += tx.body.inputs.len();
                tx_output_count += tx.body.outputs.len();
                tx_witness_count +=
                    tx.witness_set.vkey_witnesses.len() + tx.witness_set.bootstrap_witnesses.len();
                tx_redeemer_count += tx.witness_set.redeemers.len();
            }

            // ── Step 8a: Phase-1 + Phase-2 validation (ValidateAll only) ──
            if mode == BlockValidationMode::ValidateAll {
                // Conway per-tx ref script size limit
                if self.epochs.protocol_params.protocol_version_major >= 9 && tx.is_valid {
                    let tx_ref_script_size = calculate_ref_script_size(
                        &tx.body.inputs,
                        &tx.body.reference_inputs,
                        &self.utxo.utxo_set,
                    );
                    if tx_ref_script_size > MAX_REF_SCRIPT_SIZE_PER_TX {
                        return Err(LedgerError::BlockTxValidationFailed {
                            slot: block.slot().0,
                            tx_hash: tx.hash.to_hex(),
                            errors: format!(
                                "TxRefScriptSizeTooLarge: reference script size {} exceeds \
                                 per-transaction limit {} bytes \
                                 (Conway ppMaxRefScriptSizePerTxG)",
                                tx_ref_script_size, MAX_REF_SCRIPT_SIZE_PER_TX
                            ),
                        });
                    }
                }

                let has_redeemers = !tx.witness_set.redeemers.is_empty();

                // Phase-1 runs for EVERY transaction, whatever its `is_valid`
                // tag. Haskell's LEDGER rule runs UTXOW (and so UTXO and
                // UTXOS) for both tags and only the certificate, withdrawal
                // and governance rules for `IsValid True`
                // (`Conway/Rules/Ledger.hs` L360-440, `Alonzo/Rules/Ledger.hs`
                // L119-139, cardano-ledger f649f975). An `is_valid = false`
                // transaction therefore still needs its witnesses (collateral
                // inputs included), fee, collateral and balance checked: it
                // consumes the collateral, and with a `collateral_return` it
                // moves it. `validate_transaction_with_context` skips the
                // certificate/governance predicates for it.
                {
                    // The Conway treasury-value check (Haskell
                    // `validateTreasuryValue`, `ConwayTreasuryValueMismatch`,
                    // against the treasury at block entry) is the validator's
                    // below: a mismatch rejects the block.

                    // A CommitteeHotAuth for a credential that is neither a
                    // current nor a potential future member is rejected by the
                    // validator below (`UnelectedCommitteeMember`, Haskell
                    // `ConwayCommitteeIsUnknown`).

                    // Full Phase-1 + Phase-2 validation
                    //
                    // ── imbl persistent-map apply path (#698 Task C) ─────────
                    //
                    // `self.certs.reward_accounts` and `self.certs.stake_key_deposits`
                    // are now `imbl::HashMap` (persistent HAMT), so apply-time
                    // mutations (`drain_withdrawal_accounts`, `apply_shelley_cert`)
                    // are O(log N) structural updates — no deep-clone ever fires.
                    // Validation reads the LIVE `self.certs.reward_accounts`
                    // (an O(1) imbl clone, see `with_reward_accounts_imbl` below),
                    // so each tx is checked against the state left by the txs
                    // before it in this block, not a pre-block snapshot.  This
                    // matches Haskell LEDGERS, which threads the ledger state
                    // through the txs sequentially: the withdrawal-drain
                    // predicate sees balances already drained by earlier txs.
                    let tx_size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
                    // All ValidationContext registries are pre-built once per
                    // block above (see "Block-level validation registry
                    // snapshot").  Per-tx construction is just `Arc::clone`
                    // refcount bumps — no hash-table allocation or copying.
                    let ctx_start = if timing_enabled {
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };
                    let mut ctx = crate::validation::ValidationContext::new()
                        .with_active_proposals_arc(std::sync::Arc::clone(&block_active_proposals))
                        .with_enacted_gov_roots_arc(std::sync::Arc::clone(&block_enacted_gov_roots))
                        .with_committee_authorized_hot_keys_arc(std::sync::Arc::clone(
                            &block_committee_authorized_hot_keys,
                        ))
                        .with_committee_authorized_elected_hot_keys_arc(std::sync::Arc::clone(
                            &block_committee_authorized_elected_hot_keys,
                        ))
                        // Cold -> hot map and enacted committee, read LIVE (tiny: at
                        // most a few dozen members) so the GOV predicates can evolve
                        // the committee state through this tx's own certificates.
                        .with_committee_hot_key_registry(
                            self.gov.governance.committee_unresigned_hot_keys(),
                            self.gov
                                .governance
                                .committee_expiration
                                .keys()
                                .copied()
                                .collect(),
                        )
                        .with_pools_arc(std::sync::Arc::clone(&block_registered_pool_ids))
                        .with_dreps_arc(std::sync::Arc::clone(&block_registered_drep_ids))
                        // O(1) imbl clone of the LIVE registry at THIS tx's
                        // apply point: the refund of an UnRegDRep is compared
                        // with the deposit stored by an earlier tx of the block.
                        .with_drep_registry(self.gov.governance.dreps.clone())
                        .with_vrf_key_registry_arc(std::sync::Arc::clone(
                            &block_registered_vrf_keys,
                        ))
                        .with_committee_members_arc(std::sync::Arc::clone(
                            &block_committee_member_keys,
                        ))
                        .with_committee_resigned_arc(std::sync::Arc::clone(
                            &block_committee_resigned_keys,
                        ))
                        .with_treasury(self.epochs.treasury.0)
                        // O(1) imbl clone of the LIVE map at THIS tx's apply
                        // point — Haskell LEDGERS applies txs sequentially,
                        // so a same-block withdraw→deregister chain must see
                        // the post-withdrawal balance (a pre-block snapshot
                        // false-positived StakeKeyHasNonZeroBalance here).
                        .with_reward_accounts_imbl(self.certs.reward_accounts.clone())
                        .with_epoch(self.epoch.0)
                        .with_stake_key_deposits_imbl(self.certs.stake_key_deposits.clone())
                        .with_vote_delegations_arc(std::sync::Arc::clone(
                            &block_vote_delegation_keys,
                        ))
                        // #804: genesis-delegate DELEGATE (hot) keys + quorum,
                        // for `check_mir_genesis_quorum`'s whole-tx MIR
                        // witness check. `self.genesis_delegates` holds at
                        // most a handful of entries even at full Shelley
                        // bootstrap (mainnet genesis seeds exactly 7), so
                        // rebuilding this small set per-tx (rather than
                        // hoisting into the block-level registry snapshot
                        // above) is negligible — unlike the large
                        // pool/DRep/reward-account registries that motivated
                        // that hoist.
                        .with_genesis_delegate_keys(
                            self.genesis_delegates
                                .values()
                                .map(|(delegate_hash, _)| *delegate_hash)
                                .collect(),
                        )
                        .with_update_quorum(self.update_quorum);
                    if let Some(net) = self.node_network {
                        ctx = ctx.with_network(net);
                    }
                    // #1028: `Some(guardrail)` — where `guardrail` may itself be
                    // `None` — means a constitution IS enacted and its guardrail
                    // (present or absent) must be matched exactly.
                    if let Some(guardrail) = block_constitution_script_hash {
                        ctx = ctx.with_constitution_guardrail(guardrail);
                    }
                    if let Some(start) = ctx_start {
                        t_ctx_build += start.elapsed();
                    }
                    let validate_start = if timing_enabled {
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };
                    // An `is_valid = false` transaction's Phase-2 outcome is
                    // decided by the branch below, exactly as before Phase-1
                    // covered it: keep the validator from evaluating scripts a
                    // second time (and from ruling on the tag) for it. In a
                    // `parallel-verification` build the block-level guard
                    // already does this; the extra guard nests and restores.
                    let _invalid_tx_skips_phase2 =
                        (!tx.is_valid).then(crate::validation::Phase2SkipGuard::new);
                    // ctx is consumed (and all per-tx Arc clones dropped) here:
                    // `phase2_slot_config` carries the #733 apply horizon —
                    // inert in parallel builds (phase-2 deferred), live for
                    // the sequential fallback.
                    let result = crate::validation::validate_transaction_with_context(
                        tx,
                        &self.utxo.utxo_set,
                        &self.epochs.protocol_params,
                        block.slot().0,
                        tx_size,
                        Some(&phase2_slot_config),
                        ctx,
                    );
                    if let Some(start) = validate_start {
                        t_validate += start.elapsed();
                    }
                    if let Err(mut errors) = result {
                        if !tx.is_valid {
                            // Phase-2 handling of an invalid transaction is
                            // the branch below; only its Phase-1 verdict
                            // belongs here. A collection error is the
                            // exception: Haskell raises `CollectErrors`
                            // whatever the tag, so it stays and is handled
                            // exactly as for a valid transaction.
                            errors.retain(|e| {
                                !is_phase2_outcome_error(e)
                                    || matches!(
                                        e,
                                        ValidationError::Phase2CollectError(_)
                                            | ValidationError::Phase2ContextError(_)
                                            | ValidationError::Phase2NoCostModel { .. }
                                    )
                            });
                        }
                        reject_or_tolerate_confirmed_tx_errors(block, tx, errors)?;
                    }
                    // ValidationContext consumed by validate_transaction_with_context.
                    // `block_reward_accounts_snap` / `block_stake_key_deposits_snap`
                    // are O(1) imbl structural clones — independent from the live maps.
                    // Apply-time mutations on `self.certs.reward_accounts` etc. are
                    // O(log N) with no CoW deep-clone, and don't affect the snapshots.
                    //
                    // ── Deferred Phase-2 work item capture ───────────────────
                    //
                    // When `parallel-verification` is enabled, `validate_transaction_with_context`
                    // ran with the SKIP_PHASE2_EVAL flag set, so phase-2 was suppressed
                    // above. Capture the work item now — while the UTxO set still
                    // reflects the apply-point state for this transaction. The actual
                    // `eval_phase_two_raw` call runs in the parallel pass after the loop.
                    #[cfg(feature = "parallel-verification")]
                    if tx.is_valid && has_redeemers {
                        let max_ex = (
                            self.epochs.protocol_params.max_tx_ex_units.steps,
                            self.epochs.protocol_params.max_tx_ex_units.mem,
                        );
                        phase2_work_items.push(capture_phase2_work_item(
                            tx_idx,
                            tx,
                            &self.utxo.utxo_set,
                            cost_models_cbor.clone(),
                            max_ex,
                            phase2_slot_config,
                            self.epochs.protocol_params.protocol_version_major as u32,
                        ));
                    }
                }

                if !tx.is_valid && has_redeemers {
                    // Producer claims tx is invalid with scripts present.
                    // Verify scripts actually fail; if they pass, producer is stealing collateral.
                    //
                    // ── Parallel path: defer eval, capture work item ──────────
                    #[cfg(feature = "parallel-verification")]
                    {
                        let max_ex = (
                            self.epochs.protocol_params.max_tx_ex_units.steps,
                            self.epochs.protocol_params.max_tx_ex_units.mem,
                        );
                        phase2_work_items.push(capture_phase2_work_item(
                            tx_idx,
                            tx,
                            &self.utxo.utxo_set,
                            cost_models_cbor.clone(),
                            max_ex,
                            phase2_slot_config,
                            self.epochs.protocol_params.protocol_version_major as u32,
                        ));
                    }
                    // ── Sequential fallback (feature disabled) ────────────────
                    #[cfg(not(feature = "parallel-verification"))]
                    {
                        let max_ex = (
                            self.epochs.protocol_params.max_tx_ex_units.steps,
                            self.epochs.protocol_params.max_tx_ex_units.mem,
                        );
                        let eval_result = evaluate_plutus_scripts(
                            tx,
                            &self.utxo.utxo_set,
                            cost_models_cbor.as_deref(),
                            max_ex,
                            &phase2_slot_config,
                            self.epochs.protocol_params.protocol_version_major as u32,
                        );
                        match &eval_result {
                            // `is_valid = false` but the scripts pass: Haskell
                            // `ValidationTagMismatch … PassedUnexpectedly`,
                            // block-fatal (the survey switch counts it and
                            // falls through to Step 8b, which applies the tx as
                            // invalid).
                            Ok(()) => reject_or_count_tag_mismatch(
                                block,
                                tx,
                                TagMismatch::PassedUnexpectedly,
                                phase1_count_and_continue_enabled(),
                            )?,
                            Err(e)
                                if e.is_collect_error()
                                    && block.era >= Era::Babbage
                                    && phase2_collect_fatal_enabled() =>
                            {
                                // #733: CollectErrors reject the block
                                // regardless of the is_valid tag — Haskell
                                // never reaches script evaluation. UTxO-gap
                                // carve-out: only fatal when every input
                                // resolved.
                                let attempted = tx.body.inputs.len()
                                    + tx.body.reference_inputs.len()
                                    + tx.body.collateral.len();
                                let resolved = crate::plutus::resolve_phase2_utxo_pairs(
                                    tx,
                                    &self.utxo.utxo_set,
                                )
                                .len();
                                if resolved == attempted {
                                    return Err(LedgerError::Phase2CollectErrors {
                                        slot: block.slot().0,
                                        tx_hash: tx.hash.to_hex(),
                                        error: e.to_string(),
                                    });
                                }
                            }
                            Err(_) => {
                                // Genuine script failure (legitimate
                                // is_valid=false path) or CEK panic
                                // (warn-and-trust at apply, #733
                                // correction 3) — collateral consumption
                                // proceeds in Step 8b.
                            }
                        }
                    }
                }
            }

            // ── Step 8b: Apply transaction via era rules ──────────────────
            //
            // Build the RuleContext inline to avoid borrowing &self while also
            // needing &mut self.utxo/certs/gov/epochs. The context references
            // only immutable fields or fields we snapshot before mutation.
            let ctx = RuleContext {
                params: &cached_params,
                current_slot: block_slot,
                current_epoch: self.epoch,
                era: block_era,
                slot_config: Some(&self.slot_config),
                node_network: self.node_network,
                genesis_delegates: &self.genesis_delegates,
                update_quorum: self.update_quorum,
                epoch_length: self.epoch_length,
                shelley_transition_epoch: self.shelley_transition_epoch,
                byron_epoch_length: self.byron_epoch_length,
                stability_window: self.randomness_stabilisation_window,
                stability_window_3kf: self.stability_window_3kf,
                randomness_stabilisation_window: self.randomness_stabilisation_window,
                tx_index: tx_idx as u64,
                conway_genesis: self.conway_genesis_init.as_ref(),
                max_lovelace_supply: self.max_lovelace_supply,
            };

            let apply_start = if timing_enabled {
                Some(std::time::Instant::now())
            } else {
                None
            };
            if !tx.is_valid {
                // Invalid transaction: consume collateral via era rules.
                let diff = rules.apply_invalid_tx(
                    tx,
                    mode,
                    &ctx,
                    &mut self.utxo,
                    &mut self.certs,
                    &mut self.epochs,
                )?;
                if let Some(start) = apply_start {
                    t_apply += start.elapsed();
                }
                let merge_start = if timing_enabled {
                    Some(std::time::Instant::now())
                } else {
                    None
                };
                block_diff.merge(&diff);
                if let Some(start) = merge_start {
                    t_diff_merge += start.elapsed();
                }
            } else {
                // Valid transaction: full LEDGER rule pipeline via era rules.
                // The era rules handle: drain withdrawals, process certificates,
                // apply UTxO changes (consume inputs, produce outputs, accumulate fee),
                // and Conway-specific governance (votes, proposals, donations).
                let diff = rules.apply_valid_tx(
                    tx,
                    mode,
                    &ctx,
                    &mut self.utxo,
                    &mut self.certs,
                    &mut self.gov,
                    &mut self.epochs,
                )?;
                if let Some(start) = apply_start {
                    t_apply += start.elapsed();
                }
                let merge_start = if timing_enabled {
                    Some(std::time::Instant::now())
                } else {
                    None
                };
                block_diff.merge(&diff);
                if let Some(start) = merge_start {
                    t_diff_merge += start.elapsed();
                }

                // #804: enqueue any `GenesisKeyDelegation` certs into the
                // two-phase `future_gen_delegs` queue. This lives on
                // top-level `LedgerState` (not `CertSubState`), so it can't
                // be handled inside `apply_shelley_cert`/`apply_valid_tx`
                // above (see that function's doc comment). Guarded on `pv <
                // 9` to mirror the MIR guard in `apply_shelley_cert` — the
                // cert type is structurally AtMostEra Babbage, so this is
                // defense-in-depth, not a live Conway condition.
                if cached_params.protocol_version_major < 9 {
                    crate::eras::common::enqueue_genesis_key_delegations(
                        tx,
                        block_slot,
                        self.stability_window_3kf,
                        &mut self.future_gen_delegs,
                    );
                }

                // ── Step 8b-post: Update block_active_proposals ───────────
                //
                // After a proposal-containing tx is applied, `self.gov.governance.proposals`
                // now includes the new proposal(s).  Update `block_active_proposals` so
                // that a subsequent tx in the same block that votes on this proposal can
                // resolve it — mirroring Haskell's sequential `LEDGER` rule state updates.
                //
                // This is the cross-tx same-block case: tx[i] proposes, tx[j] (j>i) votes.
                // Haskell accepts because by the time tx[j] is processed, `vsProposals`
                // already contains tx[i]'s proposal.  Without this update dugite logs
                // a spurious `GovActionsDoNotExist` warning for tx[j] and trusts on-chain
                // consensus (which is correct, but the warning is misleading).
                //
                // Only rebuild when the tx actually has proposals; avoid the
                // `Arc::unwrap_or_clone` cost for the common case (no proposals).
                if mode == BlockValidationMode::ValidateAll
                    && !tx.body.proposal_procedures.is_empty()
                {
                    let mut updated_proposals =
                        std::sync::Arc::unwrap_or_clone(block_active_proposals);
                    for (idx, _) in tx.body.proposal_procedures.iter().enumerate() {
                        let id = dugite_primitives::transaction::GovActionId {
                            transaction_id: tx.hash,
                            action_index: idx as u32,
                        };
                        if let Some(state) = self.gov.governance.proposals.get(&id) {
                            updated_proposals.insert(
                                id,
                                crate::validation::ActiveProposal {
                                    gov_action: state.procedure.gov_action.clone(),
                                    return_addr: state.procedure.return_addr.clone(),
                                    deposit: state.procedure.deposit,
                                    expires_after_epoch: state.expires_epoch,
                                    proposed_in_epoch: state.proposed_epoch,
                                },
                            );
                        }
                    }
                    block_active_proposals = std::sync::Arc::new(updated_proposals);
                    // GOVCERT's `isPotentialFutureMember` reads the committee
                    // proposals threaded through LEDGERS, so a member named by
                    // an UpdateCommittee proposed earlier in this block may
                    // authorise a hot key in a later tx. The eligibility set
                    // is current members plus every live proposal's
                    // `members_to_add`; rebuild it from the live state.
                    block_committee_member_keys =
                        std::sync::Arc::new(self.gov.governance.committee_auth_eligible_members());
                }

                // ── Step 8b-post: refresh cert-derived validation registries ──
                //
                // After a cert-containing tx applies (Step 8b inserts/removes
                // into the live pool / DRep / committee / vote-delegation maps),
                // a later tx in the SAME block that acts on those changes must
                // see them: Haskell's LEDGERS rule folds LEDGER over the block's
                // txs sequentially, threading CertState (Shelley `Ledgers.hs`
                // `foldM`), so Conway GOVCERT `UnRegDRep` reads the *mutated*
                // `vsDReps` — a same-block RegDRep→UnRegDRep succeeds and a
                // same-block double-RegDRep is rejected. A pre-block snapshot
                // gets both wrong (observed: spurious `DRepNotRegistered` on
                // preview block 4456609 — a RegDRep then UnRegDRep of the same
                // credential one tx apart). Mirror the `reward_accounts` /
                // `block_active_proposals` sequential refresh for every
                // cert-mutated registry. Guarded on cert presence so the common
                // (payment) tx keeps the O(1) pre-block-snapshot fast path.
                // `block_committee_member_keys` is refreshed with the proposal
                // registry above: it changes via ratification (epoch boundary)
                // and `UpdateCommittee` proposals, not certificates.
                //
                // A Dijkstra sub-transaction's certificates mutate the same live
                // maps (SUBLEDGERS runs inside this tx's Step 8b), so they count
                // too (#1523): without them the next tx of the block validates
                // against registries a sub-transaction has already changed.
                let certs_touched = !tx.body.certificates.is_empty()
                    || tx
                        .body
                        .sub_transactions
                        .iter()
                        .any(|sub| !sub.certificates.is_empty());
                if mode == BlockValidationMode::ValidateAll && certs_touched {
                    block_registered_pool_ids =
                        std::sync::Arc::new(self.certs.pool_params.keys().copied().collect());
                    block_registered_vrf_keys =
                        std::sync::Arc::new(crate::validation::VrfKeyRegistry {
                            occurrences: self
                                .certs
                                .vrf_key_hashes
                                .iter()
                                .map(|(h, c)| (*h, *c))
                                .collect(),
                            pool_current_vrf: self
                                .certs
                                .pool_params
                                .values()
                                .map(|reg| (reg.pool_id, reg.vrf_keyhash))
                                .collect(),
                        });
                    block_registered_drep_ids =
                        std::sync::Arc::new(self.gov.governance.dreps.keys().copied().collect());
                    block_vote_delegation_keys = std::sync::Arc::new(
                        self.gov
                            .governance
                            .vote_delegations
                            .keys()
                            .copied()
                            .collect(),
                    );
                    block_committee_resigned_keys = std::sync::Arc::new(
                        self.gov
                            .governance
                            .committee_resigned
                            .keys()
                            .copied()
                            .collect(),
                    );
                    block_committee_authorized_hot_keys =
                        std::sync::Arc::new(self.gov.governance.committee_authorized_hot_keys());
                    block_committee_authorized_elected_hot_keys = std::sync::Arc::new(
                        self.gov.governance.committee_authorized_elected_hot_keys(),
                    );
                }

                // ── Step 8c: Pre-Conway PP update proposals ───────────────
                //
                // These are NOT part of the era rules because they operate on the
                // epoch sub-state's pending/future maps and are only relevant for
                // Shelley through Babbage (pre-governance PP updates).
                if let Some(ref update) = tx.body.update {
                    let is_future = update.epoch > self.epoch.0;
                    for (genesis_hash, ppu) in &update.proposed_updates {
                        debug!(
                            genesis_hash = %genesis_hash.to_hex(),
                            target_epoch = update.epoch,
                            current_epoch = self.epoch.0,
                            kind = if is_future { "future" } else { "current" },
                            protocol_version = ?ppu.protocol_version_major.zip(ppu.protocol_version_minor),
                            d = ?ppu.d,
                            n_opt = ?ppu.n_opt,
                            "Collected protocol parameter update proposal"
                        );
                        if is_future {
                            self.epochs
                                .future_pp_updates
                                .entry(EpochNo(update.epoch))
                                .or_default()
                                .push((*genesis_hash, ppu.clone()));
                        } else {
                            self.epochs
                                .pending_pp_updates
                                .entry(EpochNo(update.epoch))
                                .or_default()
                                .push((*genesis_hash, ppu.clone()));
                        }
                    }
                }
            }
        }

        // ── Step 8d: Parallel Phase-2 evaluation ─────────────────────────
        //
        // Restore the SKIP_PHASE2_EVAL flag and run all deferred Plutus evals
        // in parallel via rayon. Results are collected in tx_idx order (rayon
        // `par_iter` + `sort_by_key` in `run_phase2_parallel`).
        //
        // Error semantics (per-result), see `apply_phase2_outcomes`:
        //   is_valid=true,  scripts fail → ValidationTagMismatch (FailedUnexpectedly), Err (fatal)
        //   is_valid=false, scripts pass → ValidationTagMismatch (PassedUnexpectedly), Err (fatal)
        //   collection error (Babbage+)  → Phase2CollectErrors, Err (fatal)
        //
        // This mirrors the sequential path exactly: same checks, same error
        // precedence, same result per transaction. The fingerprint is unaffected
        // because ledger state is determined by the UTxO apply (Step 8b), which
        // already ran sequentially above.
        #[cfg(feature = "parallel-verification")]
        {
            drop(phase2_skip_guard);
            // When deferring (bulk-sync pooling), DO NOT drain here — the
            // captured `phase2_work_items` are returned to the caller, which
            // pools them across blocks, evaluates on a rayon pool, and runs
            // `apply_phase2_outcomes` to reproduce the exact fatality decision
            // before exposing the block. The inline path drains immediately so
            // its behaviour (and the apply_bench fingerprint) is unchanged.
            if !defer_phase2
                && mode == BlockValidationMode::ValidateAll
                && !phase2_work_items.is_empty()
            {
                let t_phase2_start = if timing_enabled {
                    Some(std::time::Instant::now())
                } else {
                    None
                };
                let outcomes = run_phase2_parallel(std::mem::take(&mut phase2_work_items));
                if let Some(start) = t_phase2_start {
                    t_phase2 += start.elapsed();
                }
                apply_phase2_outcomes(block, outcomes)?;
            }
        }

        // ── Step 9: Nonce evolution and block production tracking ─────────
        //
        // Dispatched to era rules via `evolve_nonce`. Each era's implementation
        // handles: evolving nonce update (VRF-based), candidate nonce freeze
        // (stability window), lab nonce = prevHashToNonce, and block production
        // counting (incrBlocks with d-parameter gating).
        {
            let nonce_ctx = RuleContext {
                params: &self.epochs.protocol_params,
                current_slot: block.slot().0,
                current_epoch: self.epoch,
                era: block.era,
                slot_config: Some(&self.slot_config),
                node_network: self.node_network,
                genesis_delegates: &self.genesis_delegates,
                update_quorum: self.update_quorum,
                epoch_length: self.epoch_length,
                shelley_transition_epoch: self.shelley_transition_epoch,
                byron_epoch_length: self.byron_epoch_length,
                stability_window: self.randomness_stabilisation_window,
                stability_window_3kf: self.stability_window_3kf,
                randomness_stabilisation_window: self.randomness_stabilisation_window,
                tx_index: 0,
                conway_genesis: self.conway_genesis_init.as_ref(),
                max_lovelace_supply: self.max_lovelace_supply,
            };
            rules.evolve_nonce(&block.header, &nonce_ctx, &mut self.consensus);
        }

        // ── Step 10: Update tip and era ──────────────────────────────────
        self.tip = block.tip();
        self.era = block.era;

        // Record this block's UTxO diff for rollback support.
        //
        // Use `push_bounded` with `security_param` (k) as the cap, exactly as
        // the Byron path does (line ~446 above).  The plain unbounded `push` was
        // the root cause of the ~42 GB from-genesis replay OOM: across 6.8 M
        // Shelley+ blocks the DiffSeq VecDeque grew without bound — ~4 KB per
        // block × 6.8 M ≈ 27 GB in the seq alone, on top of the LSM UTxO store.
        // Immutable blocks cannot be rolled back, so retaining more than k diffs
        // is waste; a k-bounded window is exactly what Haskell's `DiffSeq`
        // semantics require (see ouroboros-consensus `LedgerDB.V2`).
        //
        // Byte-exact safety: `push_bounded` only controls how many diffs are
        // *retained* after the push; the state mutation itself (UTxO inserts /
        // deletes, nonces, certs, etc.) already happened above and is unaffected.
        // Rollback via `DiffSeq` only works within the k-window anyway, and the
        // `LedgerSeq` layer (which also operates over k deltas) is the primary
        // rollback mechanism.  Evicting the oldest diff merely stops us from
        // being able to undo more than k blocks via the fast UTxO-diff path —
        // which matches the Haskell invariant.
        self.utxo.diff_seq.push_bounded(
            block.slot(),
            *block.hash(),
            block_diff,
            self.security_param as usize,
        );

        trace!(
            slot = block.slot().0,
            block_no = block.block_number().0,
            utxo_count = self.utxo.utxo_set.len(),
            epoch = self.epoch.0,
            era = ?self.era,
            "Ledger: block applied successfully"
        );

        if let Some(start) = block_start {
            let total = start.elapsed();
            let accounted =
                t_registry_build + t_ctx_build + t_validate + t_phase2 + t_apply + t_diff_merge;
            let other = total.saturating_sub(accounted);
            // Optional threshold (ms) so bulk replay only logs the slow blocks
            // (`DUGITE_BLOCK_APPLY_TIMING_MIN_MS`); default 0 = log every block.
            let min_ms: u128 = std::env::var("DUGITE_BLOCK_APPLY_TIMING_MIN_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if total.as_millis() >= min_ms {
                tracing::info!(
                    target: "dugite_ledger::apply::timing",
                    slot = block.slot().0,
                    block_no = block.block_number().0,
                    era = ?self.era,
                    txs = tx_count,
                    valid_txs = tx_valid_count,
                    inputs = tx_input_count,
                    outputs = tx_output_count,
                    witnesses = tx_witness_count,
                    redeemers = tx_redeemer_count,
                    total_us = total.as_micros() as u64,
                    registry_us = t_registry_build.as_micros() as u64,
                    ctx_build_us = t_ctx_build.as_micros() as u64,
                    validate_us = t_validate.as_micros() as u64,
                    phase2_us = t_phase2.as_micros() as u64,
                    apply_us = t_apply.as_micros() as u64,
                    merge_us = t_diff_merge.as_micros() as u64,
                    other_us = other.as_micros() as u64,
                    utxo_count = self.utxo.utxo_set.len(),
                    "block apply timing"
                );
            }
        }

        // In deferred mode return the captured Phase-2 work items (possibly
        // empty for ApplyOnly / Byron / script-free blocks); the inline path
        // already drained them above and returns an empty vec.
        #[cfg(not(feature = "parallel-verification"))]
        let mut phase2_work_items = phase2_work_items;
        Ok(if defer_phase2 {
            std::mem::take(&mut phase2_work_items)
        } else {
            Vec::new()
        })
    }

    /// Apply a block and produce a [`LedgerDelta`] capturing all state changes.
    ///
    /// Performs the exact same state mutations as [`apply_block`], and additionally
    /// returns a `LedgerDelta` recording every change. The delta is used by
    /// `LedgerSeq` for O(1) rollback and O(checkpoint_interval) state reconstruction.
    ///
    /// # Implementation
    ///
    /// Delegates to `apply_block()` for all state mutations, then extracts the
    /// UTxO diff from the DiffSeq and builds `BlockFieldsDelta` from post-block state.
    /// Epoch transition deltas capture absolute post-transition values.
    pub fn apply_block_with_delta(
        &mut self,
        block: &Block,
        mode: BlockValidationMode,
    ) -> Result<LedgerDelta, LedgerError> {
        let (delta, _items) = self.apply_block_with_delta_impl(block, mode, false)?;
        Ok(delta)
    }

    /// Like [`apply_block_with_delta`] but **defers** the Phase-2 (Plutus) drain,
    /// returning the captured [`Phase2WorkItem`]s alongside the delta for later
    /// cross-block pooled evaluation (bulk-sync CPU-saturation; see
    /// [`apply_block_defer_phase2`]). The state mutations and the `LedgerDelta`
    /// are byte-identical to [`apply_block_with_delta`]; the caller MUST run
    /// [`apply_phase2_outcomes`] on the drained outcomes before exposing the block
    /// to reproduce the exact block-fatal rejection decision.
    pub fn apply_block_with_delta_defer(
        &mut self,
        block: &Block,
        mode: BlockValidationMode,
    ) -> Result<(LedgerDelta, Vec<Phase2WorkItem>), LedgerError> {
        self.apply_block_with_delta_impl(block, mode, true)
    }

    fn apply_block_with_delta_impl(
        &mut self,
        block: &Block,
        mode: BlockValidationMode,
        defer_phase2: bool,
    ) -> Result<(LedgerDelta, Vec<Phase2WorkItem>), LedgerError> {
        let mut delta = LedgerDelta::new(block.slot(), *block.hash(), block.block_number());
        // #985: record the pre-apply ledger tip — the parent this delta is
        // computed against — so `LedgerSeq::push` can verify the delta chains
        // onto the sequence. Must be captured here, before `apply_block_impl`
        // advances `self.tip`.
        delta.parent_point = Some(self.tip.point.clone());

        // Snapshot pre-block epoch to detect epoch transitions.
        let pre_epoch = self.epoch;
        // Pre-block era starts, to capture the crossing this block records.
        let era_starts_before = self.era_starts.clone();
        // Capture the pre-block governance Arc so we can detect (by pointer)
        // whether this block mutated governance at all.
        let gov_before = std::sync::Arc::clone(&self.gov.governance);
        // Capture the pre-block pool_params Arc pointer so we can detect
        // whether this block mutated pool state (PoolRegistration / PoolRetirement
        // certs). `pool_params` is mutated via `Arc::make_mut` on first-time pool
        // registration — that CoW breaks pointer equality, giving us a cheap
        // "did pool state change?" signal without scanning block contents.
        let pool_params_before = std::sync::Arc::clone(&self.certs.pool_params);
        // Also capture pre-block CONTENT of the plain-HashMap pool fields so we can
        // detect changes that don't go through pool_params (e.g. retirement-only
        // blocks where a pending retirement is added but pool_params is unchanged).
        // Content clones (not lengths): same-length overwrites — a retirement-epoch
        // overwrite, a second re-registration, or a compensating add+remove — leave
        // `len` unchanged but MUST snapshot, else reconstruction keeps the stale
        // retirement epoch / future params (#783). These maps hold only pools with a
        // *pending* action (cleared at epoch boundaries), so the clones are small.
        let pending_retirements_before = self.certs.pending_retirements.clone();
        let future_pool_params_before = self.certs.future_pool_params.clone();
        // Capture the pre-block per-pool block counter Arc pointer so we can
        // detect (by pointer) whether this block mutated it (counted a block
        // and/or cleared it at an epoch boundary). Used to snapshot it
        // absolutely for gap-robust reconstruction (#763).
        let epoch_blocks_before = std::sync::Arc::clone(&self.consensus.epoch_blocks_by_pool);
        // #782: pre-block content clones for the remaining fields that had NO
        // delta representation at all (not even the imprecise len-based check
        // #783 fixed for pool state). Each is content-diffed against the
        // post-block value below; see the field docs on `LedgerDelta` for the
        // per-field rationale (size, mutation frequency).
        let pointer_map_before = self.certs.pointer_map.clone();
        let script_stake_credentials_before = self.certs.script_stake_credentials.clone();
        let pending_mir_reserves_before = self.certs.pending_mir_reserves.clone();
        let pending_mir_treasury_before = self.certs.pending_mir_treasury.clone();
        let pending_mir_delta_reserves_before = self.certs.pending_mir_delta_reserves;
        let pending_mir_delta_treasury_before = self.certs.pending_mir_delta_treasury;
        let genesis_delegates_before = self.genesis_delegates.clone();
        // #804: pre-block content clone of the future-genesis-delegate
        // queue, mirroring `genesis_delegates_before` immediately above.
        let future_gen_delegs_before = self.future_gen_delegs.clone();
        let rupd_addrs_rew_before = self.epochs.rupd_addrs_rew.clone();
        let rupd_pulser_started_before = self.epochs.rupd_pulser_started;
        // #1071: `None` for ~80% of blocks (outside the pulsing window), so
        // this clone is free there; inside the window it clones the frozen
        // `RewardSnapShot`, bounded by pool/credential counts and far smaller
        // than the per-block fold pulse itself.
        let rupd_snapshot_before = self.epochs.rupd_snapshot.clone();
        let rupd_pulses_before = self.epochs.rupd_pulses;
        // #1084: pre-block content clone of the Byron substate, mirroring
        // `genesis_delegates_before`. `None` for every non-Byron block in
        // effect (the substate is inert past the Byron era, so the
        // content-diff below is always `None` then) — the clone cost is
        // real only while a Byron chain is being replayed, and the whole
        // substate is a few KB at most (7 delegation pairs on mainnet, a
        // handful of proposal/vote/endorsement entries during a real
        // proposal window).
        let byron_before = self.byron.clone();

        // Apply the block (all state mutations happen here). In deferred mode
        // this returns the captured Phase-2 work items without draining them.
        let deferred_items = self.apply_block_impl(block, mode, defer_phase2)?;

        // Capture the post-block `imbl` cert maps so state reconstruction
        // (rollback_via_seq / state_at_index / anchor advance) restores them
        // exactly instead of inheriting the stale anchor value. These are
        // mutated in place by `apply_block` and are not represented by the
        // `*_changes` delta vecs. `imbl::HashMap` clone is O(1). This fixes the
        // fork-induced reward-account corruption behind the preprod ep292 halt.
        delta.reward_accounts_snapshot = Some(self.certs.reward_accounts.clone());
        delta.delegations_snapshot = Some(self.certs.delegations.clone());
        delta.stake_key_deposits_snapshot = Some(self.certs.stake_key_deposits.clone());

        // Snapshot pool state when this block mutated it (pool_params Arc pointer
        // changed = first-time registration; or plain-map sizes changed = retirement
        // or re-registration). `pool_params` Arc::clone is O(1); the plain HashMaps
        // hold at most a few entries per block. On reconstruction,
        // `apply_delta_to_state` restores these instead of inheriting the stale
        // anchor value — fixes fork rollback corrupting pool registrations.
        let pool_state_changed =
            !std::sync::Arc::ptr_eq(&pool_params_before, &self.certs.pool_params)
                || self.certs.pending_retirements != pending_retirements_before
                || self.certs.future_pool_params != future_pool_params_before;
        if pool_state_changed {
            delta.pool_params_snapshot = Some(std::sync::Arc::clone(&self.certs.pool_params));
            delta.future_pool_params_snapshot = Some(self.certs.future_pool_params.clone());
            delta.pending_retirements_snapshot = Some(self.certs.pending_retirements.clone());
            delta.pool_deposits_snapshot = Some(self.certs.pool_deposits.clone());
        }

        // Snapshot gov ONLY when this block actually mutated it. gov is
        // `Arc<GovernanceState>` backed by std HashMaps (not imbl), so an
        // `Arc::make_mut` after a retained snapshot deep-clones the whole
        // GovernanceState; capturing it unconditionally in every one of the
        // k=2160 retained deltas blew memory up at deep Conway (OOM). Most
        // blocks don't touch governance, so `gov_before` and the post-block Arc
        // are pointer-equal → no snapshot, no cost. On reconstruction,
        // `apply_delta_to_state` leaves gov untouched for `None` deltas, so it
        // is carried forward from the most recent delta that DID change it (or
        // the anchor) — which is exactly the gov state at that point. Captures
        // DReps, vote delegations, proposals, votes and enacted roots so a fork
        // rollback restores them instead of the stale anchor governance (which
        // left DRep power at 0 → ParameterChanges never ratified → V3 cost
        // model frozen → script_data_hash divergence + deposits_proposal=0).
        if !std::sync::Arc::ptr_eq(&gov_before, &self.gov.governance) {
            delta.gov_snapshot = Some(self.gov.clone());
        }

        // Snapshot the per-pool block counter when this block changed it
        // (counted a non-overlay block and/or cleared it at an epoch boundary).
        // `Arc::clone` is O(1). On reconstruction, `apply_delta_to_state`
        // restores this ABSOLUTE value instead of relying on the fragile
        // `pool_block_increment` reconstruction, which silently under-counts
        // when a no-delta apply path (gap-bridge advance, LSM/chunk replay,
        // startup recovery) leaves a hole in the delta chain — the root cause
        // of the #763 reserves/reward drift. `None` (pointer unchanged →
        // overlay/Byron block that counted nothing) carries the map forward.
        if !std::sync::Arc::ptr_eq(&epoch_blocks_before, &self.consensus.epoch_blocks_by_pool) {
            delta.epoch_blocks_by_pool_snapshot =
                Some(std::sync::Arc::clone(&self.consensus.epoch_blocks_by_pool));
        }

        // #782: content-diffed snapshots for the fields that previously had NO
        // delta representation at all. Rare mutations (pointer-based stake
        // regs, MIR certs, genesis key delegation) so `None` on the
        // overwhelming majority of blocks.
        if self.certs.pointer_map != pointer_map_before {
            delta.pointer_map_snapshot = Some(self.certs.pointer_map.clone());
        }
        if self.certs.script_stake_credentials != script_stake_credentials_before {
            delta.script_stake_credentials_snapshot =
                Some(self.certs.script_stake_credentials.clone());
        }
        // total_stake_key_deposits is a plain u64 scalar — unconditional capture
        // is free, mirroring the imbl snapshots above.
        delta.total_stake_key_deposits_snapshot = Some(self.certs.total_stake_key_deposits);
        if self.certs.pending_mir_reserves != pending_mir_reserves_before
            || self.certs.pending_mir_treasury != pending_mir_treasury_before
            || self.certs.pending_mir_delta_reserves != pending_mir_delta_reserves_before
            || self.certs.pending_mir_delta_treasury != pending_mir_delta_treasury_before
        {
            delta.pending_mir_reserves_snapshot = Some(self.certs.pending_mir_reserves.clone());
            delta.pending_mir_treasury_snapshot = Some(self.certs.pending_mir_treasury.clone());
            delta.pending_mir_delta_reserves_snapshot = Some(self.certs.pending_mir_delta_reserves);
            delta.pending_mir_delta_treasury_snapshot = Some(self.certs.pending_mir_delta_treasury);
        }
        if self.genesis_delegates != genesis_delegates_before {
            delta.genesis_delegates_snapshot = Some(self.genesis_delegates.clone());
        }
        // #804: same content-diffed capture for the future-genesis-delegate
        // queue (mutated by `enqueue_genesis_key_delegations` in Step 8b and
        // drained by `adopt_matured_genesis_delegs` earlier in this
        // function) — rare bootstrap-era mutation, `None` on almost every
        // block.
        if self.future_gen_delegs != future_gen_delegs_before {
            delta.future_gen_delegs_snapshot = Some(self.future_gen_delegs.clone());
        }
        // #1084: same content-diffed capture for the Byron substate.
        if self.byron != byron_before {
            delta.byron_snapshot = Some(self.byron.clone());
        }
        // pending_pp_updates / future_pp_updates hold only currently-active
        // proposals (a handful of entries at most) — unconditional capture is
        // cheap and supersedes the coarse `pending_pp_updates_cleared` bool
        // in `EpochTransitionDelta` (see `apply_delta_to_state` step 7c).
        delta.pending_pp_updates_snapshot = Some(self.epochs.pending_pp_updates.clone());
        delta.future_pp_updates_snapshot = Some(self.epochs.future_pp_updates.clone());
        // rupd_addrs_rew: change-detect via Arc pointer identity (both `None`
        // compares equal; a None<->Some transition or a pointer change counts).
        let rupd_changed = match (&rupd_addrs_rew_before, &self.epochs.rupd_addrs_rew) {
            (None, None) => false,
            (Some(a), Some(b)) => !std::sync::Arc::ptr_eq(a, b),
            _ => true,
        };
        if rupd_changed {
            delta.rupd_addrs_rew_snapshot = Some(self.epochs.rupd_addrs_rew.clone());
        }

        // #1072: same treatment, plain equality — it is a bool.
        //
        // The frozen monetary terms are recorded TOGETHER with the flag, not on
        // their own change-detect. `EpochSubState::rupd_monetary` documents that
        // the two "move together"; snapshotting them independently is what would
        // make that false on rollback, and a rollback that restored one but not
        // the other is #985's shape (a field current in what a delta touches,
        // stale in what none does). Writing both here means the pair is atomic
        // by construction rather than by a coincidence of change-detection.
        if rupd_pulser_started_before != self.epochs.rupd_pulser_started {
            delta.rupd_pulser_started_snapshot = Some(self.epochs.rupd_pulser_started);
            delta.rupd_monetary_snapshot = Some(self.epochs.rupd_monetary);
        }
        // #1071: the wire mirror gets its OWN delta — it changes on different
        // blocks than the pair above (it is also touched by
        // `pulse_rupd_member_fold`'s likelihood/leader fill-in and its
        // `Pulsing -> Complete` promotion, neither of which flips
        // `rupd_pulser_started`) — so it cannot piggy-back on that change
        // detection without regressing to a stale arm across a rollback.
        if rupd_snapshot_before != self.epochs.rupd_snapshot {
            delta.rupd_snapshot_delta = Some(self.epochs.rupd_snapshot.clone());
        }
        // The pulser's position moves on its own blocks (every pulse), not
        // only where the wire mirror above changes.
        if rupd_pulses_before != self.epochs.rupd_pulses {
            delta.rupd_pulses_snapshot = Some(self.epochs.rupd_pulses);
        }

        // Extract the UTxO diff from the DiffSeq entry that apply_block just pushed.
        if let Some((_slot, _hash, utxo_diff)) = self.utxo.diff_seq.diffs.back() {
            delta.utxo_diff = utxo_diff.clone();
        }

        // Capture epoch transition delta if an epoch boundary was crossed.
        if self.epoch > pre_epoch {
            delta.epoch_transition = Some(crate::ledger_seq::EpochTransitionDelta {
                new_epoch: self.epoch,
                treasury: self.epochs.treasury,
                reserves: self.epochs.reserves,
                snapshots: self.epochs.snapshots.clone(),
                protocol_params: self.epochs.protocol_params.clone(),
                prev_protocol_params: self.epochs.prev_protocol_params.clone(),
                prev_d: self.epochs.prev_d.clone(),
                prev_protocol_version_major: self.epochs.prev_protocol_version_major,
                non_myopic: self.epochs.non_myopic.clone(),
                pending_pp_updates_cleared: self.epochs.pending_pp_updates.is_empty()
                    && self.epochs.future_pp_updates.is_empty(),
                epoch_nonce: self.consensus.epoch_nonce,
                previous_epoch_nonce: self.consensus.previous_epoch_nonce,
                last_epoch_block_nonce: self.consensus.last_epoch_block_nonce,
                extra_entropy: self.consensus.extra_entropy,
                reward_credits: std::collections::HashMap::new(),
                pools_retired: Vec::new(),
                future_params_promoted: Vec::new(),
                drep_activity_updates: self
                    .gov
                    .governance
                    .dreps
                    .iter()
                    .map(|(cred, drep)| (*cred, drep.active))
                    .collect(),
                last_ratified: self.gov.governance.last_ratified.clone(),
                last_expired: self.gov.governance.last_expired.clone(),
                last_ratify_delayed: self.gov.governance.last_ratify_delayed,
                new_constitution: self.gov.governance.constitution.clone(),
                no_confidence: Some(self.gov.governance.no_confidence),
                committee_threshold: Some(self.gov.governance.committee_threshold.clone()),
                proposals_enacted: self
                    .gov
                    .governance
                    .last_ratified
                    .iter()
                    .map(|(id, _)| id.clone())
                    .collect(),
                proposals_expired: self.gov.governance.last_expired.clone(),
                enacted_pparam_update: Some(self.gov.governance.enacted_pparam_update.clone()),
                enacted_hard_fork: Some(self.gov.governance.enacted_hard_fork.clone()),
                enacted_committee: Some(self.gov.governance.enacted_committee.clone()),
                enacted_constitution: Some(self.gov.governance.enacted_constitution.clone()),
                stake_distribution: self.certs.stake_distribution.clone(),
                delegation_changes: Vec::new(),
            });
        }

        // Build per-block scalar field delta from post-block state.
        //
        // Mirror Haskell `incrBlocks` (eras/shelley/impl/.../BlockBody/
        // Internal.hs:241): per-block pool attribution gated on
        // `!isOverlaySlot(firstSlotOfCurrentEpoch, d, blockSlot)`.
        // This must match the same gate in
        // `crates/dugite-ledger/src/eras/common.rs::compute_shelley_nonce`
        // so this delta agrees with the canonical attribution count.
        let pool_block_increment = if !block.header.issuer_vkey.is_empty() {
            let (d_num, d_den) = if self.epochs.protocol_params.protocol_version_major >= 7 {
                (0u64, 1u64)
            } else {
                (
                    self.epochs.protocol_params.d.numerator,
                    self.epochs.protocol_params.d.denominator.max(1),
                )
            };
            let first_slot_of_current_epoch = crate::eras::common::first_slot_of_shelley_epoch(
                self.epoch.0,
                self.shelley_transition_epoch,
                self.byron_epoch_length,
                self.epoch_length,
            );
            if !crate::eras::common::is_overlay_slot(
                first_slot_of_current_epoch,
                block.slot().0,
                d_num,
                d_den,
            ) {
                Some(dugite_primitives::hash::blake2b_224(
                    &block.header.issuer_vkey,
                ))
            } else {
                None
            }
        } else {
            None
        };

        // #782: `consensus.opcert_counters` is updated (at most one pool_id)
        // by `compute_shelley_nonce` for every Shelley+ block with an issuer,
        // unconditionally on overlay status (unlike `pool_block_increment`
        // above). Read back the post-block value for that single key rather
        // than content-diffing the whole (unbounded, never-cleared) map.
        let opcert_counter_update = if block.header.issuer_vkey.is_empty() {
            None
        } else {
            let pool_id = dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey);
            self.consensus
                .opcert_counters
                .get(&pool_id)
                .map(|seq| (pool_id, *seq))
        };

        delta.block_fields = BlockFieldsDelta {
            fees_collected: block
                .transactions
                .iter()
                .filter(|tx| tx.is_valid)
                .map(|tx| tx.body.fee)
                .fold(Lovelace(0), |acc, fee| {
                    Lovelace(acc.0.saturating_add(fee.0))
                }),
            pool_block_increment,
            epoch_block_count: self.consensus.epoch_block_count,
            evolving_nonce: self.consensus.evolving_nonce,
            candidate_nonce: self.consensus.candidate_nonce,
            lab_nonce: self.consensus.lab_nonce,
            epoch_fees: self.utxo.epoch_fees,
            pending_donations: self.utxo.pending_donations,
            era: self.era,
            pending_avvm_return: self.epochs.pending_avvm_return,
            era_start: if self.era_starts != era_starts_before {
                self.era_starts.last().copied()
            } else {
                None
            },
            ptr_stake_excluded: self.epochs.ptr_stake_excluded,
            opcert_counter_update,
        };

        Ok((delta, deferred_items))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::credential_to_hash;
    use dugite_primitives::address::{Address, ByronAddress, EnterpriseAddress};
    use dugite_primitives::block::{BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::network::NetworkId;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::{BlockNo, SlotNo};
    use dugite_primitives::transaction::Certificate;
    use dugite_primitives::transaction::{
        ExUnits, OutputDatum, Redeemer, RedeemerTag, ScriptRef, Transaction, TransactionInput,
        TransactionOutput,
    };
    use dugite_primitives::value::{Lovelace, Value};

    // ── Helpers ──────────────────────────────────────────────────────────────

    /// Build a minimal `Block` for the given era, slot, and block number.
    ///
    /// `prev_hash` is set to zero so the ledger tip check is skipped (the
    /// state starts at `Point::Origin` so the prev-hash validation is
    /// bypassed entirely for the first block applied).
    fn make_test_block(
        era: Era,
        slot: u64,
        block_no: u64,
        protocol_major: u64,
        body_size: u64,
        txs: Vec<Transaction>,
    ) -> Block {
        Block {
            header: BlockHeader {
                header_hash: Hash32::from_bytes({
                    let mut b = [0u8; 32];
                    b[..8].copy_from_slice(&block_no.to_be_bytes());
                    b
                }),
                prev_hash: Hash32::ZERO,
                issuer_vkey: vec![],
                vrf_vkey: vec![],
                vrf_result: VrfOutput {
                    output: vec![],
                    proof: vec![],
                },
                nonce_vrf_output: vec![],
                nonce_vrf_proof: vec![],
                header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
                prev_nonce: None,
                block_number: BlockNo(block_no),
                slot: SlotNo(slot),
                epoch_nonce: Hash32::ZERO,
                body_size,
                body_hash: Hash32::ZERO,
                operational_cert: OperationalCert {
                    hot_vkey: vec![],
                    sequence_number: 0,
                    kes_period: 0,
                    sigma: vec![],
                },
                protocol_version: ProtocolVersion {
                    major: protocol_major,
                    minor: 0,
                },
                kes_signature: vec![],
            },
            transactions: txs,
            era,
            raw_cbor: None,
            byron: None,
        }
    }

    /// Build a minimal Shelley+ `TransactionOutput` with an enterprise address
    /// and ADA-only value.  No datum, no script_ref.
    fn make_output(coin: u64) -> TransactionOutput {
        TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0xABu8; 28])),
            }),
            value: Value {
                coin: Lovelace(coin),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    /// Build a minimal valid-looking transaction in ApplyOnly style.
    ///
    /// `tx_id_byte` is used to uniquely distinguish the transaction hash so
    /// that sequential UTxO spending tests can reference specific outputs by
    /// their parent tx hash.
    fn make_simple_tx(
        tx_id_byte: u8,
        inputs: Vec<TransactionInput>,
        outputs: Vec<TransactionOutput>,
        fee: u64,
    ) -> Transaction {
        let hash = Hash32::from_bytes([tx_id_byte; 32]);
        let mut tx = Transaction::empty_with_hash(hash);
        tx.body.inputs = inputs;
        tx.body.outputs = outputs;
        tx.body.fee = Lovelace(fee);
        tx
    }

    /// Seed a UTxO entry in the ledger state.
    fn seed_utxo(state: &mut LedgerState, input: TransactionInput, output: TransactionOutput) {
        state.utxo.utxo_set.insert(input, output);
    }

    // ── Test 1: Byron-era block with one tx consuming a UTxO ─────────────────

    #[test]
    fn test_apply_byron_block() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        // Seed the UTxO that the Byron tx will spend.
        let genesis_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x01u8; 32]),
            index: 0,
        };
        let genesis_output = TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value {
                coin: Lovelace(10_000_000),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        };
        seed_utxo(&mut state, genesis_input.clone(), genesis_output);

        // Build a Byron tx that spends the genesis UTxO.
        // Fee > 0 satisfies the value-conservation check (no minimum fee check
        // when raw_cbor is None → tx_size_bytes = 0 → min_fee = min_fee_b).
        // We set fee to min_fee_b (155381) so conservation holds:
        // input 10_000_000 = output 9_844_619 + fee 155_381.
        let fee: u64 = state.epochs.protocol_params.min_fee_b;
        let output_value = 10_000_000u64 - fee;

        let _out_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x10u8; 32]),
            index: 0,
        };
        let out_output = TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![1u8; 32],
            }),
            value: Value {
                coin: Lovelace(output_value),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        };

        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x10u8; 32]));
        tx.body.inputs = vec![genesis_input.clone()];
        tx.body.outputs = vec![out_output];
        tx.body.fee = Lovelace(fee);

        // Byron slots: 208 epochs × 21600 slots/epoch = 4,492,800.
        // Slot 100 is firmly in the Byron era.
        let block = make_test_block(Era::Byron, 100, 1, 1, 0, vec![tx]);

        // ApplyOnly skips fee-policy validation while still applying UTxO changes.
        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Byron block should apply");

        // The genesis UTxO must have been consumed.
        assert!(
            state.utxo.utxo_set.lookup(&genesis_input).is_none(),
            "Spent Byron input must be removed"
        );
        // The new output at index 0 of the tx hash must exist.
        let new_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x10u8; 32]),
            index: 0,
        };
        assert!(
            state.utxo.utxo_set.lookup(&new_input).is_some(),
            "Byron output must be created"
        );
        // Tip was advanced.
        assert_ne!(state.tip, dugite_primitives::block::Tip::origin());
    }

    /// Issue #670: apply_block of a Conway+ block must update
    /// `consensus.opcert_counters` with the per-pool max
    /// `OperationalCert.sequence_number`. Mirrors
    /// `Haskell PraosState.ocertCounters`. Without this update the
    /// from-genesis ledger diverges from the ancillary import on the
    /// `opcert_counters` field of `ConsensusSubState` (verify-ledger-snapshot
    /// shows `L=0 R=467` on preview epoch-1308 snapshots).
    #[test]
    fn test_apply_block_tracks_opcert_counters() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x77u8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, input.clone(), make_output(5_000_000));

        let output = make_output(4_500_000);
        let tx = make_simple_tx(0x78, vec![input.clone()], vec![output], 500_000);
        let mut block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);
        // Issuer vkey + non-zero opcert sequence number
        block.header.issuer_vkey = vec![0xAA; 32];
        block.header.operational_cert.sequence_number = 42;

        let pool_id = dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Conway block must apply");

        assert_eq!(
            state.consensus.opcert_counters.get(&pool_id).copied(),
            Some(42),
            "apply_block must record OperationalCert.sequence_number in \
             consensus.opcert_counters via compute_shelley_nonce"
        );

        // Newer opcert seq → counter advances. Second block must chain
        // off block #1 — its `prev_hash` must equal block #1's
        // `header_hash`.
        let prev_hash = block.header.header_hash;
        let mut block2 = make_test_block(Era::Conway, 1_020, 2, 9, 0, vec![]);
        block2.header.prev_hash = prev_hash;
        block2.header.issuer_vkey = vec![0xAA; 32];
        block2.header.operational_cert.sequence_number = 99;
        state
            .apply_block(&block2, BlockValidationMode::ApplyOnly)
            .expect("Conway block must apply");
        assert_eq!(
            state.consensus.opcert_counters.get(&pool_id).copied(),
            Some(99)
        );
    }

    /// Issue #808: the `pool_block_increment` delta's first-slot-of-epoch
    /// computation must use the canonical `first_slot_of_shelley_epoch`
    /// helper (`byron_slots + (epoch - shelley_transition_epoch) *
    /// epoch_length`), not the old inline formula that omitted the
    /// `- shelley_transition_epoch` term. The old formula produced a
    /// first-slot value far in the future for any epoch shortly after the
    /// Byron->Shelley fork, which pins `is_overlay_slot`'s `saturating_sub`
    /// at 0 for the entire epoch — misclassifying real Praos (counted)
    /// slots as overlay (uncounted) whenever `0 < d < 1`.
    ///
    /// mainnet-shaped numbers: shelley_transition_epoch=208,
    /// byron_epoch_length=21600, epoch_length=432000, epoch=210, d=1/10.
    /// first_slot (correct) = 208*21600 + (210-208)*432000 = 5,356,800.
    /// first_slot (old, buggy) = 210*432000 + 208*21600 = 95,212,800.
    /// At block_slot = first_slot(correct) + 100_003 = 5,456,803: the
    /// correct formula gives `s=100_003` -> step(100_003)=10_001 ==
    /// step(100_004)=10_001 -> NOT overlay (Praos, counted). The old
    /// formula gives `s=0` (block_slot << old first_slot) ->
    /// step(0)=0 < step(1)=1 -> overlay (miscounted as NOT counted).
    #[test]
    fn test_pool_block_increment_uses_canonical_first_slot_formula() {
        let mut params = ProtocolParameters::mainnet_defaults();
        // pv < 7 so the live `d` parameter (not the forced Praos d=0) gates
        // overlay classification.
        params.protocol_version_major = 2;
        params.d = dugite_primitives::transaction::Rational {
            numerator: 1,
            denominator: 10,
        };
        let mut state = LedgerState::new(params);
        state.era = Era::Shelley;
        state.epoch = EpochNo(210);
        state.shelley_transition_epoch = 208;
        state.byron_epoch_length = 21_600;
        state.epoch_length = 432_000;

        let correct_first_slot = 208u64 * 21_600 + (210u64 - 208) * 432_000;
        assert_eq!(correct_first_slot, 5_356_800);
        let block_slot = correct_first_slot + 100_003;

        let mut block = make_test_block(Era::Shelley, block_slot, 1, 2, 0, vec![]);
        block.header.issuer_vkey = vec![0xCCu8; 32];

        let delta = state
            .apply_block_with_delta(&block, BlockValidationMode::ApplyOnly)
            .expect("Shelley block must apply");

        let expected_pool_id = dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey);
        assert_eq!(
            delta.block_fields.pool_block_increment,
            Some(expected_pool_id),
            "block at a real Praos (non-overlay) slot must be counted toward \
             the pool's BlocksMade using the canonical first-slot-of-epoch formula"
        );
    }

    // ── Test 2: Shelley+ block with one valid tx ──────────────────────────────

    #[test]
    fn test_apply_shelley_block() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x02u8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, input.clone(), make_output(5_000_000));

        let output = make_output(4_500_000);
        let tx = make_simple_tx(0x20, vec![input.clone()], vec![output], 500_000);

        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx.clone()]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Shelley+ block should apply");

        // Input was consumed.
        assert!(state.utxo.utxo_set.lookup(&input).is_none());
        // New output at index 0 exists.
        let new_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x20u8; 32]),
            index: 0,
        };
        assert!(state.utxo.utxo_set.lookup(&new_input).is_some());
        // Tip updated.
        assert_eq!(state.tip.block_number, BlockNo(1));
    }

    // ── Test 3: Empty block ───────────────────────────────────────────────────

    #[test]
    fn test_apply_empty_block() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        // Seed one UTxO — it must survive the empty block.
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x03u8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, input.clone(), make_output(1_000_000));

        let block = make_test_block(Era::Conway, 2_000, 1, 9, 0, vec![]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Empty block should apply");

        // UTxO untouched.
        assert!(state.utxo.utxo_set.lookup(&input).is_some());
        // Tip updated.
        assert_eq!(state.tip.point.slot().unwrap(), SlotNo(2_000));
    }

    // ── Test 4: invalid tx — collateral consumed, regular input untouched ────

    #[test]
    fn test_invalid_tx_collateral_consumed() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        // Regular input (must NOT be consumed).
        let regular_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x04u8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, regular_input.clone(), make_output(2_000_000));

        // Collateral input (MUST be consumed).
        let collateral_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x04u8; 32]),
            index: 1,
        };
        seed_utxo(&mut state, collateral_input.clone(), make_output(3_000_000));

        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x40u8; 32]));
        tx.body.inputs = vec![regular_input.clone()];
        tx.body.collateral = vec![collateral_input.clone()];
        tx.body.fee = Lovelace(0);
        tx.is_valid = false;

        let block = make_test_block(Era::Conway, 3_000, 1, 9, 0, vec![tx]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Block with invalid tx should apply");

        // Collateral was spent.
        assert!(
            state.utxo.utxo_set.lookup(&collateral_input).is_none(),
            "Collateral input must be consumed"
        );
        // Regular input survived.
        assert!(
            state.utxo.utxo_set.lookup(&regular_input).is_some(),
            "Regular input of invalid tx must not be consumed"
        );
    }

    // ── Test 5: Epoch transition detected ────────────────────────────────────

    #[test]
    fn test_epoch_transition_detected() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        // Zero out Byron transition so epoch_of_slot is just slot/epoch_length.
        state.shelley_transition_epoch = 0;
        state.byron_epoch_length = 0;
        assert_eq!(state.epoch, EpochNo(0));

        // First slot of epoch 1 triggers the transition.
        let slot = state.epoch_length; // 432000
        let block = make_test_block(Era::Conway, slot, 1, 9, 0, vec![]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Block should apply");

        assert_eq!(state.epoch, EpochNo(1));
    }

    // ── Test 6: Multi-epoch gap ───────────────────────────────────────────────

    #[test]
    fn test_multi_epoch_gap() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.shelley_transition_epoch = 0;
        state.byron_epoch_length = 0;
        assert_eq!(state.epoch, EpochNo(0));

        // Jump directly to epoch 3.
        let slot = state.epoch_length * 3; // first slot of epoch 3
        let block = make_test_block(Era::Conway, slot, 1, 9, 0, vec![]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Block should apply after multi-epoch gap");

        // All three epoch transitions (1, 2, 3) must have been processed.
        assert_eq!(state.epoch, EpochNo(3));
    }

    // ── Test 8: Per-tx ref-script size limit (Conway ValidateAll) ─────────────

    #[test]
    fn test_ref_script_size_per_tx_limit() {
        let mut params = ProtocolParameters::mainnet_defaults();
        // Must be Conway (protocol_version_major >= 9).
        params.protocol_version_major = 9;
        let mut state = LedgerState::new(params);

        // A UTxO whose script_ref exceeds the 200 KiB per-tx limit.
        let big_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x08u8; 32]),
            index: 0,
        };
        let big_output = TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0x08u8; 28])),
            }),
            value: Value {
                coin: Lovelace(5_000_000),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            // 205_000 bytes > 200 * 1024 (204_800) per-tx limit.
            script_ref: Some(ScriptRef::PlutusV2(vec![0u8; 205_000])),
            is_legacy: false,
            raw_cbor: None,
        };
        seed_utxo(&mut state, big_input.clone(), big_output);

        // A valid tx that spends the large-script UTxO.
        let tx = make_simple_tx(0x80, vec![big_input], vec![make_output(4_000_000)], 0);

        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);

        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(
            result.is_err(),
            "Per-tx ref-script size limit must be enforced in ValidateAll mode"
        );
        if let Err(LedgerError::BlockTxValidationFailed { errors, .. }) = result {
            assert!(
                errors.contains("TxRefScriptSizeTooLarge"),
                "Error must mention TxRefScriptSizeTooLarge, got: {errors}"
            );
        }
    }

    // ── Test 9: Per-block ref-script size limit ───────────────────────────────

    #[test]
    fn test_ref_script_size_per_block_limit() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let mut state = LedgerState::new(params);

        // Create multiple UTxOs each with a script_ref that individually fits
        // within the 200 KiB per-tx limit but together exceed the 1 MiB
        // per-block limit.  6 × 200 KiB = 1,200 KiB > 1,048,576 bytes.
        let script_bytes = vec![0u8; 200 * 1024];
        let mut txs = Vec::new();
        for i in 0u8..6 {
            let inp = TransactionInput {
                transaction_id: Hash32::from_bytes([0x09u8 + i; 32]),
                index: 0,
            };
            let out = TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::VerificationKey(Hash28::from_bytes([0x09u8 + i; 28])),
                }),
                value: Value {
                    coin: Lovelace(2_000_000),
                    multi_asset: Default::default(),
                },
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::PlutusV2(script_bytes.clone())),
                is_legacy: false,
                raw_cbor: None,
            };
            seed_utxo(&mut state, inp.clone(), out);

            let tx = make_simple_tx(0x90 + i, vec![inp], vec![make_output(1_000_000)], 0);
            txs.push(tx);
        }

        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, txs);

        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(
            result.is_err(),
            "Per-block ref-script size limit must be enforced"
        );
        if let Err(LedgerError::BlockTxValidationFailed { errors, .. }) = result {
            assert!(
                errors.contains("BodyRefScriptsSizeTooBig"),
                "Error must mention BodyRefScriptsSizeTooBig, got: {errors}"
            );
        }
    }

    /// A TxIn that is both a spending and a reference input is counted ONCE in
    /// the block total (`txNonDistinctRefScriptsSize` unions the two sets by
    /// TxIn). Six transactions each hold a 150 KiB script on one such TxIn:
    /// 900 KiB deduplicated (within 1 MiB), 1800 KiB if the overlap is counted
    /// twice. Driven through `apply_block` under `ValidateAll`; the block may
    /// still fail for unrelated reasons, but never with the block-level
    /// ref-script error.
    #[test]
    fn test_ref_script_size_per_block_overlapping_txin_counted_once() {
        for pv in [10u64, 11] {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv;
            let mut state = LedgerState::new(params);

            let script_bytes = vec![0u8; 150 * 1024];
            let mut txs = Vec::new();
            for i in 0u8..6 {
                let inp = TransactionInput {
                    transaction_id: Hash32::from_bytes([0x19u8 + i; 32]),
                    index: 0,
                };
                let out = TransactionOutput {
                    address: Address::Enterprise(EnterpriseAddress {
                        network: NetworkId::Mainnet,
                        payment: Credential::VerificationKey(Hash28::from_bytes([0x19u8 + i; 28])),
                    }),
                    value: Value {
                        coin: Lovelace(2_000_000),
                        multi_asset: Default::default(),
                    },
                    datum: OutputDatum::None,
                    script_ref: Some(ScriptRef::PlutusV2(script_bytes.clone())),
                    is_legacy: false,
                    raw_cbor: None,
                };
                seed_utxo(&mut state, inp.clone(), out);

                let mut tx =
                    make_simple_tx(0xA0 + i, vec![inp.clone()], vec![make_output(1_000_000)], 0);
                tx.body.reference_inputs = vec![inp];
                txs.push(tx);
            }

            let block = make_test_block(Era::Conway, 1_000, 1, pv, 0, txs);
            if let Err(LedgerError::BlockTxValidationFailed { errors, .. }) =
                state.apply_block(&block, BlockValidationMode::ValidateAll)
            {
                assert!(
                    !errors.contains("BodyRefScriptsSizeTooBig"),
                    "pv{pv}: six overlapped 150 KiB scripts are 900 KiB once-counted \
                     and must not trip the 1 MiB block limit, got: {errors}"
                );
            }
        }
    }

    // ── Test 10: Block ExUnits memory budget exceeded ─────────────────────────

    #[test]
    fn test_block_ex_units_memory_exceeded() {
        let mut params = ProtocolParameters::mainnet_defaults();
        // Lower the per-block limit to make it easy to exceed with two txs.
        params.max_block_ex_units.mem = 10;
        let mut state = LedgerState::new(params);

        // Two valid txs each consuming 6 memory units → total 12 > limit 10.
        let mut txs = Vec::new();
        for i in 0u8..2 {
            let inp = TransactionInput {
                transaction_id: Hash32::from_bytes([0x0Au8 + i; 32]),
                index: 0,
            };
            seed_utxo(&mut state, inp.clone(), make_output(2_000_000));

            let mut tx = make_simple_tx(0xA0 + i, vec![inp], vec![make_output(1_000_000)], 0);
            tx.witness_set.redeemers = vec![Redeemer {
                tag: RedeemerTag::Spend,
                index: 0,
                data: dugite_primitives::transaction::PlutusData::Integer(
                    num_bigint::BigInt::from(0i64),
                ),
                ex_units: ExUnits { mem: 6, steps: 1 },
            }];
            txs.push(tx);
        }

        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, txs);

        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(result.is_err(), "Exceeded memory budget must be rejected");
        if let Err(LedgerError::BlockTxValidationFailed { errors, .. }) = result {
            assert!(
                errors.contains("BlockExUnitsExceeded") && errors.contains("memory"),
                "Error must mention BlockExUnitsExceeded (memory), got: {errors}"
            );
        }
    }

    // ── Test 11: Block ExUnits steps budget exceeded ───────────────────────────

    #[test]
    fn test_block_ex_units_steps_exceeded() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.max_block_ex_units.steps = 10;
        let mut state = LedgerState::new(params);

        let mut txs = Vec::new();
        for i in 0u8..2 {
            let inp = TransactionInput {
                transaction_id: Hash32::from_bytes([0x0Bu8 + i; 32]),
                index: 0,
            };
            seed_utxo(&mut state, inp.clone(), make_output(2_000_000));

            let mut tx = make_simple_tx(0xB0 + i, vec![inp], vec![make_output(1_000_000)], 0);
            tx.witness_set.redeemers = vec![Redeemer {
                tag: RedeemerTag::Spend,
                index: 0,
                data: dugite_primitives::transaction::PlutusData::Integer(
                    num_bigint::BigInt::from(0i64),
                ),
                ex_units: ExUnits { mem: 1, steps: 6 },
            }];
            txs.push(tx);
        }

        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, txs);

        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(result.is_err(), "Exceeded steps budget must be rejected");
        if let Err(LedgerError::BlockTxValidationFailed { errors, .. }) = result {
            assert!(
                errors.contains("BlockExUnitsExceeded") && errors.contains("step"),
                "Error must mention BlockExUnitsExceeded (steps), got: {errors}"
            );
        }
    }

    // ── Test 12: Sequential UTxO — tx1 creates, tx2 spends in same block ─────

    #[test]
    fn test_multiple_txs_sequential_utxo() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        // Genesis UTxO consumed by tx1.
        let genesis_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x0Cu8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, genesis_input.clone(), make_output(5_000_000));

        // tx1: spends genesis_input, creates a new output.
        let tx1_hash = Hash32::from_bytes([0xC0u8; 32]);
        let mut tx1 = Transaction::empty_with_hash(tx1_hash);
        tx1.body.inputs = vec![genesis_input.clone()];
        tx1.body.outputs = vec![make_output(4_500_000)];
        tx1.body.fee = Lovelace(500_000);

        // tx2: spends tx1's output (index 0).
        let tx1_output_input = TransactionInput {
            transaction_id: tx1_hash,
            index: 0,
        };
        let tx2_hash = Hash32::from_bytes([0xC1u8; 32]);
        let mut tx2 = Transaction::empty_with_hash(tx2_hash);
        tx2.body.inputs = vec![tx1_output_input.clone()];
        tx2.body.outputs = vec![make_output(4_000_000)];
        tx2.body.fee = Lovelace(500_000);

        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx1, tx2]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Sequential within-block spending should succeed");

        // Genesis input consumed.
        assert!(state.utxo.utxo_set.lookup(&genesis_input).is_none());
        // tx1's intermediate output was consumed by tx2.
        assert!(state.utxo.utxo_set.lookup(&tx1_output_input).is_none());
        // tx2's output exists.
        let tx2_out = TransactionInput {
            transaction_id: tx2_hash,
            index: 0,
        };
        assert!(state.utxo.utxo_set.lookup(&tx2_out).is_some());
    }

    // ── Test 13: Conway pointer-stake exclusion ───────────────────────────────

    #[test]
    fn test_conway_pointer_stake_exclusion() {
        use dugite_primitives::credentials::Pointer;

        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        // Set era to Babbage so the Conway block triggers an era transition,
        // which is where the pointer-stake exclusion logic now lives
        // (on_era_transition in conway.rs).
        state.era = Era::Babbage;

        // Pre-seed ptr_stake entries that should be cleared on first Conway block.
        state.epochs.ptr_stake.insert(
            Pointer {
                slot: 1,
                tx_index: 0,
                cert_index: 0,
            },
            1_000_000,
        );
        state.epochs.ptr_stake.insert(
            Pointer {
                slot: 2,
                tx_index: 0,
                cert_index: 0,
            },
            2_000_000,
        );
        assert_eq!(state.epochs.ptr_stake.len(), 2);
        assert!(!state.epochs.ptr_stake_excluded);

        // Apply a Conway-era block — the era transition from Babbage to Conway
        // triggers on_era_transition which sets ptr_stake_excluded = true.
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Conway block should apply");

        // The one-time exclusion flag must be set after the era transition.
        assert!(
            state.epochs.ptr_stake_excluded,
            "ptr_stake_excluded must be true after first Conway block"
        );
    }

    // ── Test 14: ApplyOnly mode skips per-tx ref-script validation ────────────

    #[test]
    fn test_apply_only_mode_skips_validation() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let mut state = LedgerState::new(params);

        // Same setup as test 8 — a UTxO with a script_ref that exceeds the
        // 200 KiB per-tx limit.  In ValidateAll mode this returns Err; in
        // ApplyOnly mode the check is skipped.
        let big_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x0Eu8; 32]),
            index: 0,
        };
        let big_output = TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0x0Eu8; 28])),
            }),
            value: Value {
                coin: Lovelace(5_000_000),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: Some(ScriptRef::PlutusV2(vec![0u8; 205_000])),
            is_legacy: false,
            raw_cbor: None,
        };
        seed_utxo(&mut state, big_input.clone(), big_output);

        let tx = make_simple_tx(0xE0, vec![big_input], vec![make_output(4_000_000)], 0);
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);

        // ApplyOnly must skip the per-tx ref-script size check.
        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("ApplyOnly must succeed even with oversized ref-script");

        // Block was applied — tip advanced.
        assert_eq!(state.tip.block_number, BlockNo(1));
    }

    // ── Test 15: Certificate processing — StakeRegistration per tx ───────────

    #[test]
    fn test_certificate_processing_order() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        // Two credentials to register via StakeRegistration certs.
        let cred1 = Credential::VerificationKey(Hash28::from_bytes([0x0Fu8; 28]));
        let cred2 = Credential::VerificationKey(Hash28::from_bytes([0x1Fu8; 28]));
        let key1 = cred1.to_typed_hash32();
        let key2 = cred2.to_typed_hash32();

        // tx1 registers cred1; tx2 registers cred2.
        let mut tx1 = Transaction::empty_with_hash(Hash32::from_bytes([0xF0u8; 32]));
        tx1.body.certificates = vec![Certificate::StakeRegistration(cred1)];

        let mut tx2 = Transaction::empty_with_hash(Hash32::from_bytes([0xF1u8; 32]));
        tx2.body.certificates = vec![Certificate::StakeRegistration(cred2)];

        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx1, tx2]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("Block with stake-registration certs should apply");

        // Both credentials must now have a reward-account entry.
        let reward_accounts = &state.certs.reward_accounts;
        assert!(
            reward_accounts.contains_key(&key1),
            "cred1 must be registered in reward_accounts"
        );
        assert!(
            reward_accounts.contains_key(&key2),
            "cred2 must be registered in reward_accounts"
        );
    }

    // ── Test 15b: same-block DRep register→deregister (intra-block registry
    //    staleness regression, issue #13 / preview block 4456609) ────────────
    //
    // A `RegDRep` in tx[i] followed by an `UnregDRep` of the SAME credential in
    // tx[j] (j>i) of the SAME block must NOT be reported `DRepNotRegistered`.
    // Haskell's LEDGERS rule threads CertState sequentially (Shelley
    // `Ledgers.hs` `foldM`; Conway `GovCert.hs` `UnRegDRep` reads the mutated
    // `vsDReps`), so the registration is visible to the later tx. Before the
    // Step-8b-post registry refresh in `apply_block`, dugite validated tx[j]
    // against a stale pre-block DRep snapshot and logged a spurious Phase-1
    // divergence (`DRep unregistration rejected: ... is not registered`).
    //
    // The block is applied in `ValidateAll` (the only mode that builds the
    // per-block registry snapshot). We capture WARN-level tracing output and
    // assert the DRep-not-registered divergence is absent. Value is fully
    // conserved so the only difference between the buggy and fixed code is the
    // DRep check — verified to FAIL before the fix and PASS after.
    #[test]
    fn test_same_block_drep_register_then_deregister_no_spurious_divergence() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for BufWriter {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
            type Writer = BufWriter;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(BufWriter(Arc::clone(&buf)))
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = 9;
            let deposit = params.drep_deposit.0;
            let mut state = LedgerState::new(params);
            state.era = Era::Conway;

            let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0x7Du8; 28]));

            // Seed the UTxO tx1 spends.
            let in0 = TransactionInput {
                transaction_id: Hash32::from_bytes([0xC0u8; 32]),
                index: 0,
            };
            seed_utxo(&mut state, in0.clone(), make_output(2_000_000_000));

            // tx1: spend in0 (2 ADA·10³), register the DRep (500 ADA deposit),
            // output the change. Value is conserved: in = out + fee + deposit.
            let mut tx1 = make_simple_tx(
                0xD1,
                vec![in0],
                vec![make_output(2_000_000_000 - deposit - 1_000_000)],
                1_000_000,
            );
            tx1.body.certificates = vec![Certificate::RegDRep {
                credential: drep_cred.clone(),
                deposit: Lovelace(deposit),
                anchor: None,
            }];

            // tx2: spend tx1's change, deregister the SAME DRep (matching
            // refund), output. Value conserved: in + refund = out + fee.
            let tx1_out = TransactionInput {
                transaction_id: tx1.hash,
                index: 0,
            };
            let mut tx2 = make_simple_tx(
                0xD2,
                vec![tx1_out],
                vec![make_output(2_000_000_000 - 2_000_000)],
                1_000_000,
            );
            tx2.body.certificates = vec![Certificate::UnregDRep {
                credential: drep_cred.clone(),
                refund: Lovelace(deposit),
            }];

            let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx1, tx2]);
            // Best-effort apply — must not panic; divergence handling is
            // warn-and-continue, so a spurious rejection surfaces only in logs.
            let _ = state.apply_block(&block, BlockValidationMode::ValidateAll);

            // The DRep must end up correctly deregistered regardless.
            assert!(
                !state
                    .gov
                    .governance
                    .dreps
                    .contains_key(&drep_cred.to_typed_hash32()),
                "DRep must be deregistered after the same-block reg→unreg pair"
            );
        });

        let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            !logs.contains("DRepNotRegistered") && !logs.contains("is not registered"),
            "same-block RegDRep→UnregDRep must not produce a spurious DRep-not-registered \
             Phase-1 divergence; captured WARN logs:\n{logs}"
        );
    }

    // ── Test 16: ApplyOnly rejects Shelley+ hash mismatch ────────────────────
    //
    // After Sprint 1 Task 1, `ApplyOnly` only tolerates hash mismatch for Byron
    // blocks. Shelley+ blocks must still be rejected — the legacy decoder's Shelley-era
    // `OriginalHash` uses raw bytes so hash mismatch cannot legitimately occur
    // through the decode→store→decode cycle.
    #[test]
    fn test_apply_only_rejects_shelley_hash_mismatch() {
        let params = ProtocolParameters::mainnet_defaults();
        let mut state = LedgerState::new(params);
        state.era = Era::Conway;
        state.tip = dugite_primitives::block::Tip {
            point: Point::Specific(SlotNo(100), Hash32::from_bytes([0xAAu8; 32])),
            block_number: BlockNo(10),
        };

        // Conway-era block at tip+1 with a prev_hash that does NOT match tip
        // hash — must be rejected in ApplyOnly mode (bypass is Byron-only now).
        let mut shelley_block = make_test_block(Era::Conway, 101, 11, 9, 0, vec![]);
        // prev_hash = 0xBB... does not match tip hash = 0xAA...
        shelley_block.header.prev_hash = Hash32::from_bytes([0xBBu8; 32]);

        let result = state.apply_block(&shelley_block, BlockValidationMode::ApplyOnly);

        assert!(
            matches!(result, Err(LedgerError::BlockDoesNotConnect { .. })),
            "ApplyOnly must reject Shelley+ hash mismatch; bypass is Byron-only now. Got: {result:?}"
        );
        assert_eq!(state.tip.block_number, BlockNo(10));
    }

    // ── Test 17: ApplyOnly accepts Byron hash mismatch (re-encode bug) ──
    //
    // The `ApplyOnly` bypass is retained for Byron blocks: the legacy decoder's
    // `OriginalHash<32> for KeepRaw<'_, byron::BlockHead>` re-encodes the
    // decoded struct and can produce a hash different from the original wire
    // bytes. Chunk-file replay must tolerate this until the in-house upstream
    // fix lands (tracked separately).
    #[test]
    fn test_apply_only_byron_hash_mismatch_accepted() {
        let params = ProtocolParameters::mainnet_defaults();
        let mut state = LedgerState::new(params);
        state.era = Era::Byron;
        state.tip = dugite_primitives::block::Tip {
            point: Point::Specific(SlotNo(100), Hash32::from_bytes([0xAAu8; 32])),
            block_number: BlockNo(10),
        };

        // Byron-era block at tip+1 with a prev_hash that does NOT match tip
        // hash — must be accepted in ApplyOnly mode (legacy-decoder bypass retained).
        let mut byron_block = make_test_block(Era::Byron, 101, 11, 1, 0, vec![]);
        // prev_hash = 0xBB... does not match tip hash = 0xAA...
        byron_block.header.prev_hash = Hash32::from_bytes([0xBBu8; 32]);

        let result = state.apply_block(&byron_block, BlockValidationMode::ApplyOnly);

        assert!(
            result.is_ok(),
            "ApplyOnly + Byron era must retain the bypass until upstream fix. Got: {result:?}"
        );
        assert_eq!(state.tip.block_number, BlockNo(11));
    }

    // ── #795: duplicate tx hash within a block ────────────────────────────
    //
    // Haskell has no per-block tx-hash dedup: LEDGERS folds LEDGER over every
    // tx in the block, so a second byte-identical copy re-applies and fails
    // UTXO's `txins ⊆ dom utxo` with `BadInputsUTxO` (its inputs were already
    // spent by the first copy) — invalidating the whole block. In `ValidateAll`
    // (block-validity) mode dugite must mirror this and be block-fatal. In
    // `ApplyOnly` (historical replay of already-canonical chains) the duplicate
    // is still silently skipped for replay tolerance.

    #[test]
    fn test_shelley_duplicate_tx_hash_block_fatal_in_validate_all() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD0u8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, input.clone(), make_output(5_000_000));

        let sk = spender_key();
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        seed_utxo(&mut state, input.clone(), output_to_key(&sk, 5_000_000));
        let mut tx = make_simple_tx(0xD1, vec![input], vec![make_output(4_500_000)], 500_000);
        sign_tx(&mut tx, &sk);
        // Two byte-identical copies of the same, otherwise valid, transaction.
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx.clone(), tx]);

        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(
            matches!(result, Err(LedgerError::BlockTxValidationFailed { .. })),
            "ValidateAll must reject a block containing a duplicate tx hash \
             (Haskell rejects the second application with BadInputsUTxO). Got: {result:?}"
        );
        if let Err(LedgerError::BlockTxValidationFailed { errors, .. }) = result {
            assert!(
                errors.contains("BadInputsUTxO") && errors.contains("duplicate"),
                "expected a BadInputsUTxO/duplicate error, got: {errors}"
            );
        }
    }

    // ── Phase-1 failures on a peer block are block-fatal ──────────────────
    //
    // Haskell applies a block body through BBODY → LEDGERS → LEDGER; any
    // LEDGER predicate failure makes `applyBlockEither` return `Left`, so the
    // whole block is invalid. These tests go through `apply_block` itself.

    const SPENDER_SEED: [u8; 32] = [0x5Au8; 32];

    fn spender_key() -> dugite_crypto::keys::PaymentSigningKey {
        dugite_crypto::keys::PaymentSigningKey::from_bytes(&SPENDER_SEED).unwrap()
    }

    /// An output locked by `sk`'s verification key.
    fn output_to_key(sk: &dugite_crypto::keys::PaymentSigningKey, coin: u64) -> TransactionOutput {
        let mut out = make_output(coin);
        out.address = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(sk.verification_key().hash()),
        });
        out
    }

    fn sign_tx(tx: &mut Transaction, sk: &dugite_crypto::keys::PaymentSigningKey) {
        tx.witness_set
            .vkey_witnesses
            .push(dugite_primitives::transaction::VKeyWitness {
                vkey: sk.verification_key().to_bytes().to_vec(),
                signature: sk.sign(tx.hash.as_bytes()),
            });
    }

    fn conway_state() -> LedgerState {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        LedgerState::new(params)
    }

    #[test]
    fn test_validate_all_applies_a_valid_block() {
        let sk = spender_key();
        let mut state = conway_state();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x61u8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, input.clone(), output_to_key(&sk, 5_000_000));
        let mut tx = make_simple_tx(
            0x62,
            vec![input.clone()],
            vec![make_output(4_800_000)],
            200_000,
        );
        sign_tx(&mut tx, &sk);
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);

        state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect("a valid, witnessed tx must apply under ValidateAll");
        assert!(!state.utxo.utxo_set.contains(&input), "input must be spent");
        assert!(
            state.utxo.utxo_set.contains(&TransactionInput {
                transaction_id: Hash32::from_bytes([0x62u8; 32]),
                index: 0,
            }),
            "output must be created"
        );
        assert_eq!(state.tip.point.slot(), Some(SlotNo(1_000)));
    }

    /// The ImpSpec `LEDGER/test_5019` class: a Conway stake registration whose
    /// declared deposit differs from `ppKeyDeposit`. Haskell DELEG fails
    /// `IncorrectDepositDELEG`; the block is invalid. dugite used to log
    /// "Phase-1 validation divergence on confirmed block" and apply it.
    #[test]
    fn test_validate_all_rejects_block_with_phase1_invalid_tx() {
        let sk = spender_key();
        let mut state = conway_state();
        let key_deposit = state.epochs.protocol_params.key_deposit.0;
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x63u8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, input.clone(), output_to_key(&sk, 10_000_000));
        let declared = key_deposit + 1;
        let mut tx = make_simple_tx(
            0x64,
            vec![input.clone()],
            vec![make_output(10_000_000 - 200_000 - declared)],
            200_000,
        );
        let stake_cred = Credential::VerificationKey(sk.verification_key().hash());
        tx.body.certificates = vec![Certificate::ConwayStakeRegistration {
            credential: stake_cred.clone(),
            deposit: Lovelace(declared),
        }];
        sign_tx(&mut tx, &sk);
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);

        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
        match &result {
            Err(LedgerError::BlockTxValidationFailed { errors, .. }) => assert!(
                errors.contains(
                    &ValidationError::StakeRegistrationDepositMismatch {
                        declared,
                        expected: key_deposit,
                    }
                    .to_string()
                ),
                "rejection must name the deposit mismatch, got: {errors}"
            ),
            other => panic!("ValidateAll must reject the block, got: {other:?}"),
        }
        assert!(
            state.utxo.utxo_set.contains(&input),
            "rejected block must not spend its input"
        );
        assert!(
            !state
                .certs
                .stake_key_deposits
                .contains_key(&credential_to_hash(&stake_cred)),
            "rejected block must not register the stake credential"
        );
        assert_eq!(state.tip.point.slot(), None, "tip must not advance");

        // ApplyOnly (re-application of an already-validated block, Haskell
        // `ValidateNone`) still runs no predicates.
        let mut replay = conway_state();
        seed_utxo(&mut replay, input.clone(), output_to_key(&sk, 10_000_000));
        replay
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("ApplyOnly runs no validation predicates");
    }

    // ── A rejected block leaves no trace ──────────────────────────────────
    //
    // Haskell `applyBlockEither` returns `Left` and the ticked, partially
    // applied state is discarded. dugite applies a block in place, so the UTxO
    // set is undone by its journal inside `apply_block` and every other
    // sub-state by `restore_after_failed_apply` from the LedgerSeq.

    /// Everything a block can change, in a form two separately-built states
    /// can be compared in: the snapshot wire view (every map ordered, #1088)
    /// and the sorted UTxO set.
    type Fingerprint = (Vec<u8>, Vec<(TransactionInput, TransactionOutput)>);

    fn ledger_fingerprint(s: &LedgerState) -> Fingerprint {
        // The snapshot embeds the UTxO HashMap, whose iteration order shifts
        // after the undo journal removes and re-inserts entries. Serialise the
        // state without it and compare the UTxO set sorted instead.
        let snap =
            crate::state::snapshot_format::LedgerStateSnapshot::from(&s.clone_without_utxos());
        let mut utxo = s.utxo.utxo_set.iter();
        utxo.sort_by(|a, b| a.0.cmp(&b.0));
        (
            bincode::serialize(&snap).expect("snapshot serializes"),
            utxo,
        )
    }

    /// A valid signed spend that also registers a stake credential with the
    /// correct deposit, so it changes the UTxO set, the certificate state, the
    /// deposit pot and the fee pot.
    fn valid_spend_and_register(
        sk: &dugite_crypto::keys::PaymentSigningKey,
        input: TransactionInput,
        id: u8,
        key_deposit: u64,
    ) -> Transaction {
        let mut tx = make_simple_tx(
            id,
            vec![input],
            vec![make_output(10_000_000 - 200_000 - key_deposit)],
            200_000,
        );
        tx.body.certificates = vec![Certificate::ConwayStakeRegistration {
            credential: Credential::VerificationKey(sk.verification_key().hash()),
            deposit: Lovelace(key_deposit),
        }];
        sign_tx(&mut tx, sk);
        tx
    }

    /// A signed spend whose only fault is a stake registration declaring the
    /// wrong deposit (Haskell `IncorrectDepositDELEG`).
    fn bad_deposit_spend(
        sk: &dugite_crypto::keys::PaymentSigningKey,
        input: TransactionInput,
        id: u8,
        key_deposit: u64,
    ) -> Transaction {
        let other = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x5Bu8; 32]).unwrap();
        let declared = key_deposit + 1;
        let mut tx = make_simple_tx(
            id,
            vec![input],
            vec![make_output(10_000_000 - 200_000 - declared)],
            200_000,
        );
        tx.body.certificates = vec![Certificate::ConwayStakeRegistration {
            credential: Credential::VerificationKey(other.verification_key().hash()),
            deposit: Lovelace(declared),
        }];
        sign_tx(&mut tx, sk);
        sign_tx(&mut tx, &other);
        tx
    }

    fn txin(byte: u8) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([byte; 32]),
            index: 0,
        }
    }

    /// After a crash the on-disk UTxO store is ahead of the ledger snapshot
    /// loaded at startup: its WAL is replayed on open, so it already holds
    /// the blocks applied after the snapshot. Re-validating such a block
    /// against it fails on the inputs that block itself spent. Restoring the
    /// store to the "ledger" snapshot that pairs with the loaded ledger
    /// state makes the honest block apply again.
    #[test]
    fn test_crash_ahead_utxo_store_is_restored_before_validating_replay() {
        let sk = spender_key();
        let mut state = conway_state();
        state
            .utxo
            .utxo_set
            .attach_store(crate::utxo_store::UtxoStore::new_temp().unwrap());
        let input = txin(0x91);
        seed_utxo(&mut state, input.clone(), output_to_key(&sk, 10_000_000));

        // The ledger snapshot and its "ledger" UTxO snapshot, taken together.
        state.save_utxo_snapshot().unwrap();
        let snapshot_state = state.clone_without_utxos();

        let mut tx = make_simple_tx(
            0x92,
            vec![input.clone()],
            vec![make_output(9_800_000)],
            200_000,
        );
        sign_tx(&mut tx, &sk);
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);
        state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect("the honest block applies live");

        // Crash: the store keeps the block, the ledger comes back at the
        // snapshot.
        let store = state.utxo.utxo_set.detach_store().unwrap();
        let mut restarted = snapshot_state.clone_without_utxos();
        restarted.utxo.utxo_set.attach_store(store);
        let mut unrestored = restarted.clone_without_utxos();
        assert!(
            !restarted.utxo.utxo_set.contains(&input),
            "the store is ahead"
        );

        // What a validating replay sees without the restore. (Probed on a
        // copy that shares the store; `ValidateAll` leaves the store as it was
        // on a rejection.)
        {
            let store = restarted.utxo.utxo_set.detach_store().unwrap();
            unrestored.utxo.utxo_set.attach_store(store);
            match unrestored.apply_block(&block, BlockValidationMode::ValidateAll) {
                Err(e) => assert!(
                    e.to_string().contains("not found") || e.to_string().contains("InputNotFound"),
                    "expected a missing-input rejection, got: {e}"
                ),
                Ok(()) => panic!("an ahead store must reject the honest block"),
            }
            let store = unrestored.utxo.utxo_set.detach_store().unwrap();
            restarted.utxo.utxo_set.attach_store(store);
        }

        assert_eq!(
            restarted.restore_utxo_store_to_ledger_snapshot().unwrap(),
            crate::state::UtxoStoreRestore::Restored
        );
        assert!(restarted.utxo.utxo_set.contains(&input), "input is back");
        restarted
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect("after the restore the honest block re-applies under ValidateAll");
        assert!(!restarted.utxo.utxo_set.contains(&input));
    }

    /// A "ledger" UTxO snapshot from another tip is not restored over the
    /// store: the replay would then validate against a UTxO set that does not
    /// belong to the ledger state.
    #[test]
    fn test_utxo_store_restore_refuses_a_snapshot_from_another_tip() {
        let mut state = conway_state();
        state
            .utxo
            .utxo_set
            .attach_store(crate::utxo_store::UtxoStore::new_temp().unwrap());
        seed_utxo(&mut state, txin(0x93), make_output(1_000_000));
        let saved_at = Point::Specific(SlotNo(5), Hash32::from_bytes([0x92; 32]));
        state.tip.point = saved_at.clone();
        state.save_utxo_snapshot().unwrap();
        // Another block at the same slot (a fork): the snapshot named for
        // the slot is not this tip's.
        state.tip.point = Point::Specific(SlotNo(5), Hash32::from_bytes([0x94; 32]));
        seed_utxo(&mut state, txin(0x95), make_output(1_000_000));
        assert_eq!(
            state.restore_utxo_store_to_ledger_snapshot().unwrap(),
            crate::state::UtxoStoreRestore::Unpaired {
                label: Some(crate::state::utxo_snapshot_label(&saved_at))
            }
        );
        assert!(state.utxo.utxo_set.contains(&txin(0x95)), "store untouched");
        // No snapshot at the tip's slot at all.
        state.tip.point = Point::Specific(SlotNo(6), Hash32::from_bytes([0x94; 32]));
        assert_eq!(
            state.restore_utxo_store_to_ledger_snapshot().unwrap(),
            crate::state::UtxoStoreRestore::Unpaired { label: None }
        );
        assert!(state.utxo.utxo_set.contains(&txin(0x95)), "store untouched");
        assert_eq!(
            conway_state()
                .restore_utxo_store_to_ledger_snapshot()
                .unwrap(),
            crate::state::UtxoStoreRestore::NoStore
        );
    }

    fn tip_at(slot: u64, byte: u8) -> Point {
        Point::Specific(SlotNo(slot), Hash32::from_bytes([byte; 32]))
    }

    /// A state with an empty on-disk store attached: paired, since both are
    /// empty.
    fn lsm_state() -> LedgerState {
        let mut state = conway_state();
        state
            .utxo
            .utxo_set
            .attach_store(crate::utxo_store::UtxoStore::new_temp().unwrap());
        assert!(state.utxo.utxo_set.store_is_paired());
        state
    }

    /// Re-attach the store as a restart does: its contents are then unknown.
    fn reattach(state: &mut LedgerState) {
        let store = state.utxo.utxo_set.detach_store().unwrap();
        state.utxo.utxo_set.attach_store(store);
    }

    /// A store not known to be at the ledger tip is flushed, but no snapshot
    /// is labelled with the ledger tip: the next start would trust it.
    #[test]
    fn test_unpaired_store_is_never_labelled_with_the_ledger_tip() {
        let mut state = lsm_state();
        seed_utxo(&mut state, txin(0xa1), make_output(1_000_000));
        state.save_utxo_snapshot().unwrap();
        reattach(&mut state);
        assert!(!state.utxo.utxo_set.store_is_paired());
        state.tip.point = tip_at(5, 0xa2);
        state.save_utxo_snapshot().unwrap();
        let store = state.utxo.utxo_set.store().unwrap();
        assert_eq!(
            store
                .snapshot_label(&crate::state::utxo_store_snapshot_name(0))
                .unwrap(),
            "utxo tip=origin",
        );
        assert!(
            store
                .snapshot_label(&crate::state::utxo_store_snapshot_name(5))
                .is_err(),
            "the unpaired save must not label a snapshot with the ledger tip"
        );
    }

    /// Each save keeps its own snapshot, named by slot, so a ledger snapshot
    /// older than the newest still has its UTxO set; a save at the same tip
    /// replaces only its own.
    #[test]
    fn test_store_snapshots_are_kept_per_ledger_tip() {
        let mut state = lsm_state();
        let x = txin(0xa3);
        state.save_utxo_snapshot().unwrap();
        state.tip.point = tip_at(1, 0xa4);
        seed_utxo(&mut state, x.clone(), make_output(1_000_000));
        state.save_utxo_snapshot().unwrap();
        state.save_utxo_snapshot().unwrap();
        state.tip.point = tip_at(2, 0xa0);
        state.save_utxo_snapshot().unwrap();
        {
            let store = state.utxo.utxo_set.store().unwrap();
            assert_eq!(
                store.list_snapshots(),
                vec!["slot-0", "slot-1", "slot-2"],
                "one snapshot per ledger tip"
            );
            assert_eq!(
                store
                    .snapshot_label(&crate::state::utxo_store_snapshot_name(1))
                    .unwrap(),
                crate::state::utxo_snapshot_label(&tip_at(1, 0xa4))
            );
        }
        // A restart whose ledger snapshot is the oldest one.
        reattach(&mut state);
        state.tip.point = Point::Origin;
        assert_eq!(
            state.restore_utxo_store_to_ledger_snapshot().unwrap(),
            crate::state::UtxoStoreRestore::Restored
        );
        assert!(state.utxo.utxo_set.store_is_paired());
        assert!(
            !state.utxo.utxo_set.contains(&x),
            "the set at the older tip"
        );
    }

    /// A save at a slot that already has a snapshot, for another tip (a fork
    /// at that slot), replaces it whole: the snapshot then pairs only with
    /// the new tip.
    #[test]
    fn test_a_save_at_the_same_slot_replaces_the_snapshot() {
        let mut state = lsm_state();
        state.tip.point = tip_at(3, 0xc1);
        state.save_utxo_snapshot().unwrap();
        let at_c1 = state.clone_without_utxos();
        state.tip.point = tip_at(3, 0xc2);
        seed_utxo(&mut state, txin(0xc3), make_output(1_000_000));
        state.save_utxo_snapshot().unwrap();
        let store_dir = state.utxo.utxo_set.store().unwrap().path().to_path_buf();
        assert_eq!(
            crate::state::utxo_store_snapshot_tip(&store_dir, 3),
            Some((3, Hash32::from_bytes([0xc2; 32])))
        );
        assert!(
            !state.adopt_snapshot_with_utxo_store(at_c1).unwrap(),
            "the other tip at that slot has no store snapshot any more"
        );
        assert!(
            !store_dir
                .join("snapshots")
                .join(format!("slot-3{}", dugite_lsm::SNAPSHOT_STAGING_SUFFIX))
                .exists(),
            "no staging directory is left behind"
        );
    }

    /// Store snapshots saved under the fixed names of an earlier build are
    /// renamed to their tip's slot when labelled, and left alone otherwise.
    #[test]
    fn test_legacy_store_snapshots_are_renamed_by_their_label() {
        let mut state = lsm_state();
        let store = state.utxo.utxo_set.store_mut().unwrap();
        store
            .save_snapshot_labeled(
                crate::state::LEGACY_UTXO_SNAPSHOT_PREV,
                &crate::state::utxo_snapshot_label(&tip_at(4, 0xd1)),
            )
            .unwrap();
        store
            .save_snapshot_labeled(
                crate::state::LEGACY_UTXO_SNAPSHOT,
                &crate::state::utxo_snapshot_label(&tip_at(9, 0xd2)),
            )
            .unwrap();
        let dir = store.path().to_path_buf();
        assert!(!crate::state::utxo_store_has_labelled_snapshot(&dir));
        assert_eq!(
            crate::state::migrate_legacy_utxo_store_snapshots(&dir).unwrap(),
            2
        );
        assert_eq!(
            crate::state::utxo_store_pair_tips(&dir),
            vec![
                (9, Hash32::from_bytes([0xd2; 32])),
                (4, Hash32::from_bytes([0xd1; 32]))
            ]
        );
        assert_eq!(dugite_lsm::list_snapshots(&dir), vec!["slot-4", "slot-9"]);

        // Unlabelled (written before labels): kept as it is.
        let store = state.utxo.utxo_set.store_mut().unwrap();
        store
            .save_snapshot(crate::state::LEGACY_UTXO_SNAPSHOT)
            .unwrap();
        assert_eq!(
            crate::state::migrate_legacy_utxo_store_snapshots(&dir).unwrap(),
            0
        );
        assert!(dugite_lsm::list_snapshots(&dir).contains(&"ledger".to_string()));
    }

    /// Both legacy snapshots at one slot (two saves without a block between
    /// them, or a fork at the same slot): the newer one, `ledger`, wins.
    #[test]
    fn test_legacy_store_snapshots_at_one_slot_keep_the_newer() {
        let mut state = lsm_state();
        let store = state.utxo.utxo_set.store_mut().unwrap();
        store
            .save_snapshot_labeled(
                crate::state::LEGACY_UTXO_SNAPSHOT_PREV,
                &crate::state::utxo_snapshot_label(&tip_at(7, 0xe1)),
            )
            .unwrap();
        store
            .save_snapshot_labeled(
                crate::state::LEGACY_UTXO_SNAPSHOT,
                &crate::state::utxo_snapshot_label(&tip_at(7, 0xe2)),
            )
            .unwrap();
        let dir = store.path().to_path_buf();
        crate::state::migrate_legacy_utxo_store_snapshots(&dir).unwrap();
        assert_eq!(
            crate::state::utxo_store_pair_tips(&dir),
            vec![(7, Hash32::from_bytes([0xe2; 32]))]
        );
    }

    /// Restoring empties the store's address index; the restore rebuilds it.
    #[test]
    fn test_restore_rebuilds_the_address_index() {
        let mut state = lsm_state();
        let output = make_output(1_000_000);
        let address = output.address.clone();
        seed_utxo(&mut state, txin(0xa5), output);
        state.save_utxo_snapshot().unwrap();
        reattach(&mut state);
        state.utxo.utxo_set.rebuild_address_index();
        assert_eq!(state.utxo.utxo_set.utxos_at_address(&address).len(), 1);
        assert_eq!(
            state.restore_utxo_store_to_ledger_snapshot().unwrap(),
            crate::state::UtxoStoreRestore::Restored
        );
        assert_eq!(
            state.utxo.utxo_set.utxos_at_address(&address).len(),
            1,
            "the UTxO must be found by address after the restore"
        );
    }

    /// A ledger snapshot is adopted with the store snapshot saved at its tip,
    /// and not at all without one.
    #[test]
    fn test_adopt_snapshot_needs_the_store_snapshot_saved_with_it() {
        let mut state = lsm_state();
        let (x, y) = (txin(0xa6), txin(0xa7));
        seed_utxo(&mut state, x.clone(), make_output(1_000_000));
        state.save_utxo_snapshot().unwrap();
        let at_origin = state.clone_without_utxos();
        state.tip.point = tip_at(1, 0xa8);
        seed_utxo(&mut state, y.clone(), make_output(1_000_000));
        state.save_utxo_snapshot().unwrap();

        let mut unpaired = state.clone_without_utxos();
        unpaired.tip.point = tip_at(9, 0xa9);
        assert!(!state.adopt_snapshot_with_utxo_store(unpaired).unwrap());
        assert_eq!(state.tip.point, tip_at(1, 0xa8), "nothing changed");
        assert!(state.utxo.utxo_set.contains(&y));

        assert!(state.adopt_snapshot_with_utxo_store(at_origin).unwrap());
        assert_eq!(state.tip.point, Point::Origin);
        assert!(state.utxo.utxo_set.has_store());
        assert!(state.utxo.utxo_set.store_is_paired());
        assert!(state.utxo.utxo_set.contains(&x));
        assert!(!state.utxo.utxo_set.contains(&y));
    }

    /// Adopting a paired snapshot rebuilds the address index from the
    /// restored store: N2C address queries answer from it.
    #[test]
    fn test_adopt_rebuilds_the_address_index() {
        let mut state = lsm_state();
        let output = make_output(1_000_000);
        let address = output.address.clone();
        seed_utxo(&mut state, txin(0xb1), output);
        state.save_utxo_snapshot().unwrap();
        let at_origin = state.clone_without_utxos();
        state.tip.point = tip_at(1, 0xb2);
        state.utxo.utxo_set.remove(&txin(0xb1));
        state.save_utxo_snapshot().unwrap();
        assert!(state.utxo.utxo_set.utxos_at_address(&address).is_empty());

        assert!(state.adopt_snapshot_with_utxo_store(at_origin).unwrap());
        assert_eq!(
            state.utxo.utxo_set.utxos_at_address(&address).len(),
            1,
            "the UTxO must be found by address after the adopt"
        );
    }

    /// Attaching a store that already holds entries cannot tell where they
    /// came from: the store is unpaired, though its maintained count is 0
    /// until it is counted.
    #[test]
    fn test_attaching_a_store_with_entries_leaves_it_unpaired() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = crate::utxo_store::UtxoStore::open(dir.path()).unwrap();
            store.insert(txin(0xb3), make_output(1_000_000));
            store.flush().unwrap();
        }
        let store = crate::utxo_store::UtxoStore::open(dir.path()).unwrap();
        assert!(store.is_empty(), "the maintained count starts at 0");
        assert!(store.holds_entries());
        let mut state = conway_state();
        state.tip.point = tip_at(3, 0xb4);
        state.attach_utxo_store(store).expect("attach");
        assert!(!state.utxo.utxo_set.store_is_paired());

        // The same at the UtxoSet layer, with a store never counted.
        drop(state);
        let store = crate::utxo_store::UtxoStore::open(dir.path()).unwrap();
        assert!(store.is_empty() && store.holds_entries());
        let mut set = crate::utxo::UtxoSet::new();
        set.attach_store(store);
        assert!(!set.store_is_paired(), "UtxoSet::attach_store");

        let empty_dir = tempfile::tempdir().unwrap();
        let store = crate::utxo_store::UtxoStore::open(empty_dir.path()).unwrap();
        assert!(!store.holds_entries());
        let mut state = conway_state();
        state.attach_utxo_store(store).expect("attach");
        assert!(state.utxo.utxo_set.store_is_paired(), "an empty store is");
    }

    /// An inline UTxO set is drained into an EMPTY store, and the store then
    /// holds exactly that set (the positive control for the refusal below).
    #[test]
    fn test_inline_utxos_drain_into_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::utxo_store::UtxoStore::open(dir.path()).unwrap();
        let mut state = conway_state();
        state.tip.point = tip_at(7, 0xc1);
        state
            .utxo
            .utxo_set
            .insert(txin(0xc2), make_output(2_000_000));
        state
            .utxo
            .utxo_set
            .insert(txin(0xc3), make_output(3_000_000));
        state.attach_utxo_store(store).expect("empty store drains");
        assert_eq!(state.utxo.utxo_set.len(), 2);
        assert!(state.utxo.utxo_set.contains(&txin(0xc2)));
        assert!(state.utxo.utxo_set.contains(&txin(0xc3)));
        assert!(
            state.utxo.utxo_set.store_is_paired(),
            "an emptied-out store"
        );
    }

    /// After a clean drain, with no store snapshot at the tip, the restore
    /// leaves the store paired and untouched (`DrainedAtTip`); the answer is
    /// consumed, so a second restore finds the store unpaired. An empty store
    /// under an empty set is paired too but was not drained: it is `Unpaired`.
    #[test]
    fn test_restore_after_a_clean_drain_is_drained_at_tip() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::utxo_store::UtxoStore::open(dir.path()).unwrap();
        let mut state = conway_state();
        state.tip.point = tip_at(7, 0xd1);
        state
            .utxo
            .utxo_set
            .insert(txin(0xd2), make_output(2_000_000));
        state.attach_utxo_store(store).expect("drain");
        assert!(state.utxo.utxo_set.store_is_paired());
        assert_eq!(
            state.restore_utxo_store_to_ledger_snapshot().unwrap(),
            crate::state::UtxoStoreRestore::DrainedAtTip
        );
        assert!(state.utxo.utxo_set.store_is_paired(), "still paired");
        assert!(state.utxo.utxo_set.contains(&txin(0xd2)), "untouched");
        assert!(matches!(
            state.restore_utxo_store_to_ledger_snapshot().unwrap(),
            crate::state::UtxoStoreRestore::Unpaired { .. }
        ));
        assert!(!state.utxo.utxo_set.store_is_paired());

        // Empty store, empty set: paired by attach, but nothing was drained.
        let empty = tempfile::tempdir().unwrap();
        let store = crate::utxo_store::UtxoStore::open(empty.path()).unwrap();
        let mut state = conway_state();
        state.tip.point = tip_at(7, 0xd3);
        state.attach_utxo_store(store).expect("attach");
        assert!(state.utxo.utxo_set.store_is_paired());
        assert!(matches!(
            state.restore_utxo_store_to_ledger_snapshot().unwrap(),
            crate::state::UtxoStoreRestore::Unpaired { .. }
        ));
    }

    /// A store that already holds entries must NOT be drained over (#1285): the
    /// stale entry would survive as a phantom UTxO. The store is left as it
    /// was, and the refusal names the cause.
    #[test]
    fn test_inline_utxos_are_not_drained_over_a_populated_store() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = crate::utxo_store::UtxoStore::open(dir.path()).unwrap();
            store.insert(txin(0xc4), make_output(9_000_000)); // the stale entry
            store.flush().unwrap();
        }
        let store = crate::utxo_store::UtxoStore::open(dir.path()).unwrap();
        let mut state = conway_state();
        state.tip.point = tip_at(7, 0xc5);
        state
            .utxo
            .utxo_set
            .insert(txin(0xc6), make_output(1_000_000));
        let err = state
            .attach_utxo_store(store)
            .expect_err("a populated store must be refused");
        assert!(
            err.to_string().contains("already holds entries"),
            "unexpected refusal: {err}"
        );
        assert!(
            !state.utxo.utxo_set.has_store(),
            "a refused attach leaves no store attached"
        );
        let store = crate::utxo_store::UtxoStore::open(dir.path()).unwrap();
        assert!(
            !store.contains(&txin(0xc6)),
            "nothing of the snapshot's set was written into the stale store"
        );
    }

    /// The store snapshot labels name the tips a ledger snapshot can pair at.
    #[test]
    fn test_store_pair_tips_read_from_the_labels() {
        assert_eq!(
            crate::state::parse_utxo_snapshot_label("utxo tip=origin"),
            Some(None)
        );
        assert_eq!(crate::state::parse_utxo_snapshot_label("ledger"), None);
        let mut state = lsm_state();
        state.tip.point = tip_at(4, 0xb5);
        state.save_utxo_snapshot().unwrap();
        state.tip.point = tip_at(7, 0xb6);
        state.save_utxo_snapshot().unwrap();
        let store = state.utxo.utxo_set.store().unwrap();
        let want = vec![
            (7, Hash32::from_bytes([0xb6; 32])),
            (4, Hash32::from_bytes([0xb5; 32])),
        ];
        assert_eq!(store.pair_tips(), want);
        assert!(store.has_labelled_snapshot());
        assert_eq!(crate::state::utxo_store_pair_tips(store.path()), want);
    }

    /// The failing transaction is the block's SECOND: the first is valid and
    /// has already been applied when the second is rejected. The block is
    /// still invalid as a whole, and `apply_block` leaves the UTxO set exactly
    /// as it was — the first transaction's input unspent, its output absent.
    #[test]
    fn test_validate_all_rejects_block_whose_second_tx_is_invalid() {
        let sk = spender_key();
        let mut state = conway_state();
        let key_deposit = state.epochs.protocol_params.key_deposit.0;
        seed_utxo(&mut state, txin(0x71), output_to_key(&sk, 10_000_000));
        seed_utxo(&mut state, txin(0x72), output_to_key(&sk, 10_000_000));
        let utxo_before = ledger_fingerprint(&state).1;

        let tx_a = valid_spend_and_register(&sk, txin(0x71), 0x73, key_deposit);
        let tx_b = bad_deposit_spend(&sk, txin(0x72), 0x74, key_deposit);
        let tx_b_hash = tx_b.hash;
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx_a, tx_b]);

        match state.apply_block(&block, BlockValidationMode::ValidateAll) {
            Err(LedgerError::BlockTxValidationFailed {
                tx_hash, errors, ..
            }) => {
                assert_eq!(
                    tx_hash,
                    tx_b_hash.to_hex(),
                    "the SECOND tx is the one rejected"
                );
                assert!(
                    errors.contains(
                        &ValidationError::StakeRegistrationDepositMismatch {
                            declared: key_deposit + 1,
                            expected: key_deposit,
                        }
                        .to_string()
                    ),
                    "rejection must name the deposit mismatch, got: {errors}"
                );
            }
            other => panic!("ValidateAll must reject the block, got: {other:?}"),
        }
        assert_eq!(
            ledger_fingerprint(&state).1,
            utxo_before,
            "the rejected block's first tx must leave no UTxO change behind"
        );
        assert_eq!(state.tip.point.slot(), None, "tip must not advance");
    }

    /// Through the LedgerSeq, as the node does: after a valid block, a block
    /// whose second tx is invalid, and which is also the first block of a new
    /// epoch (so the epoch tick has run when the tx is rejected), is undone
    /// byte-for-byte — UTxO, certificates, governance, pots, epoch, nonces —
    /// and the ledger then accepts the honest block at the same position.
    #[test]
    fn test_restore_after_failed_apply_leaves_no_trace() {
        let sk = spender_key();
        let mut state = conway_state();
        let key_deposit = state.epochs.protocol_params.key_deposit.0;
        seed_utxo(&mut state, txin(0x81), output_to_key(&sk, 10_000_000));
        seed_utxo(&mut state, txin(0x82), output_to_key(&sk, 10_000_000));
        seed_utxo(&mut state, txin(0x83), output_to_key(&sk, 10_000_000));
        let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

        // Block 1 (epoch 0): one valid tx, pushed to the seq.
        let mut b1_tx = make_simple_tx(
            0x84,
            vec![txin(0x81)],
            vec![make_output(9_800_000)],
            200_000,
        );
        sign_tx(&mut b1_tx, &sk);
        let b1 = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![b1_tx]);
        let d1 = state
            .apply_block_with_delta(&b1, BlockValidationMode::ValidateAll)
            .expect("block 1 is valid");
        seq.push(d1);
        let before = ledger_fingerprint(&state);
        let epoch_before = state.epoch;

        // Block 2: first slot of the next epoch; tx_a valid, tx_b invalid.
        let next_epoch_slot = state.epoch_length + 10;
        let tx_a = valid_spend_and_register(&sk, txin(0x82), 0x85, key_deposit);
        let tx_b = bad_deposit_spend(&sk, txin(0x83), 0x86, key_deposit);
        let mut b2 = make_test_block(
            Era::Conway,
            next_epoch_slot,
            2,
            9,
            0,
            vec![tx_a.clone(), tx_b],
        );
        b2.header.prev_hash = b1.header.header_hash;

        let err = state
            .apply_block_with_delta(&b2, BlockValidationMode::ValidateAll)
            .expect_err("block 2 carries an invalid tx");
        assert!(
            matches!(err, LedgerError::BlockTxValidationFailed { .. }),
            "got: {err:?}"
        );
        // Precondition of the restore, and proof this test exercises it: the
        // epoch tick and tx_a's certificate DID change the in-place state.
        assert_ne!(
            state.epoch, epoch_before,
            "the epoch tick ran before the rejection"
        );
        assert_eq!(
            ledger_fingerprint(&state).1,
            before.1,
            "UTxO undone by the journal"
        );
        assert_ne!(
            ledger_fingerprint(&state).0,
            before.0,
            "without the restore the non-UTxO state still holds the partial block"
        );

        assert!(
            state.restore_after_failed_apply(&seq),
            "the seq tip is the ledger tip"
        );
        let after = ledger_fingerprint(&state);
        assert!(
            after.0 == before.0,
            "non-UTxO state must be byte-identical to before block 2"
        );
        assert_eq!(
            after.1, before.1,
            "UTxO set must be identical to before block 2"
        );
        assert_eq!(state.epoch, epoch_before);

        // The honest block at the same position — tx_a alone — applies.
        let mut honest = make_test_block(Era::Conway, next_epoch_slot, 2, 9, 0, vec![tx_a]);
        honest.header.prev_hash = b1.header.header_hash;
        state
            .apply_block_with_delta(&honest, BlockValidationMode::ValidateAll)
            .expect("the honest successor applies on the restored state");
        assert!(state.utxo.utxo_set.contains(&TransactionInput {
            transaction_id: Hash32::from_bytes([0x85u8; 32]),
            index: 0,
        }));
    }

    /// Apply `first` (pushed to a fresh seq built from `state`), then `bad`,
    /// which must be rejected; return the seq for the restore and the
    /// state's fingerprint from before `bad`.
    fn reject_after(
        state: &mut LedgerState,
        first: &Block,
        bad: &mut Block,
    ) -> (crate::ledger_seq::LedgerSeq, Fingerprint) {
        let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);
        let d1 = state
            .apply_block_with_delta(first, BlockValidationMode::ApplyOnly)
            .expect("the first block applies");
        seq.push(d1);
        let before = ledger_fingerprint(state);
        bad.header.prev_hash = first.header.header_hash;
        state
            .apply_block_with_delta(bad, BlockValidationMode::ValidateAll)
            .expect_err("the second block is invalid");
        (seq, before)
    }

    /// A rejected first block of a new era: the era transition ran before the
    /// rejection and set `pending_era_transition`; the restore clears it.
    #[test]
    fn test_restore_after_a_rejected_era_boundary_block() {
        let mut state = conway_state();
        let first = make_test_block(Era::Babbage, 100, 1, 9, 0, vec![]);
        let missing = make_simple_tx(
            0xA1,
            vec![txin(0xA0)],
            vec![make_output(1_000_000)],
            200_000,
        );
        let mut bad = make_test_block(Era::Conway, state.epoch_length + 10, 2, 9, 0, vec![missing]);
        let (seq, before) = reject_after(&mut state, &first, &mut bad);
        assert!(
            state.pending_era_transition.is_some(),
            "precondition: the era transition ran before the rejection"
        );
        assert_eq!(
            state.era_starts.len(),
            1,
            "precondition: the rejected block recorded an era start"
        );
        assert!(state.restore_after_failed_apply(&seq));
        assert_eq!(state.pending_era_transition, None);
        assert!(
            state.era_starts.is_empty(),
            "the restore takes the rejected block's era start back out (#1323)"
        );
        assert_eq!(state.era, Era::Babbage);
        assert!(ledger_fingerprint(&state) == before, "no other trace");
    }

    /// A rollback across an era boundary undoes the era's recorded start with
    /// the era (#1323): the next fork may enact the same era at another epoch.
    #[test]
    fn test_rollback_via_seq_across_an_era_boundary_prunes_the_era_start() {
        let mut state = conway_state();
        let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);
        let first = make_test_block(Era::Babbage, 100, 1, 9, 0, vec![]);
        let d1 = state
            .apply_block_with_delta(&first, BlockValidationMode::ApplyOnly)
            .expect("first block applies");
        seq.push(d1);
        assert!(state.era_starts.is_empty(), "the chain began in Babbage");
        let mut fork = make_test_block(Era::Conway, state.epoch_length + 10, 2, 9, 0, vec![]);
        fork.header.prev_hash = first.header.header_hash;
        state.set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
        let d2 = state
            .apply_block_with_delta(&fork, BlockValidationMode::ApplyOnly)
            .expect("the due fork applies");
        seq.push(d2);
        assert_eq!(state.era, Era::Conway);
        assert_eq!(state.era_starts, vec![(Era::Conway, EpochNo(1))]);

        // A third block, so that the fork block is a rollback target with a
        // block after it (the crossing is IN the window, after the anchor).
        let mut third = make_test_block(Era::Conway, state.epoch_length + 20, 3, 9, 0, vec![]);
        third.header.prev_hash = fork.header.header_hash;
        let d3 = state
            .apply_block_with_delta(&third, BlockValidationMode::ApplyOnly)
            .expect("the third block applies");
        seq.push(d3);

        // Rollback to a point AFTER the in-window crossing: the era start must
        // survive. The state is rebuilt from the anchor plus deltas, and the
        // anchor predates the crossing (#1323).
        let after = Point::Specific(fork.slot(), fork.header.header_hash);
        state
            .rollback_via_seq(&mut seq, &after)
            .expect("rolls back to the fork block");
        assert_eq!(state.era, Era::Conway);
        assert_eq!(
            state.era_starts,
            vec![(Era::Conway, EpochNo(1))],
            "a rollback to a point after the crossing keeps the era start"
        );

        // Rollback to a point BEFORE the crossing takes it out.
        let target = Point::Specific(first.slot(), first.header.header_hash);
        state
            .rollback_via_seq(&mut seq, &target)
            .expect("rolls back to the first block");
        assert_eq!(state.era, Era::Babbage);
        assert!(
            state.era_starts.is_empty(),
            "the rolled-back era's start is gone with it"
        );
    }

    /// A rejected block AFTER an in-window era crossing: the restore rebuilds
    /// the pre-block state from the seq and must keep the crossing's start.
    #[test]
    fn test_restore_after_a_rejection_keeps_an_in_window_era_start() {
        let mut state = conway_state();
        let first = make_test_block(Era::Babbage, 100, 1, 9, 0, vec![]);
        let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);
        let d1 = state
            .apply_block_with_delta(&first, BlockValidationMode::ApplyOnly)
            .expect("first block applies");
        seq.push(d1);
        let mut fork = make_test_block(Era::Conway, state.epoch_length + 10, 2, 9, 0, vec![]);
        fork.header.prev_hash = first.header.header_hash;
        state.set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
        let d2 = state
            .apply_block_with_delta(&fork, BlockValidationMode::ApplyOnly)
            .expect("the due fork applies");
        seq.push(d2);
        assert_eq!(state.era_starts, vec![(Era::Conway, EpochNo(1))]);

        let missing = make_simple_tx(
            0xB1,
            vec![txin(0xB0)],
            vec![make_output(1_000_000)],
            200_000,
        );
        let mut bad = make_test_block(Era::Conway, state.epoch_length + 20, 3, 9, 0, vec![missing]);
        bad.header.prev_hash = fork.header.header_hash;
        state
            .apply_block_with_delta(&bad, BlockValidationMode::ValidateAll)
            .expect_err("the third block is invalid");
        assert!(state.restore_after_failed_apply(&seq));
        assert_eq!(
            state.era_starts,
            vec![(Era::Conway, EpochNo(1))],
            "the restore keeps a crossing recorded after the anchor"
        );
    }

    /// A rejected block whose first tx donated to the treasury: the donation
    /// was added to `pending_donations` before the second tx failed; the
    /// restore takes it back out.
    #[test]
    fn test_restore_after_a_rejected_block_with_a_donation() {
        let sk = spender_key();
        let mut state = conway_state();
        seed_utxo(&mut state, txin(0xA2), output_to_key(&sk, 10_000_000));
        let first = make_test_block(Era::Conway, 100, 1, 9, 0, vec![]);
        let mut donate = make_simple_tx(
            0xA3,
            vec![txin(0xA2)],
            vec![make_output(10_000_000 - 200_000 - 1_000_000)],
            200_000,
        );
        donate.body.donation = Some(Lovelace(1_000_000));
        sign_tx(&mut donate, &sk);
        let missing = make_simple_tx(
            0xA5,
            vec![txin(0xA4)],
            vec![make_output(1_000_000)],
            200_000,
        );
        let mut bad = make_test_block(Era::Conway, 200, 2, 9, 0, vec![donate, missing]);
        let (seq, before) = reject_after(&mut state, &first, &mut bad);
        assert_eq!(
            state.utxo.pending_donations,
            Lovelace(1_000_000),
            "precondition: the donation was applied before the rejection"
        );
        assert!(state.restore_after_failed_apply(&seq));
        assert_eq!(state.utxo.pending_donations, Lovelace(0));
        assert!(ledger_fingerprint(&state) == before, "no other trace");
    }

    /// A rejected Byron block: the delegation tick activated a scheduled
    /// certificate before the block's transaction failed; the restore puts
    /// the Byron state back.
    #[test]
    fn test_restore_after_a_rejected_byron_block() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.era = Era::Byron;
        state.byron_epoch_length = 21_600;
        state
            .byron
            .delegation
            .scheduled
            .push(crate::eras::byron::ScheduledDelegation {
                slot: 150,
                delegator: dugite_primitives::hash::Hash28::from_bytes([0xD1; 28]),
                delegate: dugite_primitives::hash::Hash28::from_bytes([0xD2; 28]),
            });
        let byron_before = state.byron.clone();
        let first = make_test_block(Era::Byron, 100, 1, 1, 0, vec![]);
        let mut missing = Transaction::empty_with_hash(Hash32::from_bytes([0xA7; 32]));
        missing.era = Era::Byron;
        missing.body.inputs = vec![txin(0xA6)];
        let mut bad = make_test_block(Era::Byron, 200, 2, 1, 0, vec![missing]);
        let (seq, before) = reject_after(&mut state, &first, &mut bad);
        assert_ne!(
            state.byron, byron_before,
            "precondition: the delegation tick ran before the rejection"
        );
        assert!(state.restore_after_failed_apply(&seq));
        assert_eq!(state.byron, byron_before);
        assert!(ledger_fingerprint(&state) == before, "no other trace");
    }

    /// The restore refuses, changing nothing, when the seq's tip is not the
    /// ledger's tip: the seq cannot describe the pre-block state.
    #[test]
    fn test_restore_after_failed_apply_refuses_a_seq_behind_the_ledger() {
        let sk = spender_key();
        let mut state = conway_state();
        seed_utxo(&mut state, txin(0x91), output_to_key(&sk, 10_000_000));
        let seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);
        let mut tx = make_simple_tx(
            0x92,
            vec![txin(0x91)],
            vec![make_output(9_800_000)],
            200_000,
        );
        sign_tx(&mut tx, &sk);
        let b1 = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);
        // Applied but NOT pushed: the seq is one block behind.
        state
            .apply_block_with_delta(&b1, BlockValidationMode::ValidateAll)
            .expect("valid");
        let before = ledger_fingerprint(&state);
        assert!(!state.restore_after_failed_apply(&seq));
        assert!(
            ledger_fingerprint(&state) == before,
            "a refused restore changes nothing"
        );
    }

    /// Block apply: Haskell's `validateOutputTooBigUTxO` measures the serialised
    /// value of every output, ADA-only ones included. With `maxValSize` lowered
    /// to 1 byte a 5-byte ADA-only output rejects the block; with the default
    /// 5000 the same block applies.
    #[test]
    fn test_validate_all_rejects_ada_only_output_over_max_val_size() {
        let sk = spender_key();
        let build = |max_val_size: u64| {
            let mut state = conway_state();
            state.epochs.protocol_params.max_val_size = max_val_size;
            seed_utxo(&mut state, txin(0x74), output_to_key(&sk, 10_000_000));
            let mut tx = make_simple_tx(
                0x75,
                vec![txin(0x74)],
                vec![make_output(9_800_000)],
                200_000,
            );
            sign_tx(&mut tx, &sk);
            let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);
            (state, block)
        };

        let (mut state, block) = build(1);
        let err = state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect_err("an ADA-only output over maxValSize must reject the block");
        assert!(
            err.to_string().to_lowercase().contains("value"),
            "the rejection names the output value size: {err}"
        );

        let (mut state, block) = build(5000);
        state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect("the same block under the default maxValSize applies");
    }

    /// Block apply: a valid transaction with NO Plutus content that names a
    /// collateral input absent from the UTxO is `BadInputsUTxO` in Haskell
    /// (`spendInputs ∪ collInputs ∪ refInputs ⊆ dom utxo`, unconditional), so the
    /// block is rejected. With the collateral input present it applies.
    #[test]
    fn test_validate_all_rejects_non_plutus_tx_with_missing_collateral() {
        let sk = spender_key();
        let build = |seed_collateral: bool| {
            let mut state = conway_state();
            seed_utxo(&mut state, txin(0x71), output_to_key(&sk, 10_000_000));
            let col = txin(0x72);
            if seed_collateral {
                seed_utxo(&mut state, col.clone(), output_to_key(&sk, 5_000_000));
            }
            let mut tx = make_simple_tx(
                0x73,
                vec![txin(0x71)],
                vec![make_output(9_800_000)],
                200_000,
            );
            tx.body.collateral = vec![col];
            sign_tx(&mut tx, &sk);
            let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);
            (state, block)
        };

        let (mut state, block) = build(false);
        let err = state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect_err("a missing collateral input must reject the block");
        assert!(
            err.to_string().contains("BadInputsUTxO")
                && err.to_string().contains(&txin(0x72).to_string()),
            "the rejection names the collateral input: {err}"
        );

        let (mut state, block) = build(true);
        state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect("the same tx with the collateral input present applies");
    }

    /// Block apply: every missing input of `spend ∪ collateral ∪ reference` is
    /// ONE `BadInputsUTxO` carrying the whole set (Haskell
    /// `validateBadInputsUTxO utxo allInputs`), and the block is rejected
    /// exactly as it was when each missing input was its own failure. An input
    /// that is both spent and named as collateral is listed once.
    #[test]
    fn test_validate_all_reports_every_missing_input_as_one_bad_inputs_set() {
        let sk = spender_key();
        let mut state = conway_state();
        seed_utxo(&mut state, txin(0x71), output_to_key(&sk, 10_000_000));
        // spend: 0x71 (present), 0x92 and 0x81 (absent); collateral: 0x92 again
        // (also spent) and 0x85 (absent); reference: 0x83 (absent).
        let mut tx = make_simple_tx(
            0x73,
            vec![txin(0x92), txin(0x71), txin(0x81)],
            vec![make_output(9_800_000)],
            200_000,
        );
        tx.body.collateral = vec![txin(0x92), txin(0x85)];
        tx.body.reference_inputs = vec![txin(0x83)];
        sign_tx(&mut tx, &sk);
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx]);

        let err = state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect_err("missing inputs must reject the block");
        let msg = err.to_string();
        assert_eq!(
            msg.matches("BadInputsUTxO").count(),
            1,
            "exactly one BadInputsUTxO, got: {msg}"
        );
        let listed: Vec<usize> = [0x81u8, 0x83, 0x85, 0x92]
            .iter()
            .map(|b| {
                msg.find(&txin(*b).to_string())
                    .unwrap_or_else(|| panic!("{b:#x} missing: {msg}"))
            })
            .collect();
        assert!(
            listed.windows(2).all(|w| w[0] < w[1]),
            "inputs listed in Set TxIn order, each once: {msg}"
        );
        assert_eq!(
            msg.matches(&txin(0x92).to_string()).count(),
            1,
            "spent+collateral input listed once: {msg}"
        );
    }

    /// GOVCERT's `isPotentialFutureMember` reads the proposals threaded
    /// through LEDGERS, so a hot-key authorisation for a member named by an
    /// UpdateCommittee proposed EARLIER IN THE SAME BLOCK is valid.
    #[test]
    fn test_validate_all_same_block_update_committee_then_hot_auth() {
        let sk = spender_key();
        let mut params = ProtocolParameters::mainnet_defaults();
        // UpdateCommittee is not allowed during the PV9 bootstrap phase.
        params.protocol_version_major = 10;
        let gov_deposit = params.gov_action_deposit.0;
        let mut state = LedgerState::new(params);
        let stake_cred = Credential::VerificationKey(sk.verification_key().hash());
        state
            .certs
            .reward_accounts
            .insert(credential_to_hash(&stake_cred), Lovelace(0));
        let return_addr = Address::Reward(dugite_primitives::address::RewardAddress {
            network: NetworkId::Mainnet,
            stake: stake_cred.clone(),
        })
        .to_bytes();

        let in1 = TransactionInput {
            transaction_id: Hash32::from_bytes([0x71u8; 32]),
            index: 0,
        };
        let in2 = TransactionInput {
            transaction_id: Hash32::from_bytes([0x72u8; 32]),
            index: 0,
        };
        seed_utxo(
            &mut state,
            in1.clone(),
            output_to_key(&sk, gov_deposit + 10_000_000),
        );
        seed_utxo(&mut state, in2.clone(), output_to_key(&sk, 5_000_000));

        // The new member's cold key: the hot-auth tx needs its witness.
        let cold_sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x7Cu8; 32]).unwrap();
        let cold_cred = Credential::VerificationKey(cold_sk.verification_key().hash());

        let mut tx1 = make_simple_tx(
            0x73,
            vec![in1],
            vec![make_output(10_000_000 - 200_000)],
            200_000,
        );
        tx1.body.proposal_procedures = vec![dugite_primitives::transaction::ProposalProcedure {
            deposit: Lovelace(gov_deposit),
            return_addr,
            gov_action: dugite_primitives::transaction::GovAction::UpdateCommittee {
                prev_action_id: None,
                members_to_remove: vec![],
                members_to_add: [(cold_cred.clone(), 50u64)].into_iter().collect(),
                threshold: dugite_primitives::transaction::Rational {
                    numerator: 2,
                    denominator: 3,
                },
            },
            anchor: dugite_primitives::transaction::Anchor {
                url: "https://example.com".to_string(),
                data_hash: Hash32::ZERO,
            },
        }];
        sign_tx(&mut tx1, &sk);

        let mut tx2 = make_simple_tx(
            0x74,
            vec![in2],
            vec![make_output(5_000_000 - 200_000)],
            200_000,
        );
        tx2.body.certificates = vec![Certificate::CommitteeHotAuth {
            cold_credential: cold_cred.clone(),
            hot_credential: Credential::VerificationKey(Hash28::from_bytes([0x7Du8; 28])),
        }];
        sign_tx(&mut tx2, &sk);
        sign_tx(&mut tx2, &cold_sk);

        // tx2 alone (the proposal not yet made) is rejected: the member is unknown.
        let mut alone = state.clone();
        let only_tx2 = make_test_block(Era::Conway, 1_000, 1, 10, 0, vec![tx2.clone()]);
        assert!(matches!(
            alone.apply_block(&only_tx2, BlockValidationMode::ValidateAll),
            Err(LedgerError::BlockTxValidationFailed { ref errors, .. })
                if errors.contains("not a current CC member")
        ));

        let block = make_test_block(Era::Conway, 1_000, 1, 10, 0, vec![tx1, tx2]);
        state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .expect("a member proposed earlier in the block may authorise a hot key");
    }

    /// Which collection errors refuse a block, by era. Babbage and Conway refuse
    /// every one; Alonzo refuses all but `BadTranslation`
    /// (`Alonzo/Rules/Utxos.hs` L168-187, cardano-ledger 95b369053fd3), and the
    /// only member of that set the validator raises is `NoCostModel`.
    #[test]
    fn test_collect_errors_refuse_a_block_by_era() {
        let tx = make_simple_tx(0x69, vec![], vec![], 0);
        let no_cost_model = || ValidationError::Phase2NoCostModel { languages: vec![1] };
        let translation = || {
            ValidationError::Phase2CollectError(
                "time translation past horizon: slot=728 horizon=400".to_string(),
            )
        };
        for (era, pv, fatal_translation) in [
            (Era::Alonzo, 6, false),
            (Era::Babbage, 8, true),
            (Era::Conway, 10, true),
        ] {
            let block = make_test_block(era, 1_000, 1, pv, 0, vec![]);
            assert!(
                matches!(
                    reject_or_tolerate_confirmed_tx_errors(&block, &tx, vec![no_cost_model()]),
                    Err(LedgerError::Phase2CollectErrors { .. })
                ),
                "{era:?}: NoCostModel refuses the block"
            );
            assert_eq!(
                reject_or_tolerate_confirmed_tx_errors(&block, &tx, vec![translation()]).is_err(),
                fatal_translation,
                "{era:?}: a translation failure refuses the block only from Babbage"
            );
        }
    }

    /// A confirmed transaction with BOTH a (tolerated, counted) Phase-1 divergence
    /// and a missing cost model: the divergence is counted and the block carries
    /// on only when no Phase-2 collection error is present; `NoCostModel` is
    /// raised by Haskell whatever else failed (`Alonzo/Rules/Utxos.hs` L176-181),
    /// so the block is refused. Without count-and-continue the Phase-1 failure
    /// refuses it anyway.
    #[test]
    fn test_count_and_continue_phase1_divergence_plus_no_cost_model_is_fatal() {
        let tx = make_simple_tx(0x6a, vec![], vec![], 0);
        let phase1 = || {
            ValidationError::BadInputsUTxO(vec![dugite_primitives::transaction::TransactionInput {
                transaction_id: dugite_primitives::hash::Hash32::from_bytes([0x79; 32]),
                index: 0,
            }])
        };
        let no_cost_model = || ValidationError::Phase2NoCostModel { languages: vec![3] };
        for era in [Era::Alonzo, Era::Babbage, Era::Conway] {
            let block = make_test_block(era, 1_000, 1, 10, 0, vec![]);
            // The divergence alone is counted and tolerated ...
            assert!(
                reject_or_tolerate_confirmed_tx_errors_with(&block, &tx, vec![phase1()], true)
                    .is_ok(),
                "{era:?}: a counted Phase-1 divergence alone is tolerated"
            );
            // ... but with a missing cost model the block is refused.
            assert!(
                matches!(
                    reject_or_tolerate_confirmed_tx_errors_with(
                        &block,
                        &tx,
                        vec![phase1(), no_cost_model()],
                        true
                    ),
                    Err(LedgerError::Phase2CollectErrors { .. })
                ),
                "{era:?}: divergence + NoCostModel refuses the block"
            );
        }
    }

    /// A Phase-2 outcome error must not mask a Phase-1 error in the same tx:
    /// the `ScriptFailed` tolerance used to short-circuit the whole list.
    #[test]
    fn test_confirmed_tx_errors_phase1_is_fatal_even_with_script_failure() {
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![]);
        let tx = make_simple_tx(0x67, vec![], vec![], 0);
        let phase1 = || {
            ValidationError::BadInputsUTxO(vec![dugite_primitives::transaction::TransactionInput {
                transaction_id: dugite_primitives::hash::Hash32::from_bytes([0x78; 32]),
                index: 0,
            }])
        };
        let script = || ValidationError::ScriptFailed("budget".to_string());

        assert!(matches!(
            reject_or_tolerate_confirmed_tx_errors(&block, &tx, vec![script(), phase1()]),
            Err(LedgerError::BlockTxValidationFailed { .. })
        ));
        assert!(matches!(
            reject_or_tolerate_confirmed_tx_errors(&block, &tx, vec![phase1()]),
            Err(LedgerError::BlockTxValidationFailed { .. })
        ));
        // A script failure on an `is_valid = true` tx is a tag mismatch: block-fatal.
        assert!(matches!(
            reject_or_tolerate_confirmed_tx_errors(&block, &tx, vec![script()]),
            Err(LedgerError::ValidationTagMismatch {
                block_flag: true,
                eval_result: false,
                ..
            })
        ));
        // A CEK panic is neither a pass nor a fail of the scripts: still tolerated.
        assert!(reject_or_tolerate_confirmed_tx_errors(
            &block,
            &tx,
            vec![ValidationError::Phase2EvalPanic("p".to_string())]
        )
        .is_ok());
        assert!(matches!(
            reject_or_tolerate_confirmed_tx_errors(
                &block,
                &tx,
                vec![ValidationError::Phase2CollectError("c".to_string())]
            ),
            Err(LedgerError::Phase2CollectErrors { .. })
        ));
    }

    /// A dugite-uplc `Internal` error is a bug in the evaluator, not a verdict on
    /// the script, however `run_cek` wraps it. It takes the CEK-panic path: at
    /// apply it is trusted in BOTH polarities (never a tag mismatch, never
    /// counted), and at admission it rejects both polarities. A genuine script
    /// error (`MachineError`) is still a failure.
    #[test]
    fn test_uplc_internal_error_takes_the_panic_path_not_a_tag_verdict() {
        use crate::plutus::{classify_phase_two_error, PlutusError};
        use crate::validation::phase2_admission_error;
        use dugite_uplc::phase_two::PhaseTwoError as PT;
        use dugite_uplc::UplcError as UE;
        use std::sync::atomic::Ordering;

        let tx = make_simple_tx(0x13, vec![], vec![make_output(1_000_000)], 0);
        let block = make_test_block(Era::Conway, 100, 1, 10, 0, vec![tx]);
        let counted = || PHASE2_TAG_MISMATCHES_COUNTED.load(Ordering::Relaxed);
        let before = counted();

        let injected = [
            PT::ScriptEvaluationFailed(UE::Internal("invariant".into())),
            PT::ScriptEvaluationFailedWithLogs {
                error: UE::Internal("invariant".into()),
                logs: vec!["t".into()],
            },
        ];
        for e in &injected {
            for is_valid in [true, false] {
                let class = classify_phase_two_error(e, e.to_string());
                assert!(
                    matches!(class, PlutusError::EvalPanic(_)),
                    "{e:?}: {class:?}"
                );
                // Apply: trusted, never a tag mismatch, never fatal.
                #[cfg(feature = "parallel-verification")]
                {
                    let oc = crate::plutus::Phase2Outcome {
                        tx_idx: 0,
                        is_valid,
                        result: Err(class),
                        utxo_complete: true,
                    };
                    assert!(
                        apply_phase2_outcomes_with(&block, vec![oc], false).is_ok(),
                        "{e:?} is_valid={is_valid}"
                    );
                }
                // Admission: rejected, as a panic, in both polarities.
                let class = classify_phase_two_error(e, e.to_string());
                assert!(
                    matches!(
                        phase2_admission_error(is_valid, &Err(class)),
                        Some(ValidationError::Phase2EvalPanic(_))
                    ),
                    "{e:?} is_valid={is_valid}"
                );
            }
        }
        assert_eq!(counted(), before, "an internal error is not a tag mismatch");
        let _ = &block;

        // A genuine script error is unchanged.
        let machine = PT::ScriptEvaluationFailed(UE::MachineError("x".into()));
        assert!(matches!(
            classify_phase_two_error(&machine, machine.to_string()),
            PlutusError::EvalFailed(_)
        ));
    }

    /// The switch is read strictly: only `1` and `true` (any case) turn it on.
    #[test]
    fn test_count_and_continue_switch_parses_strictly() {
        for (value, on) in [
            (None, false),
            (Some("0"), false),
            (Some("false"), false),
            (Some("yes-please"), false),
            (Some(""), false),
            (Some(" 1"), false),
            (Some("1"), true),
            (Some("true"), true),
            (Some("TRUE"), true),
        ] {
            assert_eq!(parse_count_and_continue_switch(value), on, "{value:?}");
        }
    }

    /// The Phase-1 survey switch: off by default, where a Phase-1 failure
    /// refuses the block and nothing is counted. On, the failure is counted
    /// and the tx's Phase-2 outcomes are still decided, so a Babbage+
    /// collection error stays block-fatal.
    #[test]
    fn test_phase1_count_and_continue_is_off_by_default_and_counts_when_on() {
        use std::sync::atomic::Ordering;
        if std::env::var_os("DUGITE_PHASE1_COUNT_AND_CONTINUE").is_none() {
            assert!(
                !phase1_count_and_continue_enabled(),
                "the default is block-fatal"
            );
        }
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![]);
        let tx = make_simple_tx(0x68, vec![], vec![], 0);
        let phase1 = || {
            ValidationError::BadInputsUTxO(vec![dugite_primitives::transaction::TransactionInput {
                transaction_id: dugite_primitives::hash::Hash32::from_bytes([0x78; 32]),
                index: 0,
            }])
        };
        let collect = || ValidationError::Phase2CollectError("c".to_string());
        let counted = || PHASE1_DIVERGENCES_COUNTED.load(Ordering::Relaxed);

        // Off: refused, not counted.
        let before = counted();
        assert!(matches!(
            reject_or_tolerate_confirmed_tx_errors_with(&block, &tx, vec![phase1()], false),
            Err(LedgerError::BlockTxValidationFailed { .. })
        ));
        assert_eq!(counted(), before, "nothing is counted by default");

        // On: applied and counted.
        assert!(
            reject_or_tolerate_confirmed_tx_errors_with(&block, &tx, vec![phase1()], true).is_ok()
        );
        assert_eq!(counted(), before + 1);

        // On, with a collection error beside it: still block-fatal, still counted.
        assert!(matches!(
            reject_or_tolerate_confirmed_tx_errors_with(
                &block,
                &tx,
                vec![phase1(), collect()],
                true
            ),
            Err(LedgerError::Phase2CollectErrors { .. })
        ));
        assert_eq!(counted(), before + 2);

        // A tx with only Phase-2 outcomes is not a Phase-1 divergence: its tag
        // mismatch is counted by the Phase-2 counter, not this one.
        let tags = || PHASE2_TAG_MISMATCHES_COUNTED.load(Ordering::Relaxed);
        let tags_before = tags();
        assert!(reject_or_tolerate_confirmed_tx_errors_with(
            &block,
            &tx,
            vec![ValidationError::ScriptFailed("budget".to_string())],
            true
        )
        .is_ok());
        assert_eq!(counted(), before + 2);
        assert_eq!(tags(), tags_before + 1);
    }

    /// The tag-mismatch survey switch: off by default, where the mismatch refuses
    /// the block and nothing is counted. On, it is counted and the block continues.
    /// A CEK panic and a non-fatal collection error are not a mismatch, so they
    /// are never counted.
    #[test]
    fn test_tag_mismatch_is_fatal_by_default_and_counted_under_the_survey_switch() {
        use std::sync::atomic::Ordering;
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![]);
        let tx = make_simple_tx(0x69, vec![], vec![], 0);
        let fails = || TagMismatch::FailedUnexpectedly("script returned Error".to_string());
        let counted = || PHASE2_TAG_MISMATCHES_COUNTED.load(Ordering::Relaxed);

        for mismatch in [fails(), TagMismatch::PassedUnexpectedly] {
            let before = counted();
            let flag = matches!(mismatch, TagMismatch::FailedUnexpectedly(_));
            match reject_or_count_tag_mismatch(&block, &tx, mismatch.clone(), false) {
                Err(LedgerError::ValidationTagMismatch {
                    block_flag,
                    eval_result,
                    detail,
                    slot,
                    ..
                }) => {
                    assert_eq!(block_flag, flag);
                    assert_eq!(eval_result, !flag);
                    assert_eq!(slot, 1_000);
                    assert!(detail.starts_with(if flag {
                        "FailedUnexpectedly"
                    } else {
                        "PassedUnexpectedly"
                    }));
                }
                other => panic!("{mismatch:?}: expected ValidationTagMismatch, got {other:?}"),
            }
            assert_eq!(counted(), before, "nothing is counted by default");
            assert!(reject_or_count_tag_mismatch(&block, &tx, mismatch, true).is_ok());
            assert_eq!(counted(), before + 1);
        }

        // Only a script EVALUATION outcome yields a mismatch.
        use crate::plutus::PlutusError as PE;
        let failed = Err(PE::EvalFailed("boom".to_string()));
        let panicked = Err(PE::EvalPanic("p".to_string()));
        let collect = Err(PE::CollectError("c".to_string()));
        assert_eq!(
            phase2_tag_mismatch(true, &failed),
            Some(TagMismatch::FailedUnexpectedly("boom".to_string()))
        );
        assert_eq!(phase2_tag_mismatch(false, &failed), None);
        assert_eq!(phase2_tag_mismatch(true, &Ok(())), None);
        assert_eq!(
            phase2_tag_mismatch(false, &Ok(())),
            Some(TagMismatch::PassedUnexpectedly)
        );
        for tag in [true, false] {
            assert_eq!(phase2_tag_mismatch(tag, &panicked), None);
            assert_eq!(phase2_tag_mismatch(tag, &collect), None);
        }
    }

    /// The typed `ByronTxOutInContext` is a collection error like
    /// `Phase2CollectError`: block-fatal at Babbage+ regardless of `is_valid`,
    /// and never a tolerated Phase-1 divergence.
    #[test]
    fn test_byron_tx_out_in_context_is_block_fatal_at_babbage_plus() {
        let tx = make_simple_tx(0x11, vec![], vec![make_output(1_000_000)], 0);
        let conway = make_test_block(Era::Conway, 100, 1, 10, 0, vec![tx.clone()]);
        let alonzo = make_test_block(Era::Alonzo, 100, 1, 6, 0, vec![tx.clone()]);
        let byron = || {
            ValidationError::Phase2ByronTxOutInContext(
                dugite_uplc::phase_two::TxOutSource::FromOutput { index: 0 },
            )
        };
        assert!(matches!(
            reject_or_tolerate_confirmed_tx_errors_with(&conway, &tx, vec![byron()], false),
            Err(LedgerError::Phase2CollectErrors { .. })
        ));
        // Not a Phase-1 error: with count-and-continue it is still decided as Phase-2.
        assert!(matches!(
            reject_or_tolerate_confirmed_tx_errors_with(&conway, &tx, vec![byron()], true),
            Err(LedgerError::Phase2CollectErrors { .. })
        ));
        // Alonzo never raises it (its V1 instance drops Byron outputs); tolerated like any Alonzo collect error.
        assert!(
            reject_or_tolerate_confirmed_tx_errors_with(&alonzo, &tx, vec![byron()], false).is_ok()
        );
    }

    #[test]
    fn test_shelley_duplicate_tx_hash_apply_only_skips_second_copy() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD2u8; 32]),
            index: 0,
        };
        seed_utxo(&mut state, input.clone(), make_output(5_000_000));

        let tx = make_simple_tx(
            0xD3,
            vec![input.clone()],
            vec![make_output(4_500_000)],
            500_000,
        );
        let tx_hash = tx.hash;
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 0, vec![tx.clone(), tx]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("ApplyOnly must tolerate a duplicate tx hash by skipping the repeat copy");

        // The first copy's effects applied exactly once: input consumed, one
        // new output created (the skipped second copy did not double-apply).
        assert!(state.utxo.utxo_set.lookup(&input).is_none());
        let new_input = TransactionInput {
            transaction_id: tx_hash,
            index: 0,
        };
        assert!(state.utxo.utxo_set.lookup(&new_input).is_some());
    }

    #[test]
    fn test_byron_duplicate_tx_hash_block_fatal_in_validate_all() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        let genesis_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x51u8; 32]),
            index: 0,
        };
        let genesis_output = TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value {
                coin: Lovelace(10_000_000),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        };
        seed_utxo(&mut state, genesis_input.clone(), genesis_output);

        // fee = min_fee at tx_size=0 (raw_cbor: None) = ByronFeePolicy summand.
        let fee: u64 = state.epochs.protocol_params.min_fee_b;
        let output_value = 10_000_000u64 - fee;
        let out_output = TransactionOutput {
            // A well-formed Byron address: `validateTxOutNM` decodes it.
            address: Address::Byron(ByronAddress {
                payload: dugite_primitives::address::byron::ByronAddressPayload {
                    addr_type: dugite_primitives::address::byron::ByronAddrType::PubKey,
                    root: [1u8; 28],
                    attributes: vec![0xa0],
                }
                .to_wire_bytes(),
            }),
            value: Value {
                coin: Lovelace(output_value),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        };

        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x52u8; 32]));
        tx.body.inputs = vec![genesis_input];
        tx.body.outputs = vec![out_output];
        tx.body.fee = Lovelace(fee);
        // A decoded Byron transaction always carries its `TxAux` bytes.
        tx.raw_cbor = Some(vec![0x82; 10]);

        let block = make_test_block(Era::Byron, 100, 1, 1, 0, vec![tx.clone(), tx]);

        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(
            matches!(result, Err(LedgerError::BlockTxValidationFailed { .. })),
            "ValidateAll must reject a Byron block containing a duplicate tx hash. Got: {result:?}"
        );
        if let Err(LedgerError::BlockTxValidationFailed { errors, .. }) = result {
            assert!(
                errors.contains("Input not found"),
                "the second copy spends inputs the first spent (TxValidationMissingInput), \
                 got: {errors}"
            );
        }
    }

    #[test]
    fn test_byron_duplicate_tx_hash_apply_only_skips_second_copy() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

        let genesis_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x53u8; 32]),
            index: 0,
        };
        let genesis_output = TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value {
                coin: Lovelace(10_000_000),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        };
        seed_utxo(&mut state, genesis_input.clone(), genesis_output);

        let fee: u64 = state.epochs.protocol_params.min_fee_b;
        let output_value = 10_000_000u64 - fee;
        let out_output = TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![1u8; 32],
            }),
            value: Value {
                coin: Lovelace(output_value),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        };

        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x54u8; 32]));
        tx.body.inputs = vec![genesis_input.clone()];
        tx.body.outputs = vec![out_output];
        tx.body.fee = Lovelace(fee);
        let tx_hash = tx.hash;

        let block = make_test_block(Era::Byron, 100, 1, 1, 0, vec![tx.clone(), tx]);

        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("ApplyOnly must tolerate a Byron duplicate tx hash by skipping the repeat");

        assert!(state.utxo.utxo_set.lookup(&genesis_input).is_none());
        let new_input = TransactionInput {
            transaction_id: tx_hash,
            index: 0,
        };
        assert!(state.utxo.utxo_set.lookup(&new_input).is_some());
    }

    // ── Regression: bogus body-size approximation must not exist ─────────────
    //
    // The old check compared header.body_size > max_block_body_size and rejected
    // with WrongBlockBodySize. That predicate was wrong (Haskell uses equality)
    // and at the wrong layer (max_block_body_size is a chain-checks cap, not
    // BBODY). This test ensures the approximation does not re-appear.
    #[test]
    fn test_body_size_approximation_removed() {
        let mut params = ProtocolParameters::mainnet_defaults();
        // Set a small cap so the old check would fire.
        params.max_block_body_size = 100;
        let mut state = LedgerState::new(params);

        // body_size (200) > max_block_body_size (100) — the bogus check would
        // have rejected this with WrongBlockBodySize.
        let block = make_test_block(Era::Conway, 1_000, 1, 9, 200, vec![]);

        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);

        // The removed approximation must NOT produce WrongBlockBodySize.
        // Any other error or Ok is acceptable.
        assert!(
            !matches!(result, Err(LedgerError::WrongBlockBodySize { .. })),
            "Bogus body-size approximation must not be present; got: {result:?}"
        );
    }

    /// BBODY `WrongBlockBodySizeBBODY` is an equality check, so a Shelley+ block whose raw
    /// bytes cannot be walked to measure the body must be refused, not waved through.
    #[test]
    fn unmeasurable_block_body_fails_closed() {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let mut block = make_test_block(Era::Conway, 1_000, 1, 9, 200, vec![]);
        // Not `[era, [header, c0, c1, c2, ..]]`: an empty array.
        block.raw_cbor = Some(vec![0x82, 0x07, 0x80]);
        let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(
            matches!(result, Err(LedgerError::BlockBodyUnmeasurable)),
            "got {result:?}"
        );
    }

    /// The block-apply loop's real consumer chain, parallel path: the tx
    /// captured by `capture_phase2_work_item` -> `run_phase2_parallel` ->
    /// `apply_phase2_outcomes`. A Babbage tx whose PlutusV1 script is run with a
    /// reference input is a `ReferenceInputsNotSupported` collection error, and
    /// so block-fatal; the same bytes labelled Conway are accepted. The only
    /// thing separating the two verdicts is the era the work item carries.
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn test_parallel_apply_path_applies_the_real_era_to_v1_reference_inputs() {
        use crate::plutus::tests::build_v1_tx_with_reference_input;
        let drive = |era: Era, block_era: Era, pv: u32| {
            let (tx, utxo_set) = build_v1_tx_with_reference_input(era);
            let item = capture_phase2_work_item(
                0,
                &tx,
                &utxo_set,
                None,
                (14_000_000, 2_000_000),
                crate::plutus::SlotConfig::preview(),
                pv,
            );
            let block = make_test_block(block_era, 100, 1, pv as u64, 0, vec![tx]);
            apply_phase2_outcomes(&block, crate::plutus::run_phase2_parallel(vec![item]))
        };
        assert!(
            matches!(
                drive(Era::Babbage, Era::Babbage, 8),
                Err(LedgerError::Phase2CollectErrors { .. })
            ),
            "a Babbage V1 tx with a reference input must reject the block"
        );
        assert!(
            drive(Era::Conway, Era::Conway, 9).is_ok(),
            "Conway keeps accepting the same shape"
        );
    }

    /// Block apply, parallel path, `is_valid = false`: a Babbage tx whose first script
    /// (PlutusV2) genuinely fails but whose second (PlutusV1) cannot be translated is a
    /// `CollectErrors` rejection in Haskell. Without the collect-first pass the failure of
    /// the first script masked it and the block was applied, the collateral consumed.
    /// Control: with every context translatable the same failing script is accepted.
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn test_parallel_apply_path_failing_script_does_not_mask_a_translation_failure() {
        use crate::plutus::tests::build_failing_v2_then_v1_tx;
        let drive = |reference_input: bool| {
            let (tx, utxo_set) = build_failing_v2_then_v1_tx(Era::Babbage, reference_input);
            let item = capture_phase2_work_item(
                0,
                &tx,
                &utxo_set,
                None,
                (14_000_000, 2_000_000),
                crate::plutus::SlotConfig::preview(),
                8,
            );
            let block = make_test_block(Era::Babbage, 100, 1, 8, 0, vec![tx]);
            apply_phase2_outcomes(&block, crate::plutus::run_phase2_parallel(vec![item]))
        };
        assert!(
            matches!(drive(true), Err(LedgerError::Phase2CollectErrors { .. })),
            "the masked translation failure must reject the block"
        );
        assert!(
            drive(false).is_ok(),
            "an is_valid=false tx whose scripts all translate and one fails is admitted"
        );
    }

    /// Deferred Phase-2 fatality decision — the consensus-critical verdict shared
    /// by the inline drain (Step 8d) and the cross-block deferred/pooled path
    /// (`apply_block_defer_phase2` → `run_phase2_parallel_pooled` →
    /// `apply_phase2_outcomes`). Deferring *when* Plutus runs must not change
    /// *what* it decides, so this locks the exact per-outcome semantics: a
    /// Babbage+ CollectError with all inputs resolved, and an `is_valid` tag that
    /// contradicts the script verdict, are block-fatal; panics, partial-replay
    /// gaps and the Alonzo era's collection errors warn-and-trust. (#733
    /// carve-outs.)
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn deferred_phase2_fatality_decision_matches_semantics() {
        use crate::plutus::{Phase2Outcome, PlutusError};

        // Only block.era / block.slot / block.transactions[tx_idx].hash are read.
        let tx = make_simple_tx(0x11, vec![], vec![make_output(1_000_000)], 0);
        let conway = make_test_block(Era::Conway, 100, 1, 10, 0, vec![tx.clone()]);
        let alonzo = make_test_block(Era::Alonzo, 100, 1, 6, 0, vec![tx.clone()]);
        let oc = |result, utxo_complete| Phase2Outcome {
            tx_idx: 0,
            is_valid: true,
            result,
            utxo_complete,
        };

        // (1) Babbage+ CollectError with complete UTxOs → BLOCK-FATAL (the only
        // case that rejects; mirrors the synchronous Err return, one window later).
        assert!(
            matches!(
                apply_phase2_outcomes(
                    &conway,
                    vec![oc(Err(PlutusError::CollectError("x".into())), true)]
                ),
                Err(LedgerError::Phase2CollectErrors { .. })
            ),
            "Conway CollectError(utxo_complete) must be block-fatal"
        );

        // (2) CEK panic → NOT fatal (dugite robustness gap, warn-and-trust; #733 c3).
        assert!(apply_phase2_outcomes(
            &conway,
            vec![oc(Err(PlutusError::EvalPanic("x".into())), true)]
        )
        .is_ok());

        // (3) CollectError with an unresolved UTxO gap → NOT fatal (#733 c4).
        assert!(apply_phase2_outcomes(
            &conway,
            vec![oc(Err(PlutusError::CollectError("x".into())), false)]
        )
        .is_ok());

        // (4) Alonzo never arms the horizon → CollectError NOT fatal (#733 c2).
        assert!(apply_phase2_outcomes(
            &alonzo,
            vec![oc(Err(PlutusError::CollectError("x".into())), true)]
        )
        .is_ok());

        // (5) Script failure on is_valid=true → ValidationTagMismatch, BLOCK-FATAL.
        assert!(
            matches!(
                apply_phase2_outcomes(
                    &conway,
                    vec![oc(Err(PlutusError::EvalFailed("x".into())), true)]
                ),
                Err(LedgerError::ValidationTagMismatch {
                    block_flag: true,
                    ..
                })
            ),
            "is_valid=true with failing scripts must be block-fatal"
        );

        // (6) All scripts pass → Ok.
        assert!(apply_phase2_outcomes(&conway, vec![oc(Ok(()), true)]).is_ok());
    }

    /// The tag-mismatch verdict of the deferred path, both polarities and both
    /// settings of the survey switch, in every era a Plutus script can run in:
    /// the verdict does not depend on the era (Alonzo's `alonzoEvalScriptsTxValid`
    /// and `alonzoEvalScriptsTxInvalid` raise the same `ValidationTagMismatch`).
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn deferred_phase2_tag_mismatch_is_fatal_in_both_polarities_unless_counted() {
        use crate::plutus::{Phase2Outcome, PlutusError};
        use std::sync::atomic::Ordering;

        let tx = make_simple_tx(0x12, vec![], vec![make_output(1_000_000)], 0);
        let counted = || PHASE2_TAG_MISMATCHES_COUNTED.load(Ordering::Relaxed);
        let oc = |is_valid, result| Phase2Outcome {
            tx_idx: 0,
            is_valid,
            result,
            utxo_complete: true,
        };
        for (era, pv) in [(Era::Alonzo, 6), (Era::Babbage, 8), (Era::Conway, 10)] {
            let block = make_test_block(era, 100, 1, pv, 0, vec![tx.clone()]);

            // (is_valid, scripts fail) pairs that CONTRADICT the tag.
            for (is_valid, fails) in [(true, true), (false, false)] {
                let result = || {
                    if fails {
                        Err(PlutusError::EvalFailed("x".into()))
                    } else {
                        Ok(())
                    }
                };
                let before = counted();
                let refused =
                    apply_phase2_outcomes_with(&block, vec![oc(is_valid, result())], false);
                assert!(
                    matches!(
                        refused,
                        Err(LedgerError::ValidationTagMismatch { block_flag, .. })
                            if block_flag == is_valid
                    ),
                    "{era:?} is_valid={is_valid}: expected a block-fatal tag mismatch, got {refused:?}"
                );
                assert_eq!(counted(), before, "nothing is counted by default");

                assert!(
                    apply_phase2_outcomes_with(&block, vec![oc(is_valid, result())], true).is_ok(),
                    "{era:?} is_valid={is_valid}: the survey switch continues"
                );
                assert_eq!(counted(), before + 1, "{era:?} is_valid={is_valid}");
            }

            // The AGREEING pairs and the no-verdict outcomes are never a mismatch.
            let before = counted();
            for (is_valid, result) in [
                (true, Ok(())),
                (false, Err(PlutusError::EvalFailed("x".into()))),
                (true, Err(PlutusError::EvalPanic("p".into()))),
                (false, Err(PlutusError::EvalPanic("p".into()))),
                (true, Err(PlutusError::CollectError("c".into()))),
                (false, Err(PlutusError::CollectError("c".into()))),
            ] {
                let label = format!("{era:?} is_valid={is_valid} {result:?}");
                let r = if era >= Era::Babbage
                    && matches!(result, Err(PlutusError::CollectError(_)))
                {
                    // Babbage+ collection errors are block-fatal, but as a collection error.
                    let r = apply_phase2_outcomes_with(&block, vec![oc(is_valid, result)], false);
                    assert!(
                        matches!(r, Err(LedgerError::Phase2CollectErrors { .. })),
                        "{label}: {r:?}"
                    );
                    continue;
                } else {
                    apply_phase2_outcomes_with(&block, vec![oc(is_valid, result)], false)
                };
                assert!(r.is_ok(), "{label}: {r:?}");
            }
            assert_eq!(
                counted(),
                before,
                "{era:?}: agreeing outcomes count nothing"
            );
        }
    }

    /// The "could not complete" WARN is for an evaluation that did not finish:
    /// a collection error that is not block-fatal (an Alonzo block, an
    /// incomplete UTxO), for either tag. A completed evaluation that agrees
    /// with the tag (`is_valid = false`, scripts fail) is not one. The verdicts
    /// are the same either way; only the logging differs.
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn could_not_complete_is_logged_only_when_the_evaluation_did_not_finish() {
        use crate::plutus::{Phase2Outcome, PlutusError};
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Sink;
            fn make_writer(&'a self) -> Sink {
                self.clone()
            }
        }
        let warnings = |f: &dyn Fn() -> Result<(), LedgerError>| {
            let buf = Arc::new(Mutex::new(Vec::new()));
            let sub = tracing_subscriber::fmt()
                .with_writer(Sink(buf.clone()))
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .finish();
            let verdict = tracing::subscriber::with_default(sub, f);
            let text = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
            (verdict.is_ok(), text.matches("could not complete").count())
        };

        let tx = make_simple_tx(0x13, vec![], vec![make_output(1_000_000)], 0);
        let oc = |is_valid, result, utxo_complete| Phase2Outcome {
            tx_idx: 0,
            is_valid,
            result,
            utxo_complete,
        };
        let alonzo = make_test_block(Era::Alonzo, 100, 1, 6, 0, vec![tx.clone()]);
        let conway = make_test_block(Era::Conway, 100, 1, 10, 0, vec![tx]);

        // Agreeing: the scripts failed and the tag says so. Silent, accepted.
        let agreeing = || {
            apply_phase2_outcomes_with(
                &conway,
                vec![oc(false, Err(PlutusError::EvalFailed("x".into())), true)],
                false,
            )
        };
        assert_eq!(warnings(&agreeing), (true, 0));

        // Not finished: non-fatal collection errors, for either tag.
        for is_valid in [true, false] {
            let alonzo_collect = || {
                apply_phase2_outcomes_with(
                    &alonzo,
                    vec![oc(
                        is_valid,
                        Err(PlutusError::CollectError("c".into())),
                        true,
                    )],
                    false,
                )
            };
            assert_eq!(
                warnings(&alonzo_collect),
                (true, 1),
                "Alonzo is_valid={is_valid}"
            );
            let gap = || {
                apply_phase2_outcomes_with(
                    &conway,
                    vec![oc(
                        is_valid,
                        Err(PlutusError::CollectError("c".into())),
                        false,
                    )],
                    false,
                )
            };
            assert_eq!(warnings(&gap), (true, 1), "UTxO gap is_valid={is_valid}");
        }
    }
}
