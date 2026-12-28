use crate::utxo::UtxoLookup;
#[cfg(test)]
use crate::utxo::UtxoSet;
use dugite_primitives::transaction::Transaction;
use tracing::{debug, trace};

#[derive(Debug, thiserror::Error)]
pub enum PlutusError {
    /// Retained for compatibility with existing call-sites.  The evaluator no
    /// longer fails on missing `tx.raw_cbor` — it re-encodes the in-memory
    /// `Transaction` deterministically (sorted-set inputs, Conway map-format
    /// redeemers) — but the variant is left in place so callers that
    /// explicitly match on it continue to compile.
    #[error("Missing raw CBOR for transaction")]
    MissingTxCbor,
    #[error("Missing raw CBOR for UTxO output: {0}")]
    MissingOutputCbor(String),
    #[error("Plutus evaluation failed: {0}")]
    EvalFailed(String),
    /// Phase-2 **collection/context** error — the script context could not
    /// be built or its inputs collected (UTxO/cost-model decode, missing
    /// script or datum, validity-interval time translation past the
    /// safe-zone horizon, internal translation errors).
    ///
    /// Mirrors Haskell `UtxosFailure (CollectErrors …)` (Babbage/Conway):
    /// raised by `collectTwoPhaseScriptInputs` BEFORE script evaluation and
    /// rejects the transaction — and any block containing it —
    /// **regardless** of the `is_valid` tag.  Unlike [`Self::EvalFailed`],
    /// this never legitimises `is_valid = false` (#733/#734).
    #[error("Phase-2 collection error (UtxosFailure CollectErrors): {0}")]
    CollectError(String),
    /// The typed form of one collection error: a Byron-address output cannot be
    /// translated into a PlutusV1 script context (`CollectErrors [BadTranslation
    /// (BabbageContextError (ByronTxOutInContext source))]`). Kept apart from
    /// [`Self::CollectError`] so the wire encoder can name the failure and the
    /// offending output instead of falling back to the generic mempool failure.
    /// Classified exactly like `CollectError` everywhere.
    #[error("Phase-2 collection error (UtxosFailure CollectErrors): ByronTxOutInContext: a Byron-address output ({0}) cannot be translated into a Plutus V1 script context")]
    ByronTxOutInContext(dugite_uplc::phase_two::TxOutSource),
    /// The typed form of the other Conway context refusals (a V1/V2 context cannot hold
    /// votes, proposals, a donation, a current-treasury value; a V1 context cannot hold
    /// an inline datum). Classified exactly like [`Self::CollectError`] everywhere; kept
    /// apart so the wire encoder can name the constructor.
    #[error("Phase-2 collection error (UtxosFailure CollectErrors): {0}")]
    ContextError(dugite_uplc::phase_two::ContextError),
    /// The dugite CEK **panicked** on this script (caught by
    /// `catch_unwind`). NOT a Haskell error class — a Haskell-validated
    /// chain CAN contain scripts that panic dugite's evaluator, so this
    /// must never be block-fatal at apply (warn-and-trust); at ADMISSION it
    /// rejects both `is_valid` polarities (reject-by-default on adversarial
    /// input, #733 correction 3 / #734).
    #[error("Phase-2 evaluator panic: {0}")]
    EvalPanic(String),
}

impl PlutusError {
    /// Whether this error is a phase-2 **collection/context** error
    /// (Haskell `UtxosFailure (CollectErrors …)`) rather than a genuine
    /// script-evaluation failure.
    ///
    /// Collection errors reject the transaction — and any block containing
    /// it — regardless of the `is_valid` tag; only [`Self::EvalFailed`]
    /// legitimises `is_valid = false` (#733/#734).  Missing-CBOR
    /// infrastructure errors are collect-class: they must never be mistaken
    /// for "scripts genuinely fail".
    pub fn is_collect_error(&self) -> bool {
        match self {
            PlutusError::CollectError(_)
            | PlutusError::ByronTxOutInContext(_)
            | PlutusError::ContextError(_)
            | PlutusError::MissingTxCbor
            | PlutusError::MissingOutputCbor(_) => true,
            // A CEK panic is NOT a Haskell CollectError — it must be
            // rejected at admission but stay warn-only at apply (#733
            // correction 3).
            PlutusError::EvalFailed(_) | PlutusError::EvalPanic(_) => false,
        }
    }

    /// Whether this error is a dugite CEK panic (see [`Self::EvalPanic`]).
    pub fn is_eval_panic(&self) -> bool {
        matches!(self, PlutusError::EvalPanic(_))
    }
}

/// Recover a printable message from a `catch_unwind` panic payload. The payload
/// is a `Box<dyn Any + Send>` whose concrete type is `&'static str` for `panic!`
/// with a string literal, `String` for `panic!` with a formatted message, or
/// otherwise opaque.
fn panic_payload_to_string(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Slot configuration for Plutus time conversion
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct SlotConfig {
    /// POSIX time of slot 0 in milliseconds
    pub zero_time: u64,
    /// Slot number at zero_time
    pub zero_slot: u64,
    /// Slot length in milliseconds
    pub slot_length: u32,
    /// Exclusive upper-bound slot past which slot→POSIX translation must
    /// fail with `TimeTranslationPastHorizon`. `None` means unbounded
    /// (only safe for tests; production callers MUST plumb the value
    /// computed by `EraHistory::safe_zone_horizon_slot(ledger_tip)`).
    ///
    /// Mirrors Haskell `Ouroboros.Consensus.HardFork.History.Qry.guardEnd`:
    /// `guard $ p b` where `p = \end -> absSlot < boundSlot end`.
    ///
    /// `#[serde(default)]` keeps wire/on-disk compatibility for any
    /// historic `SlotConfig` blobs that predate this field — those
    /// deserialize to `None` and the validation path then falls back to
    /// the unbounded (pre-fix) semantics, which is exactly what they
    /// had. Production code paths construct `SlotConfig` programmatically
    /// and set the field explicitly.
    #[serde(default)]
    pub safe_zone_horizon_slot: Option<u64>,
}

impl Default for SlotConfig {
    fn default() -> Self {
        // Cardano mainnet defaults
        SlotConfig {
            zero_time: 1_596_059_091_000, // Shelley start (mainnet)
            zero_slot: 4_492_800,         // First Shelley slot (mainnet)
            slot_length: 1_000,           // 1 second
            safe_zone_horizon_slot: None,
        }
    }
}

impl SlotConfig {
    /// Preview testnet slot config
    pub fn preview() -> Self {
        SlotConfig {
            zero_time: 1_666_656_000_000, // Preview genesis time
            zero_slot: 0,
            slot_length: 1_000,
            safe_zone_horizon_slot: None,
        }
    }

    /// Preprod testnet slot config
    pub fn preprod() -> Self {
        SlotConfig {
            zero_time: 1_654_041_600_000, // Preprod genesis time
            zero_slot: 0,
            slot_length: 1_000,
            safe_zone_horizon_slot: None,
        }
    }

    /// Return a new `SlotConfig` with the supplied safe-zone horizon
    /// installed. Use this just before calling `evaluate_plutus_scripts`
    /// to inject the value computed from the live ledger tip. Static
    /// network configuration (zero_time, zero_slot, slot_length) is
    /// untouched.
    #[must_use]
    pub fn with_safe_zone_horizon(mut self, horizon: u64) -> Self {
        self.safe_zone_horizon_slot = Some(horizon);
        self
    }
}

/// Encode a TransactionInput as CBOR bytes (wire format)
///
/// TransactionInput is encoded as a 2-element CBOR array: [hash(32 bytes), index(uint)]
fn encode_input_cbor(input: &dugite_primitives::transaction::TransactionInput) -> Vec<u8> {
    use minicbor::Encoder;
    let mut buf = Vec::with_capacity(40);
    let mut enc = Encoder::new(&mut buf);
    // minicbor encoding to Vec<u8> is infallible
    // Safety: minicbor encoding to Vec<u8> is infallible (cannot fail on memory writes)
    enc.array(2).expect("infallible: Vec<u8> write");
    enc.bytes(input.transaction_id.as_bytes())
        .expect("infallible: Vec<u8> write");
    enc.u32(input.index).expect("infallible: Vec<u8> write");
    buf
}

/// Build the standalone tx CBOR `[body, witness_set, is_valid, aux]` that the
/// phase-2 evaluator decodes, for a tx whose full `raw_cbor` was not preserved.
///
/// **Prefers the ORIGINAL `raw_body_cbor` + `raw_witness_cbor` wire bytes**
/// (captured per-tx by the block decoder) so that non-canonically-encoded
/// witness datums survive verbatim. Many on-chain datums use the general
/// `Constr` form (CBOR tag 102) for small constructor indices, which does NOT
/// round-trip through `encode_transaction` (it canonicalises to tag 121). A
/// datum hash is `blake2b_256` over the datum's *original* bytes, so a
/// re-encode changes the hash and phase-2 datum resolution fails with
/// "datum not found for V1/V2 spending redeemer" — the dominant phase-2
/// divergence during Alonzo sync (the Alonzo block decoder sets `raw_cbor =
/// None` but does capture `raw_body_cbor`/`raw_witness_cbor`).
///
/// Auxiliary data is emitted as CBOR `null` — phase-2 does not consume it (the
/// body's `auxiliary_data_hash` is already inside `raw_body_cbor`). Falls back
/// to a full `encode_transaction` re-encode only when the raw spans are
/// unavailable (e.g. a tx round-tripped through the LSM store, which drops the
/// `#[serde(skip)]` raw fields).
fn reassemble_phase_two_tx_cbor(tx: &Transaction) -> Vec<u8> {
    match (tx.raw_body_cbor.as_ref(), tx.raw_witness_cbor.as_ref()) {
        (Some(body), Some(wits)) => {
            let mut buf = Vec::with_capacity(body.len() + wits.len() + 4);
            buf.push(0x84); // array(4): [body, witness_set, is_valid, aux]
            buf.extend_from_slice(body);
            buf.extend_from_slice(wits);
            buf.push(if tx.is_valid { 0xf5 } else { 0xf4 }); // is_valid bool
            buf.push(0xf6); // auxiliary_data = null (unused by phase-2)
            buf
        }
        _ => dugite_serialization::encode_transaction(tx),
    }
}

/// A resolved, self-contained work item for parallel Phase-2 evaluation.
///
/// Created during the sequential per-tx pass (where UTxO input resolution must
/// happen in order because a tx may spend outputs produced by an earlier tx in
/// the same block). Once captured, the item carries everything `eval_phase_two_raw`
/// needs and is completely independent of the UTxO set — safe to `Send` across
/// rayon threads.
///
/// `tx_idx` preserves the original transaction order so that error reporting
/// after parallel evaluation stays deterministic (errors are re-sorted by
/// `tx_idx` before application).
#[derive(Debug)]
pub struct Phase2WorkItem {
    /// Original position of this transaction in the block (for deterministic
    /// error ordering after parallel evaluation).
    pub tx_idx: usize,
    /// The `is_valid` flag from the transaction (determines the post-eval check).
    pub is_valid: bool,
    /// Pre-assembled transaction CBOR (wire bytes or deterministic re-encoding).
    pub tx_cbor: Vec<u8>,
    /// Resolved `(input_cbor, output_cbor)` pairs — captured from the UTxO set
    /// at the sequential resolution point.
    pub utxo_pairs: Vec<(Vec<u8>, Vec<u8>)>,
    /// Serialised cost-model CBOR (from `params.cost_models.to_cbor()`).
    pub cost_models_cbor: Option<Vec<u8>>,
    /// `(cpu_steps, mem_units)` budget ceiling.
    pub max_ex: (u64, u64),
    /// Slot configuration for Plutus time translation.
    pub slot_config: SlotConfig,
    /// Major protocol version at evaluation time. Selects the PlutusV1/V2
    /// `BuiltinSemanticsVariant` (VariantA pre-Conway, VariantB at PV9+) for the
    /// per-builtin cost model — see `dugite_uplc::cost_apply`.
    pub protocol_major: u32,
    /// The transaction's era. Phase-2 decodes `tx_cbor` under this era's grammar: a
    /// Dijkstra tx carries a Conway-shaped `raw_cbor`, and only Dijkstra accepts
    /// native-script tag 6.
    pub era: dugite_primitives::era::Era,
    /// Whether ALL of the transaction's inputs (regular + reference +
    /// collateral) resolved against the UTxO set at capture time. `false`
    /// means a best-effort partial-replay state (UTxO gap) — phase-2
    /// errors from such items must NOT be block-fatal (#733 correction 4).
    pub utxo_complete: bool,
}

/// Resolve a transaction's Plutus inputs into `(input_cbor, output_cbor)` pairs
/// from the provided UTxO set.
///
/// This is the ordering-dependent step that must run sequentially during the
/// block-apply loop (a tx may spend outputs created by an earlier tx in the
/// same block). The returned pairs are completely self-contained and can be
/// passed to `eval_phase_two_raw` on any thread.
pub fn resolve_phase2_utxo_pairs(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut utxo_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();

    let all_inputs = tx.body.inputs.iter().chain(tx.body.reference_inputs.iter());
    for input in all_inputs {
        if let Some(output) = utxo_set.lookup(input) {
            let output_cbor = match &output.raw_cbor {
                Some(cbor) => cbor.clone(),
                None => dugite_serialization::encode_transaction_output(&output),
            };
            utxo_pairs.push((encode_input_cbor(input), output_cbor));
        }
    }
    for col_input in &tx.body.collateral {
        if let Some(output) = utxo_set.lookup(col_input) {
            let output_cbor = match &output.raw_cbor {
                Some(cbor) => cbor.clone(),
                None => dugite_serialization::encode_transaction_output(&output),
            };
            utxo_pairs.push((encode_input_cbor(col_input), output_cbor));
        }
    }
    utxo_pairs
}

/// Capture a [`Phase2WorkItem`] for a transaction during the sequential per-tx
/// pass without running the evaluator.
///
/// The caller is responsible for the ordering invariant: inputs must be
/// resolved while `utxo_set` still reflects the state *at this transaction's
/// apply point* (i.e., after all preceding txs in the block have been applied).
pub fn capture_phase2_work_item(
    tx_idx: usize,
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    cost_models_cbor: Option<Vec<u8>>,
    max_ex: (u64, u64),
    slot_config: SlotConfig,
    protocol_major: u32,
) -> Phase2WorkItem {
    let tx_cbor = match tx.raw_cbor.as_ref() {
        Some(bytes) => bytes.clone(),
        None => reassemble_phase_two_tx_cbor(tx),
    };
    let utxo_pairs = resolve_phase2_utxo_pairs(tx, utxo_set);
    // #733 correction 4: record whether every input resolved. A shortfall
    // means a UTxO gap (best-effort partial replay) — collection errors
    // from such items must stay warn-only at apply.
    let attempted =
        tx.body.inputs.len() + tx.body.reference_inputs.len() + tx.body.collateral.len();
    let utxo_complete = utxo_pairs.len() == attempted;
    Phase2WorkItem {
        tx_idx,
        is_valid: tx.is_valid,
        tx_cbor,
        utxo_pairs,
        cost_models_cbor,
        max_ex,
        slot_config,
        protocol_major,
        era: tx.era,
        utxo_complete,
    }
}

/// The self-contained JSON document `maybe_dump_phase2_divergence` writes.
fn phase2_divergence_doc(item: &Phase2WorkItem) -> serde_json::Value {
    let hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{x:02x}")).collect() };
    let pairs: Vec<serde_json::Value> = item
        .utxo_pairs
        .iter()
        .map(|(i, o)| serde_json::json!({ "input": hex(i), "output": hex(o) }))
        .collect();
    serde_json::json!({
        "tx_idx": item.tx_idx,
        "is_valid": item.is_valid,
        "tx_cbor": hex(&item.tx_cbor),
        "utxo_pairs": pairs,
        "cost_models_cbor": item.cost_models_cbor.as_deref().map(&hex),
        "max_ex_cpu": item.max_ex.0,
        "max_ex_mem": item.max_ex.1,
        // Major protocol version at eval time — selects the PlutusV1/V2
        // BuiltinSemanticsVariant + cost-model variant. WITHOUT this an offline
        // replay must guess the version and can misclassify the divergence
        // (wrong variant -> spurious budget / builtin failures).
        "protocol_major": item.protocol_major,
        // The tx's real era (HFC era index). Phase-2 decodes the tx and its
        // resolved outputs under this era's grammar and applies its era-gated
        // translation rules (e.g. the Babbage PlutusV1 reference-input
        // refusal), so a replay WITHOUT it re-probes newest-first and can
        // reproduce a different verdict than the node produced.
        "era": item.era.to_era_index(),
        // dugite SlotConfig -> dugite_uplc SlotConfig mapping (see apply.rs).
        "sc_network_start_unix_seconds": item.slot_config.zero_time / 1_000,
        "sc_slot_zero_offset": item.slot_config.zero_slot,
        "sc_slot_length_ms": item.slot_config.slot_length,
        "sc_safe_zone_horizon_slot": item.slot_config.safe_zone_horizon_slot,
    })
}

/// When `DUGITE_PHASE2_DUMP_DIR` is set, write the exact CEK inputs of a tx to
/// `<dir>/phase2-divergence-tx<idx>-<txid>.json` so a Phase-2 evaluation
/// divergence (on-chain `is_valid=false` but dugite says the scripts pass — a
/// `ValidationTagMismatch`) can be reproduced byte-for-byte offline. No-op when
/// the env var is unset, so it is safe to leave wired in permanently.
pub fn maybe_dump_phase2_divergence(item: &Phase2WorkItem) {
    let dir = match std::env::var("DUGITE_PHASE2_DUMP_DIR") {
        Ok(d) if !d.is_empty() => d,
        _ => return,
    };
    let doc = phase2_divergence_doc(item);
    // Key the filename on a content hash of the tx so distinct divergences
    // across different blocks accumulate instead of overwriting each other
    // (the per-block `tx_idx` repeats every block). Same tx -> same file.
    let tx_key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        item.tx_cbor.hash(&mut h);
        format!("{:016x}", h.finish())
    };
    let path = format!("{dir}/phase2-divergence-tx{}-{tx_key}.json", item.tx_idx);
    match serde_json::to_vec_pretty(&doc) {
        Ok(bytes) => {
            if let Err(e) = std::fs::write(&path, bytes) {
                tracing::warn!(error = %e, path, "failed to write phase2 divergence repro");
            } else {
                tracing::warn!(path, tx_idx = item.tx_idx, "wrote phase2 divergence repro");
            }
        }
        Err(e) => tracing::warn!(error = %e, "failed to serialise phase2 divergence repro"),
    }
}

/// Result of one parallel Phase-2 evaluation.
#[derive(Debug)]
pub struct Phase2Outcome {
    /// Original transaction index (matches [`Phase2WorkItem::tx_idx`]).
    pub tx_idx: usize,
    /// `is_valid` flag from the transaction (copied from work item for convenience).
    pub is_valid: bool,
    /// The evaluation result: `Ok(())` = all scripts pass, `Err(msg)` = failure.
    pub result: Result<(), PlutusError>,
    /// Whether ALL inputs resolved at capture time (see
    /// [`Phase2WorkItem::utxo_complete`]) — gates apply-time fatality
    /// (#733 correction 4).
    pub utxo_complete: bool,
}

/// Execute a batch of pre-resolved Phase-2 work items IN PARALLEL via rayon,
/// preserving result order by `tx_idx`.
///
/// The script-decode cache inside `dugite_uplc` is `thread_local` — each rayon
/// worker thread keeps its own cache, which is still correct (byte-exact identical
/// results, slightly less cache reuse across txs). What all of them hold together
/// is bounded there. This is the same semantics as
/// the existing sequential path.
///
/// The returned `Vec<Phase2Outcome>` is sorted by `tx_idx` so that error
/// application in the caller is deterministic regardless of rayon scheduling.
#[cfg(feature = "parallel-verification")]
pub fn run_phase2_parallel(items: Vec<Phase2WorkItem>) -> Vec<Phase2Outcome> {
    use rayon::prelude::*;
    let mut outcomes: Vec<Phase2Outcome> = items
        .into_par_iter()
        .map(|item| {
            let dugite_slot_config = dugite_uplc::phase_two::SlotConfig {
                network_start_unix_seconds: item.slot_config.zero_time / 1_000,
                slot_zero_offset: item.slot_config.zero_slot,
                slot_length_ms: item.slot_config.slot_length,
                safe_zone_horizon_slot: item.slot_config.safe_zone_horizon_slot,
            };
            let result = run_single_phase2_eval(
                item.era,
                &item.tx_cbor,
                &item.utxo_pairs,
                item.cost_models_cbor.as_deref(),
                item.max_ex,
                dugite_slot_config,
                item.protocol_major,
            );
            // Capture EITHER divergence direction for offline reproduction when
            // dumping is enabled: (a) dugite PASSES but on-chain is_valid=false
            // (ValidationTagMismatch, over-permissive CEK), or (b) dugite FAILS
            // but on-chain is_valid=true (over-strict CEK — e.g. the #22 unIData /
            // budget classes). Both are dugite-CEK bugs worth reproducing.
            if (result.is_ok() && !item.is_valid) || (result.is_err() && item.is_valid) {
                maybe_dump_phase2_divergence(&item);
            }
            Phase2Outcome {
                tx_idx: item.tx_idx,
                is_valid: item.is_valid,
                result,
                utxo_complete: item.utxo_complete,
            }
        })
        .collect();
    // Sort by tx_idx so error application order is deterministic.
    outcomes.sort_by_key(|o| o.tx_idx);
    outcomes
}

/// Evaluate one pooled Phase-2 work item into its `(block_idx, outcome)`.
///
/// Pure and self-contained (reads only the borrowed item), so it is safe to run
/// on any rayon worker or sequentially: [`run_phase2_pooled_inner`] does both, the
/// latter when it has no thread pool.
#[cfg(feature = "parallel-verification")]
fn eval_phase2_item(block_idx: usize, item: &Phase2WorkItem) -> (usize, Phase2Outcome) {
    let dugite_slot_config = dugite_uplc::phase_two::SlotConfig {
        network_start_unix_seconds: item.slot_config.zero_time / 1_000,
        slot_zero_offset: item.slot_config.zero_slot,
        slot_length_ms: item.slot_config.slot_length,
        safe_zone_horizon_slot: item.slot_config.safe_zone_horizon_slot,
    };
    let result = run_single_phase2_eval(
        item.era,
        &item.tx_cbor,
        &item.utxo_pairs,
        item.cost_models_cbor.as_deref(),
        item.max_ex,
        dugite_slot_config,
        item.protocol_major,
    );
    if (result.is_ok() && !item.is_valid) || (result.is_err() && item.is_valid) {
        maybe_dump_phase2_divergence(item);
    }
    (
        block_idx,
        Phase2Outcome {
            tx_idx: item.tx_idx,
            is_valid: item.is_valid,
            result,
            utxo_complete: item.utxo_complete,
        },
    )
}

/// Default cap on CONCURRENT Plutus evaluations in the cross-block pooled flush.
///
/// Each in-flight CEK evaluation can hold up to roughly its declared
/// `maxTxExUnits` mem budget worth of live term/environment data (hundreds of MB
/// for a max-budget script), so peak RSS during a pooled flush is
/// ≈ concurrency × per-eval peak. The original pooled path ran ONE rayon batch
/// across EVERY core (`into_par_iter` on the global pool); in a dense-Plutus
/// region that produced an ~11-core × ~1.2 GB ≈ 13.5 GB runaway that froze block
/// apply (the deferral-soak wedge). Capping concurrency bounds peak RSS while
/// still filling several cores. Tunable via `DUGITE_PHASE2_POOL_THREADS`;
/// default = min(cores − 2, this).
#[cfg(feature = "parallel-verification")]
const PHASE2_POOL_DEFAULT_MAX_THREADS: usize = 6;

/// Per-chunk work-item multiple (× pool width). Chunking gives the pooled flush
/// a cancellation checkpoint between chunks and bounds the live outcome buffer,
/// without starving the pool's work-stealing depth.
#[cfg(feature = "parallel-verification")]
const PHASE2_POOL_CHUNK_FACTOR: usize = 4;

/// Resolve the pooled-flush concurrency cap (see [`PHASE2_POOL_DEFAULT_MAX_THREADS`]).
#[cfg(feature = "parallel-verification")]
fn phase2_pool_max_threads() -> usize {
    if let Ok(v) = std::env::var("DUGITE_PHASE2_POOL_THREADS") {
        if let Ok(n) = v.parse::<usize>() {
            if n >= 1 {
                return n;
            }
        }
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    cores
        .saturating_sub(2)
        .clamp(1, PHASE2_POOL_DEFAULT_MAX_THREADS)
}

/// Process-wide bounded rayon pool for the cross-block pooled flush. Built once
/// (its width is fixed by [`phase2_pool_max_threads`] at first use); `None` only
/// if the pool cannot be created (resource exhaustion), in which case the caller
/// runs the chunks sequentially.
#[cfg(feature = "parallel-verification")]
fn phase2_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(phase2_pool_max_threads())
            .thread_name(|i| format!("phase2-pool-{i}"))
            .build()
            .ok()
    })
    .as_ref()
}

/// Cross-block pooled Phase-2 evaluation — the CPU-saturation primitive for
/// bulk sync.
///
/// A single block carries only ~2-3 redeemers on the median preview Conway
/// block, so its `into_par_iter` cannot fill a 12-core host. This concatenates
/// the work items of MANY blocks (all redeemers fan across the pool at once),
/// then regroups the outcomes back per input block, preserving each block's
/// internal `tx_idx` ordering.
///
/// **Memory-bounded.** Rather than fanning every redeemer across the global
/// rayon pool at once (which produced the deferral-soak RSS runaway), this runs
/// on a dedicated pool capped at [`phase2_pool_max_threads`] and processes the
/// flattened items in chunks, so peak concurrent CEK memory stays bounded.
///
/// `batches[i]` are block `i`'s [`Phase2WorkItem`]s (from
/// [`crate::state::LedgerState::apply_block_defer_phase2`]); the returned
/// `Vec<Vec<Phase2Outcome>>` is aligned 1:1 with `batches` and each inner vec is
/// sorted by `tx_idx`, so feeding `result[i]` to
/// [`crate::state::apply_phase2_outcomes`] with block `i` reproduces the exact
/// per-block fatality decision the serial path would make.
#[cfg(feature = "parallel-verification")]
pub fn run_phase2_parallel_pooled(batches: Vec<Vec<Phase2WorkItem>>) -> Vec<Vec<Phase2Outcome>> {
    // Never-cancel: the offline / bench path always runs to completion.
    run_phase2_pooled_inner(batches, &|| false)
        .expect("pooled phase-2 eval cannot be cancelled with a never-cancel token")
}

/// Cancellable + memory-bounded variant for the live deferral flush.
///
/// Returns `None` if `cancel()` observed `true` between chunks (shutdown in
/// progress) before all items were evaluated — the caller MUST treat the window
/// as NOT confirmed (roll back / retry) and never apply a partial result. On
/// success returns per-block outcomes aligned 1:1 with `batches`.
#[cfg(feature = "parallel-verification")]
pub fn run_phase2_parallel_pooled_cancellable(
    batches: Vec<Vec<Phase2WorkItem>>,
    cancel: &dyn Fn() -> bool,
) -> Option<Vec<Vec<Phase2Outcome>>> {
    run_phase2_pooled_inner(batches, cancel)
}

#[cfg(feature = "parallel-verification")]
fn run_phase2_pooled_inner(
    batches: Vec<Vec<Phase2WorkItem>>,
    cancel: &dyn Fn() -> bool,
) -> Option<Vec<Vec<Phase2Outcome>>> {
    use rayon::prelude::*;

    let n_blocks = batches.len();

    // Flatten to (block_idx, item) so every redeemer is a single work unit.
    // Consume `batches` by value (move, no clone) since items are self-contained.
    let mut flat: Vec<(usize, Phase2WorkItem)> = Vec::new();
    for (block_idx, items) in batches.into_iter().enumerate() {
        for item in items {
            flat.push((block_idx, item));
        }
    }

    let pool = phase2_pool();
    let chunk_items = phase2_pool_max_threads()
        .saturating_mul(PHASE2_POOL_CHUNK_FACTOR)
        .max(1);

    // Process in bounded chunks: a cancellation checkpoint between chunks (one
    // chunk = bounded latency) and a bounded live outcome buffer. Concurrency
    // within a chunk is capped by the dedicated pool, which is what bounds RSS.
    let mut tagged: Vec<(usize, Phase2Outcome)> = Vec::with_capacity(flat.len());
    let mut start = 0usize;
    while start < flat.len() {
        if cancel() {
            return None;
        }
        let end = (start + chunk_items).min(flat.len());
        let chunk = &flat[start..end];
        let mut chunk_out: Vec<(usize, Phase2Outcome)> = match pool {
            Some(p) => p.install(|| {
                chunk
                    .par_iter()
                    .map(|(block_idx, item)| eval_phase2_item(*block_idx, item))
                    .collect()
            }),
            // Pool unavailable (build failed): sequential, still cancellable
            // per chunk.
            None => chunk
                .iter()
                .map(|(block_idx, item)| eval_phase2_item(*block_idx, item))
                .collect(),
        };
        tagged.append(&mut chunk_out);
        start = end;
    }

    // Regroup by block index, one inner vec per input block, sorted by
    // (block_idx, tx_idx) so each block's outcomes land in tx order — identical
    // to run_phase2_parallel's per-block sort_by_key(tx_idx).
    let mut grouped: Vec<Vec<Phase2Outcome>> = (0..n_blocks).map(|_| Vec::new()).collect();
    tagged.sort_by_key(|(block_idx, o)| (*block_idx, o.tx_idx));
    for (block_idx, outcome) in tagged {
        grouped[block_idx].push(outcome);
    }
    Some(grouped)
}

/// Sequential fallback (feature gate off).
#[cfg(not(feature = "parallel-verification"))]
pub fn run_phase2_parallel_pooled(batches: Vec<Vec<Phase2WorkItem>>) -> Vec<Vec<Phase2Outcome>> {
    batches.into_iter().map(run_phase2_parallel).collect()
}

/// Cancellable sequential fallback (feature gate off).
#[cfg(not(feature = "parallel-verification"))]
pub fn run_phase2_parallel_pooled_cancellable(
    batches: Vec<Vec<Phase2WorkItem>>,
    cancel: &dyn Fn() -> bool,
) -> Option<Vec<Vec<Phase2Outcome>>> {
    let mut grouped: Vec<Vec<Phase2Outcome>> = Vec::with_capacity(batches.len());
    for items in batches {
        if cancel() {
            return None;
        }
        grouped.push(run_phase2_parallel(items));
    }
    Some(grouped)
}

/// Sequential fallback (feature gate off).
#[cfg(not(feature = "parallel-verification"))]
pub fn run_phase2_parallel(items: Vec<Phase2WorkItem>) -> Vec<Phase2Outcome> {
    let mut outcomes: Vec<Phase2Outcome> = items
        .into_iter()
        .map(|item| {
            let dugite_slot_config = dugite_uplc::phase_two::SlotConfig {
                network_start_unix_seconds: item.slot_config.zero_time / 1_000,
                slot_zero_offset: item.slot_config.zero_slot,
                slot_length_ms: item.slot_config.slot_length,
                safe_zone_horizon_slot: item.slot_config.safe_zone_horizon_slot,
            };
            let result = run_single_phase2_eval(
                item.era,
                &item.tx_cbor,
                &item.utxo_pairs,
                item.cost_models_cbor.as_deref(),
                item.max_ex,
                dugite_slot_config,
                item.protocol_major,
            );
            if (result.is_ok() && !item.is_valid) || (result.is_err() && item.is_valid) {
                maybe_dump_phase2_divergence(&item);
            }
            Phase2Outcome {
                tx_idx: item.tx_idx,
                is_valid: item.is_valid,
                result,
                utxo_complete: item.utxo_complete,
            }
        })
        .collect();
    outcomes.sort_by_key(|o| o.tx_idx);
    outcomes
}

/// Core single-tx Phase-2 evaluation — operates on pre-resolved CBOR bytes.
///
/// Shared by both `evaluate_plutus_scripts` (sequential path) and
/// `run_phase2_parallel` (deferred-parallel path).  Wrapped in `catch_unwind`
/// as defense-in-depth against adversarial Plutus scripts.
fn run_single_phase2_eval(
    era: dugite_primitives::era::Era,
    tx_cbor: &[u8],
    utxo_pairs: &[(Vec<u8>, Vec<u8>)],
    cost_models_cbor: Option<&[u8]>,
    max_tx_ex_units: (u64, u64),
    slot_config: dugite_uplc::phase_two::SlotConfig,
    protocol_major: u32,
) -> Result<(), PlutusError> {
    let eval_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dugite_uplc::phase_two::eval_phase_two_raw_for_era(
            Some(era),
            tx_cbor,
            utxo_pairs,
            cost_models_cbor,
            max_tx_ex_units,
            slot_config,
            protocol_major,
            false, // run_phase_one = false
            &mut (),
        )
    }));
    let eval_result = match eval_outcome {
        Ok(r) => r,
        Err(payload) => {
            let msg = panic_payload_to_string(&payload);
            // Reject-by-default at ADMISSION: a panic on adversarial input
            // is not a legitimate script failure, so it must never
            // legitimise is_valid=false (#734). Distinct from CollectError
            // so the APPLY path stays warn-and-trust — a Haskell-validated
            // chain can contain scripts that panic dugite's CEK (#733
            // correction 3).
            return Err(PlutusError::EvalPanic(format!(
                "dugite-uplc panic on malformed script: {msg}"
            )));
        }
    };
    match eval_result {
        Ok(results) => {
            for r in &results {
                trace!(
                    cpu = r.consumed.cpu,
                    mem = r.consumed.mem,
                    "Plutus script passed (parallel)"
                );
            }
            Ok(())
        }
        Err(dugite_uplc::phase_two::PhaseTwoError::ByronTxOutInContext(source)) => {
            Err(PlutusError::ByronTxOutInContext(source))
        }
        Err(dugite_uplc::phase_two::PhaseTwoError::Context(c)) => Err(PlutusError::ContextError(c)),
        Err(dugite_uplc::phase_two::PhaseTwoError::TimeTranslationPastHorizon {
            slot,
            horizon,
        }) => Err(PlutusError::ContextError(
            dugite_uplc::phase_two::ContextError::TimeTranslationPastHorizon { slot, horizon },
        )),
        Err(e) => {
            let error_msg = match &e {
                dugite_uplc::phase_two::PhaseTwoError::ScriptEvaluationFailedWithLogs {
                    error,
                    logs,
                } => {
                    let joined = logs
                        .iter()
                        .map(|s| format!("[{s}]"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("eval_phase_two_raw error: {error}; Trace logs: {joined}")
                }
                _ => format!("eval_phase_two_raw error: {e}"),
            };
            // Partition per the Haskell phase-2 semantics: genuine script
            // evaluation failures (`evalScripts` → Fails) keep EvalFailed;
            // collection/context errors (`CollectErrors`: decode, missing
            // script/datum, past-horizon time translation) become
            // CollectError and reject regardless of is_valid (#733/#734).
            Err(classify_phase_two_error(&e, error_msg))
        }
    }
}

/// Map a phase-2 evaluator error to its ledger class.
///
/// A [`dugite_uplc::UplcError::Internal`] (a bug in dugite-uplc, documented as
/// unreachable from adversarial input) is NOT a verdict on the script, even
/// though `run_cek` wraps it as a script-evaluation failure: it is an
/// `EvalPanic`, the same class as a caught CEK panic. At apply it is logged and
/// the tag is trusted (counting it as a failure would halt on an `is_valid=true`
/// tx and silently "agree" with an `is_valid=false` one); at admission it
/// rejects both polarities.
pub(crate) fn classify_phase_two_error(
    e: &dugite_uplc::phase_two::PhaseTwoError,
    error_msg: String,
) -> PlutusError {
    if e.is_internal_bug() {
        PlutusError::EvalPanic(format!("dugite-uplc internal error: {error_msg}"))
    } else if e.is_script_evaluation_failure() {
        PlutusError::EvalFailed(error_msg)
    } else {
        PlutusError::CollectError(error_msg)
    }
}

/// Evaluate Plutus scripts in a transaction using the uplc CEK machine
///
/// `max_tx_ex_units` is `(cpu_steps, mem_units)` — this matches the uplc
/// `eval_phase_two_raw` convention where `.0 = cpu` and `.1 = mem`.
/// Callers must ensure they pass `(ExUnits.steps, ExUnits.mem)` in that order;
/// swapping the two produces a 700x too-small CPU ceiling and causes false failures.
///
/// Returns Ok(()) if all scripts pass, or Err with details of failure.
pub fn evaluate_plutus_scripts(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    cost_models_cbor: Option<&[u8]>,
    max_tx_ex_units: (u64, u64),
    slot_config: &SlotConfig,
    protocol_major: u32,
) -> Result<(), PlutusError> {
    // Use the original wire bytes when available — that path preserves the
    // exact TxId of network-submitted transactions (which is the hash of the
    // bytes we received, not of any re-encoding).
    //
    // For locally-built transactions (mempool, tests, anything that hasn't
    // round-tripped through CBOR yet) we re-encode deterministically here.
    // This is safe because:
    //   - `eval_phase_two_raw` only uses the raw bytes to *decode* into a
    //     `MintedTx`; it does not hash them itself.
    //   - The `TxInfo.id` field that Plutus scripts observe is
    //     `KeepRaw::original_hash()` of the body bytes, which becomes the
    //     hash of our re-encoding — matching whatever the caller will treat
    //     as this tx's hash, since they have not yet committed to one.
    //   - `encode_transaction_body_for_era` sorts set fields lexicographically
    //     (Conway tag 258), so redeemer pointer indices into `inputs`,
    //     `mint`, etc. resolve to the same positions the evaluator computes.
    //   - `encode_witness_set_for_era` emits Conway map-format redeemers,
    //     matching `compute_script_data_hash` so script integrity stays
    //     consistent.
    //
    // Reference: see the in-house `KeepRaw<TransactionBody>` and Haskell
    // `MemoBytes`/`SafeHash` — both capture original CBOR on decode and hash
    // those exact bytes for the TxId.
    let owned_cbor: Vec<u8>;
    let tx_cbor: &[u8] = match tx.raw_cbor.as_ref() {
        Some(bytes) => bytes.as_slice(),
        None => {
            owned_cbor = reassemble_phase_two_tx_cbor(tx);
            &owned_cbor
        }
    };

    // Build resolved UTxO pairs (input CBOR, output CBOR)
    let mut utxo_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();

    // Collect all inputs that need resolution: regular inputs + reference inputs
    let all_inputs = tx.body.inputs.iter().chain(tx.body.reference_inputs.iter());

    for input in all_inputs {
        if let Some(output) = utxo_set.lookup(input) {
            let output_cbor = match &output.raw_cbor {
                Some(cbor) => cbor.clone(),
                None => {
                    // raw_cbor is None when the UTxO was round-tripped through
                    // the LSM store (serde(skip) on raw_cbor). Re-encode the
                    // output from its parsed fields.
                    dugite_serialization::encode_transaction_output(&output)
                }
            };
            let input_cbor = encode_input_cbor(input);
            utxo_pairs.push((input_cbor, output_cbor));
        }
    }

    // Also resolve collateral inputs
    for col_input in &tx.body.collateral {
        if let Some(output) = utxo_set.lookup(col_input) {
            let output_cbor = match &output.raw_cbor {
                Some(cbor) => cbor.clone(),
                None => dugite_serialization::encode_transaction_output(&output),
            };
            let input_cbor = encode_input_cbor(col_input);
            utxo_pairs.push((input_cbor, output_cbor));
        }
    }

    debug!(
        tx_hash = %tx.hash.to_hex(),
        utxo_count = utxo_pairs.len(),
        redeemer_count = tx.witness_set.redeemers.len(),
        "Evaluating Plutus scripts"
    );

    let dugite_slot_config = dugite_uplc::phase_two::SlotConfig {
        network_start_unix_seconds: slot_config.zero_time / 1_000,
        slot_zero_offset: slot_config.zero_slot,
        slot_length_ms: slot_config.slot_length,
        safe_zone_horizon_slot: slot_config.safe_zone_horizon_slot,
    };
    let result = run_single_phase2_eval(
        tx.era,
        tx_cbor,
        &utxo_pairs,
        cost_models_cbor,
        max_tx_ex_units,
        dugite_slot_config,
        protocol_major,
    );
    if let Err(ref e) = result {
        debug!(
            tx_hash = %tx.hash.to_hex(),
            error = %e,
            "Plutus evaluation error"
        );
    }
    result
}

/// Per-redeemer report extracted from a Phase-2 evaluation. Mirrors
/// `dugite_uplc::phase_two::RedeemerResult` but lives in `dugite-ledger`
/// so callers don't need to depend on the UPLC crate directly.
#[derive(Debug, Clone)]
pub struct RedeemerReport {
    pub tag: dugite_primitives::transaction::RedeemerTag,
    pub index: u32,
    pub ex_units_cpu: u64,
    pub ex_units_mem: u64,
    pub logs: Vec<String>,
}

/// Run Phase-2 evaluation and surface per-redeemer reports.
///
/// Same semantics as [`evaluate_plutus_scripts`] (declared-budget
/// enforcement, slot-config translation, panic-safe). The only
/// difference is that this variant exposes the typed
/// `dugite_uplc::phase_two::RedeemerResult` list back to the caller so
/// `SubmitService.EvalTx` can populate per-redeemer
/// `ex_units` / `traces` / `errors` fields on the wire.
pub fn evaluate_plutus_scripts_with_reports(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    cost_models_cbor: Option<&[u8]>,
    max_tx_ex_units: (u64, u64),
    slot_config: &SlotConfig,
    protocol_major: u32,
) -> Result<Vec<RedeemerReport>, PlutusError> {
    let owned_cbor: Vec<u8>;
    let tx_cbor: &[u8] = match tx.raw_cbor.as_ref() {
        Some(bytes) => bytes.as_slice(),
        None => {
            owned_cbor = reassemble_phase_two_tx_cbor(tx);
            &owned_cbor
        }
    };

    let mut utxo_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let all_inputs = tx.body.inputs.iter().chain(tx.body.reference_inputs.iter());
    for input in all_inputs {
        if let Some(output) = utxo_set.lookup(input) {
            let output_cbor = match &output.raw_cbor {
                Some(cbor) => cbor.clone(),
                None => dugite_serialization::encode_transaction_output(&output),
            };
            utxo_pairs.push((encode_input_cbor(input), output_cbor));
        }
    }
    for col_input in &tx.body.collateral {
        if let Some(output) = utxo_set.lookup(col_input) {
            let output_cbor = match &output.raw_cbor {
                Some(cbor) => cbor.clone(),
                None => dugite_serialization::encode_transaction_output(&output),
            };
            utxo_pairs.push((encode_input_cbor(col_input), output_cbor));
        }
    }

    let dugite_slot_config = dugite_uplc::phase_two::SlotConfig {
        network_start_unix_seconds: slot_config.zero_time / 1_000,
        slot_zero_offset: slot_config.zero_slot,
        slot_length_ms: slot_config.slot_length,
        // Plumb the safe-zone horizon into the inner evaluator so its
        // `slot_to_posix_ms` rejects past-horizon validity bounds with
        // `TimeTranslationPastHorizon`. When the caller leaves the field
        // unset (tests, legacy on-disk SlotConfig), the evaluator falls
        // back to its pre-fix unbounded semantics.
        safe_zone_horizon_slot: slot_config.safe_zone_horizon_slot,
    };
    let eval_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dugite_uplc::phase_two::eval_phase_two_raw_for_era(
            Some(tx.era),
            tx_cbor,
            &utxo_pairs,
            cost_models_cbor,
            max_tx_ex_units,
            dugite_slot_config,
            protocol_major,
            false,
            &mut (),
        )
    }));
    let results = match eval_outcome {
        Ok(Ok(r)) => r,
        Ok(Err(dugite_uplc::phase_two::PhaseTwoError::ByronTxOutInContext(source))) => {
            return Err(PlutusError::ByronTxOutInContext(source));
        }
        Ok(Err(dugite_uplc::phase_two::PhaseTwoError::Context(c))) => {
            return Err(PlutusError::ContextError(c));
        }
        Ok(Err(dugite_uplc::phase_two::PhaseTwoError::TimeTranslationPastHorizon {
            slot,
            horizon,
        })) => {
            return Err(PlutusError::ContextError(
                dugite_uplc::phase_two::ContextError::TimeTranslationPastHorizon { slot, horizon },
            ));
        }
        Ok(Err(e)) => {
            // Same partition as `run_single_phase2_eval` (#733/#734).
            let msg = format!("eval_phase_two_raw error: {e}");
            return Err(if e.is_script_evaluation_failure() {
                PlutusError::EvalFailed(msg)
            } else {
                PlutusError::CollectError(msg)
            });
        }
        Err(payload) => {
            return Err(PlutusError::CollectError(format!(
                "dugite-uplc panic on malformed script: {}",
                panic_payload_to_string(&payload)
            )));
        }
    };
    Ok(results
        .into_iter()
        .map(|r| RedeemerReport {
            tag: r.tag,
            index: r.index,
            ex_units_cpu: r.consumed.cpu.max(0) as u64,
            ex_units_mem: r.consumed.mem.max(0) as u64,
            logs: r.logs,
        })
        .collect())
}

/// Check if a transaction carries Plutus scripts in its witness set, or any
/// redeemers. Does NOT resolve reference scripts (that needs the UTxO set), so
/// it is only a cheap hint for reporting; validation does not use it.
pub fn has_plutus_scripts(tx: &Transaction) -> bool {
    !tx.witness_set.plutus_v1_scripts.is_empty()
        || !tx.witness_set.plutus_v2_scripts.is_empty()
        || !tx.witness_set.plutus_v3_scripts.is_empty()
        || !tx.witness_set.redeemers.is_empty()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;

    fn hexd(s: &str) -> Vec<u8> {
        let s = s.trim();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Phase-2 must be fed the ORIGINAL tx wire bytes, not a re-encode. Real
    /// mainnet Alonzo tx 3cb59645… carries a witness datum encoded in the
    /// general `Constr` form (CBOR tag 102) whose hash is `a44f0b1a…`. When the
    /// tx is round-tripped through `encode_transaction` (the old fallback) that
    /// datum is canonicalised to tag 121, its hash changes, and phase-2 datum
    /// resolution fails ("datum not found"). `reassemble_phase_two_tx_cbor` must
    /// preserve the original bytes via `raw_body_cbor`/`raw_witness_cbor` so the
    /// datum hash survives.
    #[test]
    fn reassemble_phase_two_preserves_noncanonical_datum() {
        let needed = "a44f0b1a7efd4d212e5dad5bcff2050be0e309840bfafc3b716aac7bc48e9ab7";
        let tx_cbor = hexd(include_str!("../test_data/phase2_datum_tag102_tx.hex"));
        // Decode standalone; the decoder captures raw_body_cbor + raw_witness_cbor.
        let mut tx = dugite_serialization::decode_transaction(6, &tx_cbor).unwrap();
        assert!(tx.raw_body_cbor.is_some() && tx.raw_witness_cbor.is_some());
        // Simulate the live block-apply path where the full raw_cbor is absent.
        tx.raw_cbor = None;

        let datum_present = |cbor: &[u8]| -> bool {
            let tx2 = dugite_serialization::decode_transaction(6, cbor).unwrap();
            let raw = tx2
                .witness_set
                .raw_plutus_data_cbor
                .expect("plutus_data present");
            dugite_serialization::plutus_data_element_spans(&raw)
                .unwrap()
                .iter()
                .any(|s| dugite_primitives::hash::blake2b_256(s).to_hex() == needed)
        };

        // The fix: reassembly from original body+witness preserves the datum.
        assert!(
            datum_present(&reassemble_phase_two_tx_cbor(&tx)),
            "reassembled tx must preserve the tag-102 datum hash"
        );
        // The bug it replaces: a full re-encode canonicalises and loses it.
        assert!(
            !datum_present(&dugite_serialization::encode_transaction(&tx)),
            "encode_transaction must mangle the non-canonical datum (proves the bug)"
        );
    }

    /// The memory-bounded + chunked pooled flush must be byte-for-byte
    /// equivalent to the established per-block sequential-parallel path: each
    /// item's evaluation is independent, and the regroup re-sorts by
    /// `(block_idx, tx_idx)`, so the dedicated capped pool + chunking changes
    /// only WHEN/WHERE an eval runs, never its outcome. This pins that invariant
    /// (the deferral byte-exactness guarantee) and the cancellation contract.
    #[test]
    fn pooled_phase2_equals_sequential_reference_and_honours_cancel() {
        let tx_cbor = hexd(include_str!("../test_data/phase2_datum_tag102_tx.hex"));
        let mk_item = |tx_idx: usize, is_valid: bool| Phase2WorkItem {
            tx_idx,
            is_valid,
            tx_cbor: tx_cbor.clone(),
            // No resolved inputs: every eval fails fast + deterministically. We
            // are testing scheduling-invariance, which holds for ANY deterministic
            // per-item function regardless of the Ok/Err verdict.
            utxo_pairs: Vec::new(),
            cost_models_cbor: None,
            max_ex: (10_000_000_000, 14_000_000),
            slot_config: SlotConfig {
                zero_time: 1_596_059_091_000,
                zero_slot: 4_492_800,
                slot_length: 1_000,
                safe_zone_horizon_slot: None,
            },
            protocol_major: 9,
            era: dugite_primitives::era::Era::Conway,
            utxo_complete: false,
        };
        // Fresh blocks each call (Phase2WorkItem is not Clone). Includes an empty
        // block and a block larger than a chunk so flatten/regroup + the chunk
        // boundary are exercised.
        let mk_blocks = || -> Vec<Vec<Phase2WorkItem>> {
            vec![
                vec![mk_item(0, true), mk_item(1, false)],
                Vec::new(),
                vec![mk_item(0, true)],
                (0..40).map(|i| mk_item(i, i % 2 == 0)).collect(),
            ]
        };
        let proj = |groups: Vec<Vec<Phase2Outcome>>| -> Vec<Vec<(usize, bool, bool, bool)>> {
            groups
                .into_iter()
                .map(|g| {
                    g.into_iter()
                        .map(|o| (o.tx_idx, o.is_valid, o.result.is_ok(), o.utxo_complete))
                        .collect()
                })
                .collect()
        };

        // Reference: per-block sequential-parallel (the path the pooled flush
        // must reproduce).
        let reference: Vec<Vec<(usize, bool, bool, bool)>> = mk_blocks()
            .into_iter()
            .map(|b| {
                run_phase2_parallel(b)
                    .into_iter()
                    .map(|o| (o.tx_idx, o.is_valid, o.result.is_ok(), o.utxo_complete))
                    .collect()
            })
            .collect();

        // Pooled (memory-bounded, chunked) must align 1:1 and match exactly.
        let pooled = run_phase2_parallel_pooled(mk_blocks());
        assert_eq!(
            pooled.len(),
            4,
            "outcome groups align 1:1 with input blocks"
        );
        assert_eq!(
            proj(pooled),
            reference,
            "pooled outcomes must equal the sequential reference exactly"
        );

        // Cancellable: never-cancel == reference; always-cancel == None (the
        // window is NOT confirmed, never partially applied).
        let never = run_phase2_parallel_pooled_cancellable(mk_blocks(), &|| false)
            .expect("never-cancel returns Some");
        assert_eq!(proj(never), reference, "never-cancel matches the reference");
        assert!(
            run_phase2_parallel_pooled_cancellable(mk_blocks(), &|| true).is_none(),
            "always-cancel returns None so the caller cannot apply a partial window"
        );
    }

    #[test]
    fn test_encode_input_cbor() {
        use dugite_primitives::transaction::TransactionInput;

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xab; 32]),
            index: 1,
        };
        let cbor = encode_input_cbor(&input);
        // Should be a valid CBOR array with 2 elements
        assert!(!cbor.is_empty());
        // First byte should be 0x82 (array of 2)
        assert_eq!(cbor[0], 0x82);
    }

    #[test]
    fn test_slot_config_defaults() {
        let config = SlotConfig::default();
        assert_eq!(config.slot_length, 1_000);
        assert_eq!(config.zero_slot, 4_492_800);

        let preview = SlotConfig::preview();
        assert_eq!(preview.zero_slot, 0);
    }

    #[test]
    fn test_has_plutus_scripts_empty() {
        let tx = Transaction::empty_with_hash(Hash32::ZERO);
        assert!(!has_plutus_scripts(&tx));
    }

    #[test]
    fn test_has_plutus_scripts_with_redeemers() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::transaction::{ExUnits, PlutusData, Redeemer, RedeemerTag};

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
            ex_units: ExUnits {
                mem: 100,
                steps: 100,
            },
        });
        assert!(has_plutus_scripts(&tx));
    }

    #[test]
    fn test_evaluate_missing_cbor_falls_back_to_re_encoding() {
        // Locally-built tx (raw_cbor = None) with no redeemers must succeed:
        // the evaluator re-encodes the in-memory `Transaction` deterministically
        // and the empty witness set produces zero redeemers to evaluate.
        let tx = Transaction::empty_with_hash(Hash32::ZERO);
        assert!(tx.raw_cbor.is_none(), "precondition: locally-built tx");
        let utxo_set = UtxoSet::new();
        let slot_config = SlotConfig::default();

        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (10_000_000, 10_000_000),
            &slot_config,
            9,
        );
        assert!(
            result.is_ok(),
            "Evaluator must accept a locally-built tx via the re-encode fallback: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // Plutus V1/V2/V3 script execution test vectors
    //
    // These tests verify the behaviour of `evaluate_plutus_scripts` using
    // minimal hand-crafted UPLC programs:
    //
    // - always-succeeds: a Plutus V2 spending validator that immediately
    //   returns Unit regardless of datum, redeemer, or script context.
    // - always-fails:    a program whose body is the UPLC error term; any
    //   execution attempt terminates with a machine error.
    // - budget exhaustion: declared ExUnits well below the actual cost,
    //   verifying the CPU budget enforcement logic.
    //
    // Script bytecode is derived directly from the UPLC AST (via the uplc
    // parser → DeBruijn conversion → flat-encoded CBOR), so there is no
    // dependency on external compiled artefacts or pre-baked hex vectors.
    //
    // The full Conway-era CBOR transaction used as `raw_cbor` is assembled
    // manually using `minicbor::Encoder`.  Since `evaluate_plutus_scripts`
    // calls `eval_phase_two_raw` with `run_phase_one = false`, the
    // script_data_hash field in the body is intentionally omitted; the legacy decoder
    // will parse the transaction, but uplc will not re-validate structural
    // rules that our own Phase-1 pass already enforces.
    // -----------------------------------------------------------------------

    /// Build the CBOR bytes for a Plutus script (the format stored in the
    /// transaction witness set).
    ///
    /// A Plutus script in the witness set is `CBOR_bytes(flat_encoded_program)`:
    /// `dugite_uplc::Program::to_cbor()` produces exactly this format.
    ///
    /// We map the small set of UPLC source patterns the test suite uses
    /// to direct `dugite_uplc::Program` constructions. The original
    /// implementation parsed a textual `(program …)` via aiken's
    /// `uplc::parser`; dugite-uplc does not ship a textual parser
    /// (production never needs one — scripts arrive as CBOR-flat on
    /// the wire), so tests express the equivalent `Term` AST directly
    /// here.
    fn build_script_cbor(uplc_src: &str) -> Vec<u8> {
        use dugite_uplc::term::{Constant, Term};
        use dugite_uplc::Program;
        use std::rc::Rc;
        let (version, term) = match uplc_src {
            // V1/V2 always-succeeds: 3 lambdas around a Unit constant.
            "(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))" => (
                dugite_uplc::program::Program::version_triple(1, 0, 0),
                Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(
                    Term::Const(Constant::Unit),
                )))))),
            ),
            // V3 always-succeeds: 1 lambda around a Unit constant.
            "(program 1.1.0 (lam _ (con unit ())))" => (
                dugite_uplc::program::Program::version_triple(1, 1, 0),
                Term::Lam(Rc::new(Term::Const(Constant::Unit))),
            ),
            // V2 single-arg "always-succeeds" (used by tests that confirm
            // the V3 Unit-check doesn't bleed into V2 evaluation).
            "(program 1.0.0 (lam _ (con unit ())))" => (
                dugite_uplc::program::Program::version_triple(1, 0, 0),
                Term::Lam(Rc::new(Term::Const(Constant::Unit))),
            ),
            // V3 returns integer 42 — used by tests that verify the V3
            // non-Unit-return rejection path.
            "(program 1.1.0 (lam _ (con integer 42)))" => (
                dugite_uplc::program::Program::version_triple(1, 1, 0),
                Term::Lam(Rc::new(Term::Const(Constant::Integer(42.into())))),
            ),
            // V1/V2 returns integer 42 — used by tests that verify
            // non-Error returns are accepted for V1/V2.
            "(program 1.0.0 (lam _ (lam _ (lam _ (con integer 42)))))" => (
                dugite_uplc::program::Program::version_triple(1, 0, 0),
                Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(
                    Term::Const(Constant::Integer(42.into())),
                )))))),
            ),
            // V3 always-fails.
            "(program 1.1.0 (error))" => (
                dugite_uplc::program::Program::version_triple(1, 1, 0),
                Term::Error,
            ),
            // V1/V2 always-fails.
            "(program 1.0.0 (error))" => (
                dugite_uplc::program::Program::version_triple(1, 0, 0),
                Term::Error,
            ),
            other => panic!("build_script_cbor: unsupported test script: {other:?}"),
        };
        let program = Program { version, term };
        program.to_cbor().expect("CBOR encode failed")
    }

    /// Compute the PlutusV2 script hash for a script in witness-set encoding.
    ///
    /// The hash is `blake2b_224(0x02 || script_cbor_bytes)`, matching the rule
    /// used by `collect_available_script_hashes` and `compute_script_ref_hash`.
    fn script_hash_v2(script_cbor: &[u8]) -> [u8; 28] {
        let mut tagged = Vec::with_capacity(1 + script_cbor.len());
        tagged.push(0x02u8);
        tagged.extend_from_slice(script_cbor);
        *dugite_primitives::hash::blake2b_224(&tagged).as_bytes()
    }

    /// Return CBOR-encoded PlutusV2 cost model bytes for use with
    /// `evaluate_plutus_scripts`.
    ///
    /// These are the standard Vasil (Babbage) era PlutusV2 cost model entries
    /// (178 coefficients), taken verbatim from the uplc integration test suite.
    /// Having a non-None cost model causes `eval_phase_two_raw` to enforce the
    /// declared ExUnits budget via `Program::eval_as(..., Some(initial_budget))`,
    /// instead of silently using an unconstrained `ExBudget::default()`.
    fn vasil_v2_cost_models_cbor() -> Vec<u8> {
        // Standard Vasil (Babbage) era PlutusV2 cost model: 178 entries.
        // Source: uplc-1.1.21 integration test suite (`tx/tests.rs`).
        // Encoded as a CBOR map {1: [i64; 178]}.
        let v2_costs: &[i64] = &[
            205665,
            812,
            1,
            1,
            1000,
            571,
            0,
            1,
            1000,
            24177,
            4,
            1,
            1000,
            32,
            117366,
            10475,
            4,
            23000,
            100,
            23000,
            100,
            23000,
            100,
            23000,
            100,
            23000,
            100,
            23000,
            100,
            100,
            100,
            23000,
            100,
            19537,
            32,
            175354,
            32,
            46417,
            4,
            221973,
            511,
            0,
            1,
            89141,
            32,
            497525,
            14068,
            4,
            2,
            196500,
            453240,
            220,
            0,
            1,
            1,
            1000,
            28662,
            4,
            2,
            245000,
            216773,
            62,
            1,
            1060367,
            12586,
            1,
            208512,
            421,
            1,
            187000,
            1000,
            52998,
            1,
            80436,
            32,
            43249,
            32,
            1000,
            32,
            80556,
            1,
            57667,
            4,
            1000,
            10,
            197145,
            156,
            1,
            197145,
            156,
            1,
            204924,
            473,
            1,
            208896,
            511,
            1,
            52467,
            32,
            64832,
            32,
            65493,
            32,
            22558,
            32,
            16563,
            32,
            76511,
            32,
            196500,
            453240,
            220,
            0,
            1,
            1,
            69522,
            11687,
            0,
            1,
            60091,
            32,
            196500,
            453240,
            220,
            0,
            1,
            1,
            196500,
            453240,
            220,
            0,
            1,
            1,
            1159724,
            392670,
            0,
            2,
            806990,
            30482,
            4,
            1927926,
            82523,
            4,
            265318,
            0,
            4,
            0,
            85931,
            32,
            205665,
            812,
            1,
            1,
            41182,
            32,
            212342,
            32,
            31220,
            32,
            32696,
            32,
            43357,
            32,
            32247,
            32,
            38314,
            32,
            20000000000,
            20000000000,
            9462713,
            1021,
            10,
            20000000000,
            0,
            20000000000,
        ];
        use minicbor::Encoder;
        let mut buf = Vec::with_capacity(2048);
        let mut enc = Encoder::new(&mut buf);
        // map{1: [cost_entries]}  — key 1 = PlutusV2
        enc.map(1).expect("infallible");
        enc.u8(1).expect("infallible");
        enc.array(v2_costs.len() as u64).expect("infallible");
        for &c in v2_costs {
            enc.i64(c).expect("infallible");
        }
        buf
    }

    /// Build a minimal Conway-era CBOR transaction that `eval_phase_two_raw`
    /// can parse.
    ///
    /// The transaction spends one Plutus V2-locked UTxO and carries exactly
    /// one Spend redeemer.  The witness set contains the compiled V2 script.
    ///
    /// # Transaction layout
    ///
    /// ```text
    /// array(4)
    ///   body = map { 0: [input], 1: [output], 2: fee }
    ///   wits = map { 6: [script_cbor], 5: [[tag=0, idx=0, data=Unit, exunits]] }
    ///   is_valid = true
    ///   aux_data = null
    /// ```
    ///
    /// The body omits `script_data_hash` (key 11) because `eval_phase_two_raw`
    /// is called with `run_phase_one = false` and therefore never validates the
    /// integrity hash — our own Phase-1 pass enforces that rule.
    fn build_conway_tx_cbor(
        tx_input_hash: &[u8; 32],
        script_cbor: &[u8],
        ex_units_steps: u64,
        ex_units_mem: u64,
    ) -> Vec<u8> {
        build_conway_tx_cbor_inner(
            tx_input_hash,
            script_cbor,
            ex_units_steps,
            ex_units_mem,
            None,
        )
    }

    /// Like `build_conway_tx_cbor` but with a TTL (body key 3) so the
    /// script context requires validity-interval time translation —
    /// used by the horizon/CollectError partition tests (#733/#734).
    fn build_conway_tx_cbor_with_ttl(
        tx_input_hash: &[u8; 32],
        script_cbor: &[u8],
        ex_units_steps: u64,
        ex_units_mem: u64,
        ttl: u64,
    ) -> Vec<u8> {
        build_conway_tx_cbor_inner(
            tx_input_hash,
            script_cbor,
            ex_units_steps,
            ex_units_mem,
            Some(ttl),
        )
    }

    fn build_conway_tx_cbor_inner(
        tx_input_hash: &[u8; 32],
        script_cbor: &[u8],
        ex_units_steps: u64,
        ex_units_mem: u64,
        ttl: Option<u64>,
    ) -> Vec<u8> {
        // ----------------------------------------------------------------
        // Re-use the same minicbor encoder as the rest of the Plutus module.
        // All writes to Vec<u8> are infallible.
        // ----------------------------------------------------------------
        use minicbor::Encoder;

        let mut buf = Vec::with_capacity(256);
        let mut enc = Encoder::new(&mut buf);

        // Outer array(4): [body, wits, is_valid, null]
        enc.array(4).expect("infallible");

        // ----------------------------------------------------------------
        // [0] Transaction body — map(3): inputs, outputs, fee (+ ttl key 3)
        // ----------------------------------------------------------------
        enc.map(if ttl.is_some() { 4 } else { 3 })
            .expect("infallible");

        // key 0: inputs — a definite array containing one TransactionInput
        // TransactionInput CBOR: array(2) [bytes(32), uint(0)]
        enc.u8(0).expect("infallible");
        enc.array(1).expect("infallible");
        enc.array(2).expect("infallible");
        enc.bytes(tx_input_hash).expect("infallible");
        enc.u8(0).expect("infallible"); // output index

        // key 1: outputs — a definite array containing one PostAlonzo output
        //   PostAlonzo output is a CBOR map: { 0: address_bytes, 1: coin }
        //   Address: enterprise script address (mainnet), header=0x71 || script_hash
        //   We use a dummy output address (script-locked UTxOs live in utxo_set,
        //   but the output recipient can be any valid address).
        enc.u8(1).expect("infallible");
        let recipient_addr: Vec<u8> = {
            // Mainnet enterprise key-locked address (0x61 || 28-byte payment keyhash)
            let mut a = Vec::with_capacity(29);
            a.push(0x61u8); // mainnet enterprise key
            a.extend_from_slice(&[0xBBu8; 28]); // dummy payment key hash
            a
        };
        enc.array(1).expect("infallible");
        enc.map(2).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.bytes(&recipient_addr).expect("infallible");
        enc.u8(1).expect("infallible");
        // Output value: 9 ADA
        enc.u32(9_000_000).expect("infallible");

        // key 2: fee — 1 ADA (not validated in phase-2 mode)
        enc.u8(2).expect("infallible");
        enc.u32(1_000_000).expect("infallible");

        // key 3: ttl (validity-interval upper bound), when requested
        if let Some(t) = ttl {
            enc.u8(3).expect("infallible");
            enc.u64(t).expect("infallible");
        }

        // ----------------------------------------------------------------
        // [1] Witness set — map(2): plutus_v2_scripts (key 6), redeemers (key 5)
        // ----------------------------------------------------------------
        enc.map(2).expect("infallible");

        // key 6: PlutusV2 scripts — plain array(1) [script_cbor_bytes]
        // the in-house decoder accepts a plain array as well as tag(258)+array for NonEmptySet
        enc.u8(6).expect("infallible");
        enc.array(1).expect("infallible");
        enc.bytes(script_cbor).expect("infallible");

        // key 5: redeemers — array(1) [[Spend, 0, Unit, [mem, steps]]]
        // Each redeemer: array(4) [tag, index, data, ex_units]
        // - tag 0 = Spend
        // - index 0 (first input)
        // - data = Unit = d87980 (Constr tag 0 with empty list, CBOR alternate format)
        // - ex_units = array(2) [mem, steps]  (CDDL order: mem first)
        enc.u8(5).expect("infallible");
        enc.array(1).expect("infallible");
        enc.array(4).expect("infallible");
        enc.u8(0).expect("infallible"); // Spend tag
        enc.u8(0).expect("infallible"); // index 0
                                        // PlutusData Unit: tag 121 (0x79 + 0xd8 two-byte tag encoding) with empty array
                                        // CBOR: d8 79 80 — tag(121), array(0)
                                        // minicbor tag API: tag(121).array(0)
        enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
        enc.array(0).expect("infallible");
        enc.array(2).expect("infallible");
        enc.u64(ex_units_mem).expect("infallible");
        enc.u64(ex_units_steps).expect("infallible");

        // ----------------------------------------------------------------
        // [2] is_valid = true
        // ----------------------------------------------------------------
        enc.bool(true).expect("infallible");

        // ----------------------------------------------------------------
        // [3] aux_data = null
        // ----------------------------------------------------------------
        enc.null().expect("infallible");

        buf
    }

    /// Build the UTxO set used in the Plutus evaluation tests.
    ///
    /// Inserts one script-locked UTxO with an inline Unit datum.  The address
    /// is a mainnet enterprise script address constructed from the provided
    /// script hash.
    fn build_script_utxo_set(
        tx_input_hash: &[u8; 32],
        script_hash: &[u8; 28],
    ) -> (UtxoSet, dugite_primitives::transaction::TransactionInput) {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{
            OutputDatum, PlutusData, TransactionInput, TransactionOutput,
        };
        use dugite_primitives::value::Value;

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes(*tx_input_hash),
            index: 0,
        };

        // Mainnet enterprise script address
        let script_cred = Credential::Script(Hash28::from_bytes(*script_hash));
        let address = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: script_cred,
        });

        // Inline Unit datum (Constr 0 [])
        let output = TransactionOutput {
            address,
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::InlineDatum {
                data: PlutusData::Constr(0, vec![]),
                raw_cbor: None,
            },
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        utxo_set.insert(input.clone(), output);
        (utxo_set, input)
    }

    // -----------------------------------------------------------------------
    // Test 1: Always-succeeds Plutus V2 spending validator
    //
    // The program `(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))` is
    // a valid Plutus V2 spending validator that ignores all three arguments
    // (datum, redeemer, script context) and returns Unit.
    //
    // Per Haskell's processLogsAndErrors for PlutusV1/V2: any non-error result
    // is a success — including a Unit constant.
    // -----------------------------------------------------------------------
    #[test]
    fn test_evaluate_always_succeeds_v2() {
        // Build always-succeeds validator: lam _ (lam _ (lam _ (con unit ())))
        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");
        let script_hash = script_hash_v2(&script_cbor);

        // Fixed UTxO input hash for this test
        let tx_input_hash = [0x01u8; 32];

        // Build transaction and UTxO set
        let tx_cbor = build_conway_tx_cbor(
            &tx_input_hash,
            &script_cbor,
            // Budget: generous CPU/mem — script should terminate well within budget
            14_000_000, // steps
            2_000_000,  // mem
        );
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        // Populate the Transaction struct's raw_cbor from the CBOR we built
        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v2_scripts = vec![script_cbor];

        let slot_config = SlotConfig::preview();
        // Budget: (steps, mem) matching the convention in evaluate_plutus_scripts
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None, // no cost models — script is so simple it needs no builtins
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );

        assert!(
            result.is_ok(),
            "Always-succeeds script should pass Phase-2: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // Test 2: Always-fails Plutus V2 script
    //
    // `(program 1.0.0 (error))` — the UPLC error term causes the CEK machine
    // to terminate with an evaluation error.  The caller should receive
    // `PlutusError::EvalFailed`.
    // -----------------------------------------------------------------------
    #[test]
    fn test_evaluate_always_fails_v2() {
        let script_cbor = build_script_cbor("(program 1.0.0 (error))");
        let script_hash = script_hash_v2(&script_cbor);
        let tx_input_hash = [0x02u8; 32];

        let tx_cbor = build_conway_tx_cbor(&tx_input_hash, &script_cbor, 14_000_000, 2_000_000);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v2_scripts = vec![script_cbor];

        let slot_config = SlotConfig::preview();
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );

        // The error term must produce a script failure, not a parse or
        // infrastructure error.
        assert!(
            matches!(result, Err(PlutusError::EvalFailed(_))),
            "Always-fails script should produce EvalFailed: {:?}",
            result
        );
    }

    // -----------------------------------------------------------------------
    // Program-version gate (`plcVersionsAvailableIn`), both is_valid polarities
    //
    // A Plutus V2 always-succeeds validator declaring `(program 1.1.0 ...)` is
    // well-formed at every PV (phase-1 `validScript` never reads the version)
    // but may only RUN from PV11 (`vanRossemPV`). At PV10 cardano-node fails it
    // in `mkTermToEvaluate` — a PHASE-2 failure — so:
    //   * is_valid = true  → rejected (ValidationTagMismatch FailedUnexpectedly)
    //   * is_valid = false → valid; collateral collected
    // `2.0.0` is never available. Driven through the real evaluator
    // (`evaluate_plutus_scripts`), the real phase-1 well-formedness check and
    // the real admission decision (`phase2_admission_error`).
    // -----------------------------------------------------------------------
    fn v2_always_succeeds_with_version(major: u64, minor: u64, patch: u64) -> Vec<u8> {
        use dugite_uplc::term::{Constant, Term};
        use dugite_uplc::Program;
        use std::rc::Rc;
        let program = Program {
            version: dugite_uplc::program::Program::version_triple(major, minor, patch),
            term: Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(
                Term::Const(Constant::Unit),
            )))))),
        };
        program.to_cbor().expect("CBOR encode failed")
    }

    fn eval_v2_script_at(
        script_cbor: &[u8],
        tx_input_hash: [u8; 32],
        pv: u32,
    ) -> Result<(), PlutusError> {
        let script_hash = script_hash_v2(script_cbor);
        let tx_cbor = build_conway_tx_cbor(&tx_input_hash, script_cbor, 14_000_000, 2_000_000);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);
        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v2_scripts = vec![script_cbor.to_vec()];

        // Phase-1 well-formedness (`MalformedScriptWitnesses`) must NOT fire:
        // the declared version is not part of `deserialiseScript`.
        let mut params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = pv as u64;
        let mut phase1 = Vec::new();
        crate::validation::scripts::check_malformed_script_witnesses(&tx, &params, &mut phase1);
        assert!(
            phase1.is_empty(),
            "version must not be a phase-1 failure at PV{pv}: {phase1:?}"
        );

        evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &SlotConfig::preview(),
            pv,
        )
    }

    #[test]
    fn plc_version_not_available_is_phase2_failure_both_polarities() {
        use crate::validation::{phase2_admission_error, ValidationError};

        for (version, pv, input) in [((1, 1, 0), 10, [0x51u8; 32]), ((2, 0, 0), 11, [0x52u8; 32])] {
            let script = v2_always_succeeds_with_version(version.0, version.1, version.2);
            let result = eval_v2_script_at(&script, input, pv);
            assert!(
                matches!(result, Err(PlutusError::EvalFailed(_))),
                "{version:?} as PlutusV2 at PV{pv} must be a script failure, got {result:?}"
            );
            // is_valid = true → rejected as a script failure.
            assert!(
                matches!(
                    phase2_admission_error(true, &result),
                    Some(ValidationError::ScriptFailed(_))
                ),
                "is_valid=true with {version:?} at PV{pv} must be ScriptFailed"
            );
            // is_valid = false → ACCEPTED (the collateral-consuming path).
            assert!(
                phase2_admission_error(false, &result).is_none(),
                "is_valid=false with only a {version:?} script at PV{pv} must be accepted"
            );
        }

        // Controls: the same validator where its version IS available runs and
        // passes, so is_valid=false is the PassedUnexpectedly mismatch.
        for (version, pv, input) in [((1, 0, 0), 10, [0x53u8; 32]), ((1, 1, 0), 11, [0x54u8; 32])] {
            let script = v2_always_succeeds_with_version(version.0, version.1, version.2);
            let result = eval_v2_script_at(&script, input, pv);
            assert!(
                result.is_ok(),
                "{version:?} as PlutusV2 at PV{pv} must pass: {result:?}"
            );
            assert!(phase2_admission_error(true, &result).is_none());
            assert!(matches!(
                phase2_admission_error(false, &result),
                Some(ValidationError::IsValidTagMismatch {
                    declared: false,
                    evaluated: true
                })
            ));
        }
    }

    // -----------------------------------------------------------------------
    // Test 2b: CollectError partition (#733/#734)
    //
    // An ALWAYS-SUCCEEDS script whose tx carries a TTL past the safe-zone
    // horizon must fail with `PlutusError::CollectError` (the Haskell
    // `UtxosFailure (CollectErrors (BadTranslation (TimeTranslationPastHorizon)))`
    // class) — NOT `EvalFailed`.  Conflating the two is what let an
    // `is_valid=false` tx with passing scripts into the mempool (#734) and
    // a Haskell-invalid block onto the dugite chain (#733).
    // -----------------------------------------------------------------------
    #[test]
    fn test_past_horizon_ttl_is_collect_error_not_eval_failed() {
        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");
        let script_hash = script_hash_v2(&script_cbor);
        let tx_input_hash = [0x07u8; 32];

        // TTL far past any horizon we set below.
        let tx_cbor =
            build_conway_tx_cbor_with_ttl(&tx_input_hash, &script_cbor, 14_000_000, 2_000_000, 728);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v2_scripts = vec![script_cbor.clone()];

        // Devnet-shaped horizon: tip=128, safe zone 240, epoch 400 →
        // horizon slot 400 (exclusive).  TTL 728 ≥ 400 → past horizon.
        let mut slot_config = SlotConfig::preview();
        slot_config.safe_zone_horizon_slot = Some(400);
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );
        assert!(
            matches!(
                &result,
                Err(PlutusError::ContextError(
                    dugite_uplc::phase_two::ContextError::TimeTranslationPastHorizon { .. }
                ))
            ) && result.as_ref().is_err_and(|e| e.is_collect_error()),
            "past-horizon TTL must be the typed collect-class context error, got: {result:?}"
        );

        // Same tx with the horizon left unbounded (legacy behavior) must
        // evaluate fine — proving the TTL itself is well-formed and the
        // CollectError above came from the horizon guard.
        slot_config.safe_zone_horizon_slot = None;
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );
        assert!(
            result.is_ok(),
            "same tx within horizon must pass: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // Test 3: Budget exhaustion
    //
    // Supply a budget of (1 step, 1 mem) — far below what even the simplest
    // always-succeeds script requires.  The evaluation must fail because the
    // machine exhausts its CPU budget before completing.
    //
    // This verifies that:
    //   (a) the budget is actually enforced by the uplc evaluator, and
    //   (b) `evaluate_plutus_scripts` surfaces budget errors as EvalFailed
    //       rather than silently succeeding or panicking.
    //
    // IMPORTANT: budget enforcement only works when cost models are supplied.
    // With `cost_models_cbor = None` the uplc evaluator ignores `initial_budget`
    // and uses an unconstrained `ExBudget::default()`.  Real cost models are
    // required to activate the per-redeemer budget check in
    // `eval_redeemer` / `Program::eval_as(…, Some(budget))`.
    // -----------------------------------------------------------------------
    #[test]
    fn test_evaluate_budget_exhaustion() {
        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");
        let script_hash = script_hash_v2(&script_cbor);
        let tx_input_hash = [0x03u8; 32];

        // Declare 1 step / 1 mem in the redeemer (so the tx encodes minimal
        // declared budget).  The actual budget limit passed to the evaluator
        // is controlled by the `max_tx_ex_units` argument, NOT the redeemer's
        // ex_units field — but we keep them consistent here for realism.
        let tx_cbor = build_conway_tx_cbor(&tx_input_hash, &script_cbor, 1, 1);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v2_scripts = vec![script_cbor];

        let slot_config = SlotConfig::preview();

        // Supply real cost models so the evaluator enforces the budget cap.
        let cost_models = vasil_v2_cost_models_cbor();

        // Pass an impossibly small budget to the evaluator (1 step, 1 mem).
        let result =
            evaluate_plutus_scripts(&tx, &utxo_set, Some(&cost_models), (1, 1), &slot_config, 9);

        assert!(
            result.is_err(),
            "Evaluation with budget (1, 1) must fail; got Ok"
        );
        // The failure should be reported as EvalFailed (machine-level budget
        // exhaustion), not as a missing-CBOR or infrastructure error.
        assert!(
            matches!(result, Err(PlutusError::EvalFailed(_))),
            "Budget exhaustion should produce EvalFailed: {:?}",
            result
        );
    }

    // -----------------------------------------------------------------------
    // Regression test for #450: adversarial malformed Plutus witness scripts.
    //
    // Both the legacy CBOR codec's flat decoder and aiken-lang/uplc have known panics
    // on malformed input (the legacy CBOR codec/src/flat/decode/decoder.rs unwrap,
    // uplc/src/tx.rs:194 unwrap on Err(EndOfInput)). Without the catch_unwind
    // guard added in `evaluate_plutus_scripts`, a peer-supplied script bundled
    // in a gossiped transaction could panic the node — a remote DoS over
    // TxSubmission2 / N2C.
    //
    // This test feeds each of the three saved fuzz crash artifacts
    // (`fuzz/artifacts/fuzz_plutus_script_decode/crash-*`) as the witness-set
    // Plutus V2 script bytes and asserts that the call returns an `Err` —
    // crucially WITHOUT panicking. Any future regression in the catch_unwind
    // guard (e.g. an accidental switch back to `panic = "abort"` or removal
    // of `std::panic::catch_unwind` in plutus.rs) will surface here as a
    // process abort during `cargo test`.
    // -----------------------------------------------------------------------
    #[test]
    fn test_evaluate_rejects_malformed_witness_script_without_panic() {
        // Inline copies of the fuzz crash artifacts. Keeping them inline (vs.
        // reading the files at test time) makes the regression self-contained
        // and survives pruning of the fuzz/ artifacts directory.
        let adversarial_scripts: &[&[u8]] = &[
            // crash-289a373b…  (2 bytes)
            &[0xd6, 0xec],
            // crash-9daa5ea5…  (2 bytes)
            &[0x0a, 0x79],
            // crash-82fab4ff…  (14 bytes)
            &[
                0x21, 0x06, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            ],
            // crash-a4a22152…  (12 bytes)
            &[
                0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            ],
        ];

        let slot_config = SlotConfig::preview();

        for (i, malformed) in adversarial_scripts.iter().enumerate() {
            let script_cbor = malformed.to_vec();
            let script_hash = script_hash_v2(&script_cbor);
            let tx_input_hash = [(0xa0 + i as u8); 32];

            // The tx body references this script via the spending UTxO. The
            // tx_cbor produced by build_conway_tx_cbor embeds the malformed
            // bytes verbatim in the witness set (key 3 = plutus_v2_script),
            // which is exactly the path through `eval_phase_two_raw` →
            // `Program::<DeBruijn>::from_cbor` → the legacy CBOR codec flat decoder
            // that historically panicked.
            let tx_cbor = build_conway_tx_cbor(&tx_input_hash, &script_cbor, 14_000_000, 2_000_000);
            let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

            let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
            tx.raw_cbor = Some(tx_cbor);
            tx.body.inputs = vec![input];
            tx.witness_set.plutus_v2_scripts = vec![script_cbor];

            // The expectation is "does not panic AND returns Err". We do not
            // pin the exact PlutusError variant because malformed input may
            // surface as either:
            //   - EvalFailed       (panic intercepted by catch_unwind)
            //   - MissingScriptData / ScriptDecode / CborDecode (caught earlier
            //     by our own phase-1 plumbing before reaching the evaluator)
            let result = evaluate_plutus_scripts(
                &tx,
                &utxo_set,
                None,
                (14_000_000, 2_000_000),
                &slot_config,
                9,
            );

            assert!(
                result.is_err(),
                "Adversarial script #{i} ({} bytes) must be rejected, got Ok: {:?}",
                malformed.len(),
                result
            );
        }
    }

    // -----------------------------------------------------------------------
    // Test 4: Always-succeeds Plutus V1 spending validator
    //
    // PlutusV1 scripts follow the same success rule as V2: any non-error
    // result is accepted.  The only difference in our evaluation path is the
    // script version tag (0x01 vs 0x02) which determines the TxInfo version
    // passed to the script.
    //
    // For a PlutusV1 validator the witness set key is 3 (plutus_v1_script).
    // We verify the corresponding V1 code path in evaluate_plutus_scripts.
    //
    // NOTE: PlutusV1 does NOT support inline datums (the inline datum feature
    // was introduced in Babbage/PlutusV2).  The spending UTxO must carry a
    // datum hash, with the corresponding datum placed in the witness set
    // (key 4 = plutus_data).
    // -----------------------------------------------------------------------
    #[test]
    fn test_evaluate_always_succeeds_v1() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{
            OutputDatum, PlutusData, TransactionInput, TransactionOutput,
        };
        use dugite_primitives::value::Value;

        // Build always-succeeds V1 validator
        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");

        // V1 script hash: blake2b_224(0x01 || script_bytes)
        let v1_script_hash: [u8; 28] = {
            let mut tagged = Vec::with_capacity(1 + script_cbor.len());
            tagged.push(0x01u8);
            tagged.extend_from_slice(&script_cbor);
            *dugite_primitives::hash::blake2b_224(&tagged).as_bytes()
        };

        let tx_input_hash = [0x04u8; 32];

        // PlutusV1 requires a datum hash in the UTxO output (not inline datum).
        // The datum itself is placed in the witness set.
        // Datum: Unit = Constr 0 []
        // Datum CBOR: d87980 (tag 121, empty array)
        let datum_cbor: Vec<u8> = {
            use minicbor::Encoder;
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
            enc.array(0).expect("infallible");
            buf
        };
        let datum_hash: [u8; 32] = *dugite_primitives::hash::blake2b_256(&datum_cbor).as_bytes();

        // Build UTxO with datum hash (not inline)
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes(tx_input_hash),
            index: 0,
        };
        let script_cred = Credential::Script(Hash28::from_bytes(v1_script_hash));
        let address = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: script_cred,
        });
        let output = TransactionOutput {
            address,
            value: Value::lovelace(10_000_000),
            // Datum hash, not inline — required for PlutusV1 compatibility
            datum: OutputDatum::DatumHash(Hash32::from_bytes(datum_hash)),
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        utxo_set.insert(input.clone(), output);

        // Build a Conway CBOR tx with:
        //   - key 3 (V1 scripts) in witness set
        //   - key 4 (plutus_data) with the Unit datum
        //   - key 5 (redeemers) with one Spend redeemer
        let tx_cbor: Vec<u8> = {
            use minicbor::Encoder;
            let mut buf = Vec::with_capacity(512);
            let mut enc = Encoder::new(&mut buf);
            enc.array(4).expect("infallible");

            // Body: inputs, outputs, fee
            enc.map(3).expect("infallible");
            enc.u8(0).expect("infallible"); // inputs key
            enc.array(1).expect("infallible");
            enc.array(2).expect("infallible");
            enc.bytes(&tx_input_hash).expect("infallible");
            enc.u8(0).expect("infallible");
            enc.u8(1).expect("infallible"); // outputs key
            enc.array(1).expect("infallible");
            enc.map(2).expect("infallible");
            enc.u8(0).expect("infallible");
            enc.bytes(&{
                let mut a = vec![0x61u8]; // mainnet enterprise key
                a.extend_from_slice(&[0xBBu8; 28]);
                a
            })
            .expect("infallible");
            enc.u8(1).expect("infallible");
            enc.u32(9_000_000).expect("infallible");
            enc.u8(2).expect("infallible"); // fee key
            enc.u32(1_000_000).expect("infallible");

            // Witness set: V1 scripts (key 3), datums (key 4), redeemers (key 5)
            enc.map(3).expect("infallible");
            enc.u8(3).expect("infallible"); // PlutusV1 scripts
            enc.array(1).expect("infallible");
            enc.bytes(&script_cbor).expect("infallible");
            enc.u8(4).expect("infallible"); // plutus_data (datums)
            enc.array(1).expect("infallible");
            // Encode the datum: Unit = constr 0 []
            enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
            enc.array(0).expect("infallible");
            enc.u8(5).expect("infallible"); // redeemers
            enc.array(1).expect("infallible");
            enc.array(4).expect("infallible");
            enc.u8(0).expect("infallible"); // Spend
            enc.u8(0).expect("infallible"); // index 0
                                            // Redeemer data: Unit
            enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
            enc.array(0).expect("infallible");
            enc.array(2).expect("infallible");
            enc.u64(14_000_000).expect("infallible");
            enc.u64(2_000_000).expect("infallible");

            enc.bool(true).expect("infallible");
            enc.null().expect("infallible");
            buf
        };

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v1_scripts = vec![script_cbor];
        // Provide the datum in the witness set
        tx.witness_set.plutus_data = vec![PlutusData::Constr(0, vec![])];

        let slot_config = SlotConfig::preview();
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );
        assert!(
            result.is_ok(),
            "Always-succeeds V1 script should pass Phase-2: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // Test 5: Script context construction — verify that inputs in the UTxO
    //         set that are NOT referenced by the transaction are NOT resolved,
    //         AND verify that evaluate_plutus_scripts succeeds for a locally-
    //         built (no raw_cbor) transaction with no redeemers — exercising
    //         the deterministic re-encoding fallback.
    //
    // This tests that `evaluate_plutus_scripts` only passes input/output CBOR
    // pairs for inputs that appear in the transaction body (inputs +
    // reference_inputs + collateral), not arbitrary UTxO entries.
    // -----------------------------------------------------------------------
    #[test]
    fn test_evaluate_only_resolves_tx_inputs() {
        use dugite_primitives::address::{Address, ByronAddress};
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        use dugite_primitives::value::Value;

        // Inject extra UTxOs that must NOT be resolved
        let mut utxo_set = UtxoSet::new();
        for i in 1u8..=5 {
            let extra_input = TransactionInput {
                transaction_id: Hash32::from_bytes([i; 32]),
                index: 0,
            };
            let extra_output = TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: Value::lovelace(1_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            };
            utxo_set.insert(extra_input, extra_output);
        }

        // Locally-built transaction with no raw_cbor and no redeemers:
        // evaluate_plutus_scripts must (a) re-encode the tx via the
        // deterministic fallback rather than failing, and (b) succeed
        // without resolving any of the unrelated UTxOs above (the tx body
        // has no inputs, so the resolution loop iterates zero times).
        let tx = Transaction::empty_with_hash(Hash32::ZERO);
        assert!(tx.raw_cbor.is_none(), "precondition: locally-built tx");
        let slot_config = SlotConfig::default();
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (10_000_000, 10_000_000),
            &slot_config,
            9,
        );
        assert!(
            result.is_ok(),
            "Locally-built tx with no redeemers must succeed via the re-encode fallback: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // Test 6: ExUnits comparison — verify the budget tuple convention.
    //
    // `evaluate_plutus_scripts` takes `max_tx_ex_units` as `(steps, mem)`,
    // matching the `uplc::tx::eval_phase_two_raw` convention where `.0 = cpu`
    // and `.1 = mem`.  Passing `(mem, steps)` would produce a 700× too-small
    // CPU ceiling and cause false failures for scripts that use many steps.
    //
    // This test confirms that the correct ordering passes evaluation and the
    // swapped ordering (mem as CPU ceiling) fails budget exhaustion.
    //
    // Budget enforcement requires real cost models (see test 3 notes).
    // -----------------------------------------------------------------------
    #[test]
    fn test_evaluate_exunits_ordering() {
        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");
        let script_hash = script_hash_v2(&script_cbor);
        let tx_input_hash = [0x06u8; 32];

        // The always-succeeds validator (with V2 cost models applied) uses
        // roughly ~7_600_000 CPU steps and ~2_000 mem units on the CEK machine.
        // We choose budget values that are:
        //   - Clearly sufficient when passed in the correct (steps, mem) order.
        //   - Too small for steps when only mem-scale values are used.
        //
        // budget_steps = 14_000_000  (well above ~7.6M actual cost)
        // budget_mem   = 50_000      (well above ~2 000 actual mem)
        let budget_steps: u64 = 14_000_000;
        let budget_mem: u64 = 50_000;

        let cost_models = vasil_v2_cost_models_cbor();

        let tx_cbor = build_conway_tx_cbor(&tx_input_hash, &script_cbor, budget_steps, budget_mem);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor.clone());
        tx.body.inputs = vec![input.clone()];
        tx.witness_set.plutus_v2_scripts = vec![script_cbor.clone()];

        let slot_config = SlotConfig::preview();

        // Correct ordering (steps, mem) must succeed
        let result_correct = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            Some(&cost_models),
            (budget_steps, budget_mem),
            &slot_config,
            9,
        );
        assert!(
            result_correct.is_ok(),
            "Correct (steps, mem) ordering must succeed: {:?}",
            result_correct.err()
        );

        // Now rebuild UTxO set (it was moved) and test with a tiny CPU budget.
        // Budget (1, budget_mem): 1 step is far too small — must fail.
        let (utxo_set2, input2) = build_script_utxo_set(&tx_input_hash, &script_hash);
        let mut tx2 = Transaction::empty_with_hash(Hash32::ZERO);
        tx2.raw_cbor = Some(tx_cbor);
        tx2.body.inputs = vec![input2];
        tx2.witness_set.plutus_v2_scripts = vec![script_cbor];

        let result_exhausted = evaluate_plutus_scripts(
            &tx2,
            &utxo_set2,
            Some(&cost_models),
            (1, budget_mem),
            &slot_config,
            9,
        );
        assert!(
            result_exhausted.is_err(),
            "Tiny steps budget (1) must cause EvalFailed"
        );
    }

    // -----------------------------------------------------------------------
    // (Removed) `decode_redeemer_tag_index` round-trip test
    //
    // The helper was only used to look up the per-redeemer language
    // version after aiken-uplc's `eval_phase_two_raw` returned. The new
    // `dugite_uplc::phase_two::eval_phase_two_raw` resolves the version
    // internally per redeemer, so the helper + this test are obsolete.
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // Test: Cross-validation — always-succeeds V2 with real cost model
    //
    // Verifies that evaluate_plutus_scripts succeeds when supplied with the
    // real Vasil-era PlutusV2 cost model (178 entries).  This validates that
    // our UPLC integration works with production cost model coefficients and
    // that the CostModels CBOR encoding is accepted by the uplc evaluator.
    // -----------------------------------------------------------------------
    #[test]
    fn test_cross_validate_v2_with_real_cost_model() {
        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");
        let script_hash = script_hash_v2(&script_cbor);
        let tx_input_hash = [0x10u8; 32];

        let tx_cbor = build_conway_tx_cbor(&tx_input_hash, &script_cbor, 14_000_000, 2_000_000);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v2_scripts = vec![script_cbor];

        let slot_config = SlotConfig::preview();
        let cost_models = vasil_v2_cost_models_cbor();

        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            Some(&cost_models),
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );

        assert!(
            result.is_ok(),
            "Always-succeeds V2 with real cost model should pass Phase-2: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // Test: Cross-validation — V3 Unit-check with always-succeeds V3 script
    //
    // PlutusV3 requires the script to return exactly Unit (per CIP-1694 /
    // Haskell evaluateScriptRestricting).  This test verifies that:
    //   (a) a V3 script returning Unit passes evaluation
    //   (b) a V3 script returning non-Unit (integer 42) is rejected
    //
    // The V3 script lives in witness set key 7 and uses script hash prefix
    // 0x03.  The per-redeemer V3 check should correctly apply the Unit
    // return-value rule.
    // -----------------------------------------------------------------------

    /// Compute the PlutusV3 script hash (blake2b_224(0x03 || script_cbor_bytes))
    fn script_hash_v3(script_cbor: &[u8]) -> [u8; 28] {
        let mut tagged = Vec::with_capacity(1 + script_cbor.len());
        tagged.push(0x03u8);
        tagged.extend_from_slice(script_cbor);
        *dugite_primitives::hash::blake2b_224(&tagged).as_bytes()
    }

    /// Build a Conway-era CBOR transaction with a PlutusV3 script (key 7).
    fn build_conway_tx_cbor_v3(
        tx_input_hash: &[u8; 32],
        script_cbor: &[u8],
        ex_units_steps: u64,
        ex_units_mem: u64,
    ) -> Vec<u8> {
        use minicbor::Encoder;

        let mut buf = Vec::with_capacity(256);
        let mut enc = Encoder::new(&mut buf);

        enc.array(4).expect("infallible");

        // Body: map(3) {0: [input], 1: [output], 2: fee}
        enc.map(3).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.array(1).expect("infallible");
        enc.array(2).expect("infallible");
        enc.bytes(tx_input_hash).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.u8(1).expect("infallible");
        enc.array(1).expect("infallible");
        enc.map(2).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.bytes(&{
            let mut a = vec![0x61u8];
            a.extend_from_slice(&[0xBBu8; 28]);
            a
        })
        .expect("infallible");
        enc.u8(1).expect("infallible");
        enc.u32(9_000_000).expect("infallible");
        enc.u8(2).expect("infallible");
        enc.u32(1_000_000).expect("infallible");

        // Witness set: map(2) { 5: redeemers, 7: v3_scripts }
        enc.map(2).expect("infallible");

        // key 7: PlutusV3 scripts
        enc.u8(7).expect("infallible");
        enc.array(1).expect("infallible");
        enc.bytes(script_cbor).expect("infallible");

        // key 5: redeemers
        enc.u8(5).expect("infallible");
        enc.array(1).expect("infallible");
        enc.array(4).expect("infallible");
        enc.u8(0).expect("infallible"); // Spend
        enc.u8(0).expect("infallible"); // index 0
        enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
        enc.array(0).expect("infallible"); // Unit redeemer data
        enc.array(2).expect("infallible");
        enc.u64(ex_units_mem).expect("infallible");
        enc.u64(ex_units_steps).expect("infallible");

        enc.bool(true).expect("infallible");
        enc.null().expect("infallible");

        buf
    }

    #[test]
    fn test_cross_validate_v3_unit_return_succeeds() {
        // V3 always-succeeds: returns Unit (the only valid V3 return value)
        // PlutusV3 uses program version 1.1.0 and receives a single merged
        // argument per CIP-0069 (datum + redeemer + context merged into one).
        let script_cbor = build_script_cbor("(program 1.1.0 (lam _ (con unit ())))");
        let script_hash = script_hash_v3(&script_cbor);
        let tx_input_hash = [0x11u8; 32];

        let tx_cbor = build_conway_tx_cbor_v3(&tx_input_hash, &script_cbor, 14_000_000, 2_000_000);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v3_scripts = vec![script_cbor];

        let slot_config = SlotConfig::preview();
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );

        assert!(
            result.is_ok(),
            "V3 script returning Unit should pass Phase-2: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_cross_validate_v3_non_unit_return_fails() {
        // V3 script that returns integer 42 (not Unit) — must be rejected.
        // Single-lambda per CIP-0069 (V3 scripts receive one merged argument).
        let script_cbor = build_script_cbor("(program 1.1.0 (lam _ (con integer 42)))");
        let script_hash = script_hash_v3(&script_cbor);
        let tx_input_hash = [0x12u8; 32];

        let tx_cbor = build_conway_tx_cbor_v3(&tx_input_hash, &script_cbor, 14_000_000, 2_000_000);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v3_scripts = vec![script_cbor];

        let slot_config = SlotConfig::preview();
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );

        assert!(
            matches!(result, Err(PlutusError::EvalFailed(_))),
            "V3 script returning non-Unit must be rejected: {:?}",
            result
        );
    }

    // -----------------------------------------------------------------------
    // shiftByteString / rotateByteString amount type by PV, both is_valid
    // polarities (#1129).
    //
    // plutus 1.72.0.0 `Builtins.hs` L2255-2284: the amount is an `Int` under
    // `ensurableByteString` (variants D/E) and an unbounded `Integer`
    // otherwise; `V3/EvaluationContext.hs` gives PlutusV3 variant C below
    // `vanRossemPV` (11). So at PV10 an amount of 2^128 + 1 is valid (shift:
    // all zeroes, rotate: mod the bit length); at PV11 it fails.
    // -----------------------------------------------------------------------
    fn eval_v3_script_at(
        script_cbor: Vec<u8>,
        tx_input_hash: [u8; 32],
        pv: u32,
    ) -> Result<(), PlutusError> {
        let script_hash = script_hash_v3(&script_cbor);
        let tx_cbor = build_conway_tx_cbor_v3(&tx_input_hash, &script_cbor, 14_000_000, 2_000_000);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);
        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v3_scripts = vec![script_cbor];
        evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &SlotConfig::preview(),
            pv,
        )
    }

    /// A PlutusV3 validator (program 1.0.0) that returns unit iff
    /// `builtin #0102 amount` equals `expected`, and fails otherwise:
    /// `\_ -> force (ifThenElse (equalsByteString (builtin #0102 amount)
    /// expected) (delay ()) (delay error))`.
    fn v3_bitwise_amount_validator(
        builtin: dugite_uplc::term::BuiltinId,
        amount: num_bigint::BigInt,
        expected: &[u8],
    ) -> Vec<u8> {
        bitwise_amount_validator(builtin, &[0x01, 0x02], amount, expected, 1)
    }

    /// A validator taking `arity` arguments (1 for PlutusV3, 3 for a
    /// PlutusV1/V2 spending script) that returns unit iff
    /// `builtin input amount` equals `expected`, and fails otherwise.
    fn bitwise_amount_validator(
        builtin: dugite_uplc::term::BuiltinId,
        input: &[u8],
        amount: num_bigint::BigInt,
        expected: &[u8],
        arity: usize,
    ) -> Vec<u8> {
        use dugite_uplc::term::{BuiltinId, Constant, Term};
        use dugite_uplc::Program;
        use std::rc::Rc;
        let app = |f: Term, x: Term| Term::App(Rc::new(f), Rc::new(x));
        let result = app(
            app(
                Term::Builtin(builtin),
                Term::Const(Constant::ByteString(input.to_vec().into())),
            ),
            Term::Const(Constant::Integer(amount.into())),
        );
        let equal = app(
            app(Term::Builtin(BuiltinId::EqualsByteString), result),
            Term::Const(Constant::ByteString(expected.to_vec().into())),
        );
        let choose = app(
            app(
                app(
                    Term::Force(Rc::new(Term::Builtin(BuiltinId::IfThenElse))),
                    equal,
                ),
                Term::Delay(Rc::new(Term::Const(Constant::Unit))),
            ),
            Term::Delay(Rc::new(Term::Error)),
        );
        let mut term = Term::Force(Rc::new(choose));
        for _ in 0..arity {
            term = Term::Lam(Rc::new(term));
        }
        let program = Program {
            version: dugite_uplc::program::Program::version_triple(1, 0, 0),
            term,
        };
        program.to_cbor().expect("CBOR encode failed")
    }

    #[test]
    fn shift_rotate_amount_beyond_int64_is_valid_before_pv11_both_polarities() {
        use crate::validation::{phase2_admission_error, ValidationError};
        use dugite_uplc::term::BuiltinId::{RotateByteString, ShiftByteString};

        // The four node-diversity vectors: 2^128 + 1, positive and negative.
        let big = (num_bigint::BigInt::from(1u8) << 128u32) + 1u8;
        let cases = [
            (ShiftByteString, big.clone(), [0x00u8, 0x00], [0x61u8; 32]),
            (ShiftByteString, -big.clone(), [0x00, 0x00], [0x62u8; 32]),
            (RotateByteString, big.clone(), [0x02, 0x04], [0x63u8; 32]),
            (RotateByteString, -big, [0x00, 0x81], [0x64u8; 32]),
        ];
        for (builtin, amount, expected, input) in cases {
            let script = v3_bitwise_amount_validator(builtin, amount.clone(), &expected);

            // PV10 (variant C): the amount is an Integer; the script passes.
            let pv10 = eval_v3_script_at(script.clone(), input, 10);
            assert!(
                pv10.is_ok(),
                "{builtin:?} {amount} as PlutusV3 at PV10 must pass: {pv10:?}"
            );
            assert!(phase2_admission_error(true, &pv10).is_none());
            assert!(matches!(
                phase2_admission_error(false, &pv10),
                Some(ValidationError::IsValidTagMismatch {
                    declared: false,
                    evaluated: true
                })
            ));

            // Control: the validator checks the RESULT, not just that the
            // builtin returned — a wrong expected value fails at PV10.
            let wrong = v3_bitwise_amount_validator(builtin, amount.clone(), &[0xFF, 0xFF]);
            assert!(
                matches!(
                    eval_v3_script_at(wrong, input, 10),
                    Err(PlutusError::EvalFailed(_))
                ),
                "{builtin:?} {amount}: a wrong expected result must fail at PV10"
            );

            // PV11 (variant E): the amount is an Int; outside Int64 fails.
            let pv11 = eval_v3_script_at(script, input, 11);
            assert!(
                matches!(pv11, Err(PlutusError::EvalFailed(_))),
                "{builtin:?} {amount} as PlutusV3 at PV11 must fail: {pv11:?}"
            );
            assert!(matches!(
                phase2_admission_error(true, &pv11),
                Some(ValidationError::ScriptFailed(_))
            ));
            assert!(phase2_admission_error(false, &pv11).is_none());
        }
    }

    // -----------------------------------------------------------------------
    // shiftByteString / rotateByteString on an EMPTY byte string at PV >= 11:
    // the Int amount is unlifted before the builtin body runs.
    //
    // plutus 1.72.0.0: under variants D/E (`Builtins.hs` L2255-2284) the
    // amount is an `Int`, read by `readKnownAsInteger` (`Default/Universe.hs`
    // L586-607), which throws `operationalUnliftingError` outside `Int64`.
    // Unlifting happens before the denotation, so `Bitwise.hs`'s
    // `BS.null bs = bs` guard (L598, L621) never sees an out-of-range amount.
    // PlutusV2 at PV >= 11 is variant D, PlutusV3 is variant E.
    // -----------------------------------------------------------------------
    #[test]
    fn shift_rotate_empty_byte_string_amount_outside_int64_fails_pv11_pv12_both_polarities() {
        use crate::validation::{phase2_admission_error, ValidationError};
        use dugite_uplc::term::BuiltinId::{RotateByteString, ShiftByteString};
        use num_bigint::BigInt;

        let outside = [
            BigInt::from(i64::MAX) + 1u8,
            BigInt::from(i64::MIN) - 1u8,
            (BigInt::from(1u8) << 128u32) + 1u8,
        ];
        let inside = [BigInt::from(i64::MAX), BigInt::from(i64::MIN)];
        let mut n = 0u8;
        let mut misses = Vec::new();
        for (lang, arity) in [("PlutusV2", 3usize), ("PlutusV3", 1)] {
            for pv in [11u32, 12] {
                for builtin in [ShiftByteString, RotateByteString] {
                    let mut eval = |amount: &BigInt| {
                        n = n.wrapping_add(1);
                        let input = [0x70u8.wrapping_add(n); 32];
                        let script =
                            bitwise_amount_validator(builtin, &[], amount.clone(), &[], arity);
                        if arity == 3 {
                            eval_v2_script_at(&script, input, pv)
                        } else {
                            eval_v3_script_at(script, input, pv)
                        }
                    };
                    for amount in &outside {
                        let r = eval(amount);
                        // Collect every miss so a regression shows each
                        // (language, PV, builtin, amount) it affects.
                        let ok = matches!(r, Err(PlutusError::EvalFailed(_)))
                            && matches!(
                                phase2_admission_error(true, &r),
                                Some(ValidationError::ScriptFailed(_))
                            )
                            && phase2_admission_error(false, &r).is_none();
                        if !ok {
                            misses.push(format!(
                                "{builtin:?} #\"\" {amount} as {lang} at PV{pv} must fail \
                                 (is_valid=true rejected, is_valid=false admitted): {r:?}"
                            ));
                        }
                    }
                    // Control: the Int64 bounds unlift, and `#""` comes back
                    // unchanged, so the validator passes.
                    for amount in &inside {
                        let r = eval(amount);
                        assert!(
                            r.is_ok(),
                            "{builtin:?} #\"\" {amount} as {lang} at PV{pv} must pass: {r:?}"
                        );
                        assert!(phase2_admission_error(true, &r).is_none());
                        assert!(matches!(
                            phase2_admission_error(false, &r),
                            Some(ValidationError::IsValidTagMismatch {
                                declared: false,
                                evaluated: true
                            })
                        ));
                    }
                }
            }
        }
        assert!(misses.is_empty(), "{}", misses.join("\n"));
    }

    // -----------------------------------------------------------------------
    // Test: CostModels CBOR encoding roundtrip
    //
    // Verifies that CostModels::to_cbor() produces valid CBOR that can be
    // fed to evaluate_plutus_scripts without error.  Tests V1, V2, and V3
    // cost models individually and together.
    // -----------------------------------------------------------------------
    #[test]
    fn test_cost_models_cbor_roundtrip_v2_evaluator() {
        use dugite_primitives::transaction::CostModels;

        // Build a CostModels with the real V2 cost model and verify
        // its to_cbor() output works with the evaluator.
        let v2_costs: Vec<i64> = vec![
            205665,
            812,
            1,
            1,
            1000,
            571,
            0,
            1,
            1000,
            24177,
            4,
            1,
            1000,
            32,
            117366,
            10475,
            4,
            23000,
            100,
            23000,
            100,
            23000,
            100,
            23000,
            100,
            23000,
            100,
            23000,
            100,
            100,
            100,
            23000,
            100,
            19537,
            32,
            175354,
            32,
            46417,
            4,
            221973,
            511,
            0,
            1,
            89141,
            32,
            497525,
            14068,
            4,
            2,
            196500,
            453240,
            220,
            0,
            1,
            1,
            1000,
            28662,
            4,
            2,
            245000,
            216773,
            62,
            1,
            1060367,
            12586,
            1,
            208512,
            421,
            1,
            187000,
            1000,
            52998,
            1,
            80436,
            32,
            43249,
            32,
            1000,
            32,
            80556,
            1,
            57667,
            4,
            1000,
            10,
            197145,
            156,
            1,
            197145,
            156,
            1,
            204924,
            473,
            1,
            208896,
            511,
            1,
            52467,
            32,
            64832,
            32,
            65493,
            32,
            22558,
            32,
            16563,
            32,
            76511,
            32,
            196500,
            453240,
            220,
            0,
            1,
            1,
            69522,
            11687,
            0,
            1,
            60091,
            32,
            196500,
            453240,
            220,
            0,
            1,
            1,
            196500,
            453240,
            220,
            0,
            1,
            1,
            1159724,
            392670,
            0,
            2,
            806990,
            30482,
            4,
            1927926,
            82523,
            4,
            265318,
            0,
            4,
            0,
            85931,
            32,
            205665,
            812,
            1,
            1,
            41182,
            32,
            212342,
            32,
            31220,
            32,
            32696,
            32,
            43357,
            32,
            32247,
            32,
            38314,
            32,
            20000000000,
            20000000000,
            9462713,
            1021,
            10,
            20000000000,
            0,
            20000000000,
        ];

        let cm = CostModels {
            plutus_v1: None,
            plutus_v2: Some(v2_costs),
            plutus_v3: None,
            plutus_v4: None,
            ..Default::default()
        };

        let cbor = cm
            .to_cbor()
            .expect("CostModels::to_cbor() should produce CBOR");

        // Verify the CBOR is valid by decoding the map structure
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 1, "Should have exactly 1 entry (V2)");

        // Now feed it to the evaluator with a real script
        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");
        let script_hash = script_hash_v2(&script_cbor);
        let tx_input_hash = [0x13u8; 32];

        let tx_cbor = build_conway_tx_cbor(&tx_input_hash, &script_cbor, 14_000_000, 2_000_000);
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        tx.witness_set.plutus_v2_scripts = vec![script_cbor];

        let slot_config = SlotConfig::preview();
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            Some(&cbor),
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );

        assert!(
            result.is_ok(),
            "CostModels::to_cbor() output should be accepted by evaluator: {:?}",
            result.err()
        );
    }

    /// A ratified change can enact more parameters than plutus knows, and languages that the
    /// ledger does not know: cardano-ledger keeps both (`mkCostModelsLenientLazy`,
    /// `CostModels.hs` L511-521, rev 8af7a3a915), and plutus ignores the parameters after the
    /// last one that it knows. Scripts go on with the same costs.
    #[test]
    fn scripts_run_after_a_cost_model_with_too_many_parameters_and_languages_is_enacted() {
        use dugite_primitives::protocol_params::ProtocolParameters;
        use dugite_primitives::transaction::{CostModels, ProtocolParamUpdate};

        // The parameters of PlutusV2 that plutus knows.
        let known = dugite_uplc::cost_apply::V2_PARAM_COUNT_VANROSSEM;
        let mut costs =
            dugite_uplc::cost_models::decode_cost_models_cbor(&vasil_v2_cost_models_cbor())
                .unwrap()
                .plutus_v2
                .unwrap();
        costs.resize(known, i64::MAX);

        let enacted = |parameters: usize, languages: u8| {
            let mut costs = costs.clone();
            costs.resize(parameters, 1);
            let mut params = ProtocolParameters::mainnet_defaults();
            params.cost_models = CostModels::default();
            let update = ProtocolParamUpdate {
                cost_models: Some(CostModels {
                    plutus_v2: Some(costs.clone()),
                    unknown_cost_models: (4..languages).map(|l| (l, vec![1, 2])).collect(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            crate::state::governance::apply_protocol_param_update_impl(&mut params, &update)
                .unwrap();
            assert_eq!(params.cost_models.plutus_v2, Some(costs));
            assert_eq!(
                params.cost_models.unknown_cost_models.len(),
                usize::from(languages) - 4
            );
            params.cost_models.to_cbor().unwrap()
        };

        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");
        let script_hash = script_hash_v2(&script_cbor);
        let tx_input_hash = [0x14u8; 32];
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &script_hash);
        let run = |cost_models: &[u8]| {
            let limit = (14_000_000, 2_000_000);
            let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
            tx.raw_cbor = Some(build_conway_tx_cbor(
                &tx_input_hash,
                &script_cbor,
                limit.0,
                limit.1,
            ));
            tx.body.inputs = vec![input.clone()];
            tx.witness_set.plutus_v2_scripts = vec![script_cbor.clone()];
            let slots = SlotConfig::preview();
            let reports = evaluate_plutus_scripts_with_reports(
                &tx,
                &utxo_set,
                Some(cost_models),
                limit,
                &slots,
                10,
            );
            format!("{:?}", reports.expect("the script runs"))
        };

        let expected = run(&enacted(known, 4));
        // PlutusV2 and the unknown languages: 17 with `20`, 18 with `21`, 252 with `255`.
        for (parameters, languages) in [(1024, 4), (1025, 4), (known, 20), (1025, 21), (5000, 255)]
        {
            let got = run(&enacted(parameters, languages));
            assert_eq!(
                got, expected,
                "{parameters} parameters, languages below {languages}"
            );
        }
    }

    #[test]
    fn test_cost_models_cbor_roundtrip_all_versions() {
        use dugite_primitives::transaction::CostModels;

        // Verify that a CostModels with all three versions produces valid CBOR.
        // We use minimal cost arrays since the evaluator only consults the
        // version relevant to the script being evaluated.
        let cm = CostModels {
            plutus_v1: Some(vec![100; 166]), // V1 has 166 cost model entries
            plutus_v2: Some(vec![100; 178]), // V2 has 178 cost model entries
            plutus_v3: Some(vec![100; 251]), // V3 has 251 cost model entries (Conway)
            // PlutusV4 (Dijkstra) cost-model slot is part of issue #475 Phase 5.
            plutus_v4: None,
            ..Default::default()
        };

        let cbor = cm
            .to_cbor()
            .expect("CostModels::to_cbor() should produce CBOR");

        // Verify structure: map with 3 entries (keys 0, 1, 2)
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 3, "Should have 3 entries (V1, V2, V3)");

        // Verify key 0 (V1) has 166 entries
        assert_eq!(dec.u32().unwrap(), 0);
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 166);
        for _ in 0..166 {
            dec.i64().unwrap();
        }

        // Verify key 1 (V2) has 178 entries
        assert_eq!(dec.u32().unwrap(), 1);
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 178);
        for _ in 0..178 {
            dec.i64().unwrap();
        }

        // Verify key 2 (V3) has 251 entries
        assert_eq!(dec.u32().unwrap(), 2);
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 251);
        for _ in 0..251 {
            dec.i64().unwrap();
        }
    }

    // -----------------------------------------------------------------------
    // Test 8: Per-redeemer V3 Unit-check (regression for GH#185)
    //
    // A transaction that contains BOTH a PlutusV2 script (Spend redeemer)
    // AND a PlutusV3 script in the witness set (but no redeemer for the V3
    // script) must NOT apply the Unit-return check to the V2 redeemer.
    //
    // The V2 script `(program 1.0.0 (lam _ (lam _ (lam _ (con integer 42)))))`
    // returns the integer 42 (not Unit).  Under the old transaction-wide
    // `has_any_v3` flag this would have been rejected.  Under the correct
    // per-redeemer check, the V2 Spend redeemer maps to version 2 and the
    // Unit check is NOT applied — the script must succeed.
    //
    // The witness set contains a V3 script (key 7) that has no redeemer, so
    // `eval_phase_two_raw` never executes it — this ensures only the V2
    // script runs while the V3 script is visible in `plutus_script_version_map`.
    // -----------------------------------------------------------------------
    #[test]
    fn test_v2_non_unit_return_not_blocked_by_v3_presence() {
        use minicbor::Encoder;

        // V2 script that returns integer 42 (not Unit)
        let v2_script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con integer 42)))))");
        let v2_script_hash = script_hash_v2(&v2_script_cbor);

        // A trivial V3 script (never executed — no redeemer points to it).
        // We pick a short byte sequence so the script_hash differs from the V2 hash.
        let v3_script_cbor = build_script_cbor("(program 1.0.0 (lam _ (con unit ())))");

        let tx_input_hash = [0x08u8; 32];

        // Build transaction CBOR with both V2 (key 6) and V3 (key 7) scripts
        // and ONE Spend redeemer targeting the V2 script.
        let tx_cbor: Vec<u8> = {
            let mut buf = Vec::with_capacity(512);
            let mut enc = Encoder::new(&mut buf);

            // Outer: array(4) [body, wits, is_valid, null]
            enc.array(4).expect("infallible");

            // Body: map(3) {0: [input], 1: [output], 2: fee}
            enc.map(3).expect("infallible");
            enc.u8(0).expect("infallible"); // inputs
            enc.array(1).expect("infallible");
            enc.array(2).expect("infallible");
            enc.bytes(&tx_input_hash).expect("infallible");
            enc.u8(0).expect("infallible");
            enc.u8(1).expect("infallible"); // outputs
            enc.array(1).expect("infallible");
            enc.map(2).expect("infallible");
            enc.u8(0).expect("infallible");
            enc.bytes(&{
                let mut a = vec![0x61u8];
                a.extend_from_slice(&[0xBBu8; 28]);
                a
            })
            .expect("infallible");
            enc.u8(1).expect("infallible");
            enc.u32(9_000_000).expect("infallible");
            enc.u8(2).expect("infallible"); // fee
            enc.u32(1_000_000).expect("infallible");

            // Witness set: map(3) { 5: redeemers, 6: v2_scripts, 7: v3_scripts }
            enc.map(3).expect("infallible");

            // key 5: redeemers — one Spend redeemer at index 0 (for the V2 script)
            enc.u8(5).expect("infallible");
            enc.array(1).expect("infallible");
            enc.array(4).expect("infallible");
            enc.u8(0).expect("infallible"); // Spend
            enc.u8(0).expect("infallible"); // index 0
            enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
            enc.array(0).expect("infallible"); // Unit redeemer data
            enc.array(2).expect("infallible");
            enc.u64(14_000_000).expect("infallible"); // steps
            enc.u64(2_000_000).expect("infallible"); // mem

            // key 6: PlutusV2 scripts
            enc.u8(6).expect("infallible");
            enc.array(1).expect("infallible");
            enc.bytes(&v2_script_cbor).expect("infallible");

            // key 7: PlutusV3 scripts (present but no redeemer — not executed)
            enc.u8(7).expect("infallible");
            enc.array(1).expect("infallible");
            enc.bytes(&v3_script_cbor).expect("infallible");

            enc.bool(true).expect("infallible"); // is_valid
            enc.null().expect("infallible"); // aux_data

            buf
        };

        // UTxO: the input is locked by the V2 script
        let (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &v2_script_hash);

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.raw_cbor = Some(tx_cbor);
        tx.body.inputs = vec![input];
        // Populate witness_set so plutus_script_version_map can see both scripts
        tx.witness_set.plutus_v2_scripts = vec![v2_script_cbor];
        tx.witness_set.plutus_v3_scripts = vec![v3_script_cbor];

        let slot_config = SlotConfig::preview();

        // The V2 script returns integer 42 (not Unit).  With the old
        // transaction-wide `has_any_v3` flag this would incorrectly fail
        // (because a V3 script is present).  With the correct per-redeemer
        // check the Spend redeemer at (0, 0) maps to V2 → no Unit check →
        // the script must succeed.
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None, // no cost models needed for this simple script
            (14_000_000, 2_000_000),
            &slot_config,
            9,
        );

        assert!(
            result.is_ok(),
            "V2 script returning non-Unit must NOT be blocked by presence of a V3 script: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // The tx era must reach phase-2 as the REAL era (not the newest era the
    // bytes happen to decode as). A Babbage-era transaction decodes as Conway
    // too; the probe used to label it Conway, which relaxed the PlutusV1
    // reference-input restriction.
    //
    // Haskell (cardano-ledger-babbage 1.15.0.1, rev 95b369053fd3):
    //   Babbage/TxInfo.hs:365-369, the PlutusV1 instance:
    //     refInputs = txBody ^. referenceInputsTxBodyL
    //     unless (Set.null refInputs) $ Left (ReferenceInputsNotSupported refInputs)
    //   Conway's own V1 instance (Conway/TxInfo.hs:431-437) translates every
    //   reference input with `transTxInInfoV1` and DISCARDS the result.
    // -----------------------------------------------------------------------

    /// A V1 spend (datum-hash locked) transaction carrying one reference input,
    /// as the CBOR a Babbage or Conway block would carry. Returns
    /// `(tx_cbor, utxo_set, tx)` with `tx.era` left for the caller to set.
    pub(crate) fn build_v1_tx_with_reference_input(
        era: dugite_primitives::era::Era,
    ) -> (Transaction, crate::utxo::UtxoSet) {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        use dugite_primitives::value::Value;
        use minicbor::Encoder;

        let script_cbor =
            build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))");
        let mut tagged = vec![0x01u8];
        tagged.extend_from_slice(&script_cbor);
        let script_hash = *dugite_primitives::hash::blake2b_224(&tagged).as_bytes();
        // Unit datum `d87980` (Constr 0 []) and its hash.
        let datum_cbor = [0xd8u8, 0x79, 0x80];
        let datum_hash = dugite_primitives::hash::blake2b_256(&datum_cbor);

        let spent_hash = [0x31u8; 32];
        let ref_hash = [0x32u8; 32];

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(4).expect("infallible");
        // body {0: [spent], 1: [out], 2: fee, 18: [ref]}
        enc.map(4).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.array(1).expect("infallible");
        enc.array(2).expect("infallible");
        enc.bytes(&spent_hash).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.u8(1).expect("infallible");
        enc.array(1).expect("infallible");
        enc.map(2).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.bytes(&{
            let mut a = vec![0x61u8];
            a.extend_from_slice(&[0xBBu8; 28]);
            a
        })
        .expect("infallible");
        enc.u8(1).expect("infallible");
        enc.u32(9_000_000).expect("infallible");
        enc.u8(2).expect("infallible");
        enc.u32(1_000_000).expect("infallible");
        enc.u8(18).expect("infallible");
        enc.array(1).expect("infallible");
        enc.array(2).expect("infallible");
        enc.bytes(&ref_hash).expect("infallible");
        enc.u8(0).expect("infallible");
        // witnesses {3: [v1 script], 4: [datum], 5: [redeemer]}
        enc.map(3).expect("infallible");
        enc.u8(3).expect("infallible");
        enc.array(1).expect("infallible");
        enc.bytes(&script_cbor).expect("infallible");
        enc.u8(4).expect("infallible");
        enc.array(1).expect("infallible");
        enc.writer_mut().extend_from_slice(&datum_cbor);
        enc.u8(5).expect("infallible");
        enc.array(1).expect("infallible");
        enc.array(4).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
        enc.array(0).expect("infallible");
        enc.array(2).expect("infallible");
        enc.u64(2_000_000).expect("infallible");
        enc.u64(14_000_000).expect("infallible");
        enc.bool(true).expect("infallible");
        enc.null().expect("infallible");

        let mut utxo_set = crate::utxo::UtxoSet::new();
        let spent = TransactionInput {
            transaction_id: Hash32::from_bytes(spent_hash),
            index: 0,
        };
        utxo_set.insert(
            spent.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::Script(Hash28::from_bytes(script_hash)),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::DatumHash(datum_hash),
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let reference = TransactionInput {
            transaction_id: Hash32::from_bytes(ref_hash),
            index: 0,
        };
        utxo_set.insert(
            reference.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::VerificationKey(Hash28::from_bytes([0xCC; 28])),
                }),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.era = era;
        tx.raw_cbor = Some(buf);
        tx.body.inputs = vec![spent];
        tx.body.reference_inputs = vec![reference];
        tx.witness_set.plutus_v1_scripts = vec![script_cbor];
        (tx, utxo_set)
    }

    /// Babbage: ANY reference input fails a V1 translation
    /// (`ReferenceInputsNotSupported`), a `CollectErrors` rejection.
    #[test]
    fn test_babbage_v1_script_with_reference_input_fails_translation() {
        let (tx, utxo_set) = build_v1_tx_with_reference_input(dugite_primitives::era::Era::Babbage);
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &SlotConfig::preview(),
            8,
        );
        match result {
            Err(PlutusError::CollectError(msg)) => assert!(
                msg.contains("ReferenceInputsNotSupported"),
                "the Haskell error is ReferenceInputsNotSupported, got: {msg}"
            ),
            other => panic!("a Babbage V1 tx with a reference input must fail: {other:?}"),
        }
    }

    /// Conway keeps whatever it did: the same shape translates (the reference
    /// input is translated, then discarded) and the always-succeeds script passes.
    #[test]
    fn test_conway_v1_script_with_reference_input_still_passes() {
        let (tx, utxo_set) = build_v1_tx_with_reference_input(dugite_primitives::era::Era::Conway);
        let result = evaluate_plutus_scripts(
            &tx,
            &utxo_set,
            None,
            (14_000_000, 2_000_000),
            &SlotConfig::preview(),
            9,
        );
        assert!(
            result.is_ok(),
            "Conway V1 + reference input is unchanged: {:?}",
            result.err()
        );
    }

    /// The work item the block-apply loop captures for `tx` (parallel path).
    #[cfg(feature = "parallel-verification")]
    fn captured_item(tx: &Transaction, utxo_set: &crate::utxo::UtxoSet, pv: u32) -> Phase2WorkItem {
        capture_phase2_work_item(
            0,
            tx,
            utxo_set,
            None,
            (14_000_000, 2_000_000),
            SlotConfig::preview(),
            pv,
        )
    }

    /// Block apply defaults to the parallel path
    /// (`capture_phase2_work_item` -> `run_phase2_parallel`), NOT to the
    /// sequential `evaluate_plutus_scripts`: the real era has to survive the
    /// capture and reach the PlutusV1 reference-input rule there too.
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn test_parallel_path_babbage_v1_reference_input_fails_translation() {
        let (tx, utxo_set) = build_v1_tx_with_reference_input(dugite_primitives::era::Era::Babbage);
        let item = captured_item(&tx, &utxo_set, 8);
        assert_eq!(item.era, dugite_primitives::era::Era::Babbage);
        let outcomes = run_phase2_parallel(vec![item]);
        match &outcomes[0].result {
            Err(PlutusError::CollectError(msg)) => assert!(
                msg.contains("ReferenceInputsNotSupported"),
                "the Haskell error is ReferenceInputsNotSupported, got: {msg}"
            ),
            other => panic!("parallel path: Babbage V1 + reference input must fail: {other:?}"),
        }
    }

    #[cfg(feature = "parallel-verification")]
    #[test]
    fn test_parallel_path_conway_v1_reference_input_still_passes() {
        let (tx, utxo_set) = build_v1_tx_with_reference_input(dugite_primitives::era::Era::Conway);
        let outcomes = run_phase2_parallel(vec![captured_item(&tx, &utxo_set, 9)]);
        assert!(
            outcomes[0].result.is_ok(),
            "parallel path: Conway V1 + reference input is unchanged: {:?}",
            outcomes[0].result
        );
    }

    /// A divergence dump must carry the era, or an offline replay re-probes
    /// newest-first and can reproduce a different verdict than the node did.
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn test_divergence_dump_records_the_real_era() {
        for era in [
            dugite_primitives::era::Era::Alonzo,
            dugite_primitives::era::Era::Babbage,
            dugite_primitives::era::Era::Conway,
        ] {
            let (tx, utxo_set) = build_v1_tx_with_reference_input(era);
            let doc = phase2_divergence_doc(&captured_item(&tx, &utxo_set, 8));
            assert_eq!(
                doc["era"].as_u64(),
                Some(u64::from(era.to_era_index())),
                "{era:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Collect every script context BEFORE running any script.
    //
    // Haskell (cardano-ledger rev 95b369053fd3): `scriptsWithContextFromLedgerTxInfo-
    // WithResult` (Alonzo/Plutus/Evaluate.hs:142-184) builds a `PlutusWithContext` for
    // EVERY script first; any translation failure is a `CollectErrors`, which the UTXOS
    // rule raises for isValid = true AND false (Babbage/Rules/Utxos.hs:142-143, 205-206)
    // before it evaluates a single script.
    // -----------------------------------------------------------------------

    /// What [`build_collect_tx`] assembles.
    pub(crate) struct CollectSpec {
        pub era: dugite_primitives::era::Era,
        /// Add a reference input (a Babbage PlutusV1 translation refuses ANY).
        pub reference_input: bool,
        /// Add a Byron-address output (every language's translation refuses it; only V1's
        /// carries the typed `ByronTxOutInContext`).
        pub byron_output: bool,
        /// Give every PlutusV1 spend an INLINE datum on the output it spends: a V1-only
        /// refusal that survives into Conway (`InlineDatumsNotSupported`).
        pub v1_inline_datum: bool,
        /// Datum-hash-locked spends as `(input id byte, language 1|2|3, script cbor)`, in
        /// ASCENDING input-id order so the spend redeemer index is the position.
        pub spends: Vec<(u8, u8, Vec<u8>)>,
        /// One minting policy as `(language, script cbor)`; its redeemer index is 0.
        pub mint: Option<(u8, Vec<u8>)>,
        /// The redeemers in WIRE order as `(tag 0=spend 1=mint, index)`.
        pub redeemer_order: Vec<(u8, u8)>,
    }

    /// An `is_valid = false` Plutus tx assembled from `spec`. The scripts are whatever
    /// the spec names (an `always-fails`, an `always-succeeds`, or undecodable bytes), so
    /// each test picks which script fails at run time and which cannot be translated.
    pub(crate) fn build_collect_tx(spec: &CollectSpec) -> (Transaction, crate::utxo::UtxoSet) {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        use dugite_primitives::value::Value;
        use minicbor::Encoder;

        let hash_of = |lang: u8, cbor: &[u8]| {
            let mut tagged = vec![lang];
            tagged.extend_from_slice(cbor);
            *dugite_primitives::hash::blake2b_224(&tagged).as_bytes()
        };
        let datum_cbor = [0xd8u8, 0x79, 0x80];
        let datum_hash = dugite_primitives::hash::blake2b_256(&datum_cbor);
        let ref_hash = [0x32u8; 32];
        let scripts_of = |lang: u8| -> Vec<Vec<u8>> {
            let mut v: Vec<Vec<u8>> = spec
                .spends
                .iter()
                .filter(|(_, l, _)| *l == lang)
                .map(|(_, _, c)| c.clone())
                .collect();
            if let Some((l, c)) = &spec.mint {
                if *l == lang {
                    v.push(c.clone());
                }
            }
            v
        };

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(4).expect("infallible");
        let mut body_keys = 3;
        if spec.mint.is_some() {
            body_keys += 1;
        }
        if spec.reference_input {
            body_keys += 1;
        }
        enc.map(body_keys).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.array(spec.spends.len() as u64).expect("infallible");
        for (h, _, _) in &spec.spends {
            enc.array(2).expect("infallible");
            enc.bytes(&[*h; 32]).expect("infallible");
            enc.u8(0).expect("infallible");
        }
        enc.u8(1).expect("infallible");
        enc.array(if spec.byron_output { 2 } else { 1 })
            .expect("infallible");
        enc.map(2).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.bytes(&{
            let mut a = vec![0x61u8];
            a.extend_from_slice(&[0xBBu8; 28]);
            a
        })
        .expect("infallible");
        enc.u8(1).expect("infallible");
        enc.u32(18_000_000).expect("infallible");
        if spec.byron_output {
            // Legacy `[address, coin]` output whose address bytes are a Byron address
            // (`[tag24 bytes, crc]`: the leading 0x82 header nibble is 0b1000). It is a
            // REAL mainnet address (`Ae2tdPwUPEZFRbyhz3cpfC2CumGzNkFBN2L42rcUc2yjQpEkxDbkPodpMAi`,
            // CRC-valid, empty attributes): the decoder refuses an unreadable Byron
            // payload, so a made-up one never reaches the translation under test.
            const MAINNET_BYRON_ADDRESS: &str = "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";
            enc.array(2).expect("infallible");
            enc.bytes(&hex::decode(MAINNET_BYRON_ADDRESS).expect("valid hex"))
                .expect("infallible");
            enc.u32(1_000_000).expect("infallible");
        }
        enc.u8(2).expect("infallible");
        enc.u32(1_000_000).expect("infallible");
        if let Some((lang, cbor)) = &spec.mint {
            enc.u8(9).expect("infallible");
            enc.map(1).expect("infallible");
            enc.bytes(&hash_of(*lang, cbor)).expect("infallible");
            enc.map(1).expect("infallible");
            enc.bytes(&[]).expect("infallible");
            enc.u8(1).expect("infallible");
        }
        if spec.reference_input {
            enc.u8(18).expect("infallible");
            enc.array(1).expect("infallible");
            enc.array(2).expect("infallible");
            enc.bytes(&ref_hash).expect("infallible");
            enc.u8(0).expect("infallible");
        }
        // witnesses {3: v1, 4: [datum], 5: redeemers, 6: v2, 7: v3}
        let langs: Vec<(u8, u8)> = [(1u8, 3u8), (2, 6), (3, 7)]
            .into_iter()
            .filter(|(l, _)| !scripts_of(*l).is_empty())
            .collect();
        enc.map(2 + langs.len() as u64).expect("infallible");
        for (lang, key) in &langs {
            if *key == 6 || *key == 7 {
                continue;
            }
            enc.u8(*key).expect("infallible");
            let sc = scripts_of(*lang);
            enc.array(sc.len() as u64).expect("infallible");
            for c in sc {
                enc.bytes(&c).expect("infallible");
            }
        }
        enc.u8(4).expect("infallible");
        enc.array(1).expect("infallible");
        enc.writer_mut().extend_from_slice(&datum_cbor);
        enc.u8(5).expect("infallible");
        enc.array(spec.redeemer_order.len() as u64)
            .expect("infallible");
        for (tag, ix) in &spec.redeemer_order {
            enc.array(4).expect("infallible");
            enc.u8(*tag).expect("infallible");
            enc.u8(*ix).expect("infallible");
            enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
            enc.array(0).expect("infallible");
            enc.array(2).expect("infallible");
            enc.u64(2_000_000).expect("infallible");
            enc.u64(14_000_000).expect("infallible");
        }
        for (lang, key) in &langs {
            if *key == 3 {
                continue;
            }
            enc.u8(*key).expect("infallible");
            let sc = scripts_of(*lang);
            enc.array(sc.len() as u64).expect("infallible");
            for c in sc {
                enc.bytes(&c).expect("infallible");
            }
        }
        // is_valid = FALSE: the producer claims the scripts fail.
        enc.bool(false).expect("infallible");
        enc.null().expect("infallible");

        let script_out = |hash: [u8; 28]| TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::Script(Hash28::from_bytes(hash)),
            }),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::DatumHash(datum_hash),
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let txin = |h: [u8; 32]| TransactionInput {
            transaction_id: Hash32::from_bytes(h),
            index: 0,
        };
        let mut utxo_set = crate::utxo::UtxoSet::new();
        for (h, lang, cbor) in &spec.spends {
            let mut out = script_out(hash_of(*lang, cbor));
            if spec.v1_inline_datum && *lang == 1 {
                out.datum = OutputDatum::InlineDatum {
                    data: dugite_primitives::transaction::PlutusData::Constr(0, vec![]),
                    raw_cbor: None,
                };
            }
            utxo_set.insert(txin([*h; 32]), out);
        }
        utxo_set.insert(
            txin(ref_hash),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::VerificationKey(Hash28::from_bytes([0xCC; 28])),
                }),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.era = spec.era;
        tx.is_valid = false;
        tx.raw_cbor = Some(buf);
        tx.body.inputs = spec.spends.iter().map(|(h, _, _)| txin([*h; 32])).collect();
        if spec.reference_input {
            tx.body.reference_inputs = vec![txin(ref_hash)];
        }
        tx.witness_set.plutus_v1_scripts = scripts_of(1);
        tx.witness_set.plutus_v2_scripts = scripts_of(2);
        tx.witness_set.plutus_v3_scripts = scripts_of(3);
        (tx, utxo_set)
    }

    /// Two datum-hash-locked spends: input 0 is guarded by a PlutusV2 script that always
    /// FAILS, input 1 by a PlutusV1 script that always succeeds. With `reference_input`
    /// the tx also has a reference input, which a Babbage PlutusV1 translation refuses
    /// (`ReferenceInputsNotSupported`) while the V2 translation is fine.
    pub(crate) fn build_failing_v2_then_v1_tx(
        era: dugite_primitives::era::Era,
        reference_input: bool,
    ) -> (Transaction, crate::utxo::UtxoSet) {
        build_collect_tx(&CollectSpec {
            era,
            reference_input,
            byron_output: false,
            v1_inline_datum: false,
            spends: vec![
                (0x31, 2, build_script_cbor("(program 1.0.0 (error))")),
                (
                    0x33,
                    1,
                    build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))"),
                ),
            ],
            mint: None,
            redeemer_order: vec![(0, 0), (0, 1)],
        })
    }

    fn eval_sequential(
        tx: &Transaction,
        utxo_set: &crate::utxo::UtxoSet,
        pv: u32,
    ) -> Result<(), PlutusError> {
        evaluate_plutus_scripts(
            tx,
            utxo_set,
            None,
            (14_000_000, 2_000_000),
            &SlotConfig::preview(),
            pv,
        )
    }

    /// Mempool path. The V2 script at redeemer 0 genuinely fails, but the V1 script at
    /// redeemer 1 cannot be translated (Babbage + reference input): Haskell collects every
    /// context first, so this is `CollectErrors` and the `is_valid = false` tx is REJECTED,
    /// not admitted as a collateral-consuming failure.
    #[test]
    fn test_failing_script_does_not_mask_a_later_translation_failure() {
        use crate::validation::{phase2_admission_error, ValidationError};
        let (tx, utxo_set) =
            build_failing_v2_then_v1_tx(dugite_primitives::era::Era::Babbage, true);
        let result = eval_sequential(&tx, &utxo_set, 8);
        match &result {
            Err(PlutusError::CollectError(msg)) => {
                assert!(msg.contains("ReferenceInputsNotSupported"), "got: {msg}")
            }
            other => panic!("the translation failure must win over the failed script: {other:?}"),
        }
        assert!(
            matches!(
                phase2_admission_error(false, &result),
                Some(ValidationError::Phase2CollectError(_))
            ),
            "an is_valid=false tx with a collect error must be rejected at admission"
        );
    }

    /// Control: every script translates, one genuinely fails, `is_valid = false`: the
    /// legitimate collateral-consuming path is still ADMITTED.
    #[test]
    fn test_failing_script_with_all_contexts_translatable_is_still_admitted() {
        use crate::validation::phase2_admission_error;
        let (tx, utxo_set) =
            build_failing_v2_then_v1_tx(dugite_primitives::era::Era::Babbage, false);
        let result = eval_sequential(&tx, &utxo_set, 8);
        assert!(
            matches!(result, Err(PlutusError::EvalFailed(_))),
            "the V2 script fails: {result:?}"
        );
        assert!(phase2_admission_error(false, &result).is_none());
    }

    fn v1_ok() -> Vec<u8> {
        build_script_cbor("(program 1.0.0 (lam _ (lam _ (lam _ (con unit ())))))")
    }

    /// Which error is reported when SEVERAL scripts' translations fail. Haskell folds
    /// `ltiScriptsUsed` in `ScriptsNeeded` order (spending before minting,
    /// `Alonzo/UTxO.hs:318-322`) and stops translating at the first failure
    /// (`Alonzo/Plutus/Evaluate.hs:182-183`). Here the PlutusV1 SPEND cannot translate
    /// (`ReferenceInputsNotSupported`) and neither can the PlutusV2 MINT
    /// (`ByronTxOutInContext`); the redeemers are on the wire mint-first, so only the
    /// purpose order, not wire order and not its reverse, reports the spend's error.
    #[test]
    fn test_collect_reports_the_first_failing_script_in_scripts_needed_order() {
        let (tx, utxo_set) = build_collect_tx(&CollectSpec {
            era: dugite_primitives::era::Era::Babbage,
            reference_input: true,
            byron_output: true,
            v1_inline_datum: false,
            spends: vec![(0x31, 1, v1_ok())],
            mint: Some((2, build_script_cbor("(program 1.0.0 (error))"))),
            redeemer_order: vec![(1, 0), (0, 0)],
        });
        match eval_sequential(&tx, &utxo_set, 8) {
            Err(PlutusError::CollectError(msg)) => assert!(
                msg.contains("ReferenceInputsNotSupported"),
                "the spend (rank 0) fails first: {msg}"
            ),
            other => panic!("expected the spend's ReferenceInputsNotSupported, got {other:?}"),
        }
    }

    /// Conway: a failing PlutusV3 script first, then a PlutusV1 script whose input output
    /// carries an inline datum (a V1-only refusal Conway keeps, `Conway/TxInfo.hs:431-437`).
    /// The V3 translation is fine, so only the collect-first pass rejects this tx.
    #[test]
    fn test_conway_failing_v3_does_not_mask_a_later_v1_inline_datum() {
        use crate::validation::{phase2_admission_error, ValidationError};
        let (tx, utxo_set) = build_collect_tx(&CollectSpec {
            era: dugite_primitives::era::Era::Conway,
            reference_input: false,
            byron_output: false,
            v1_inline_datum: true,
            spends: vec![
                (0x31, 3, build_script_cbor("(program 1.1.0 (error))")),
                (0x33, 1, v1_ok()),
            ],
            mint: None,
            redeemer_order: vec![(0, 0), (0, 1)],
        });
        let result = eval_sequential(&tx, &utxo_set, 9);
        assert!(
            matches!(
                &result,
                Err(PlutusError::ContextError(
                    dugite_uplc::phase_two::ContextError::InlineDatumsNotSupported(_)
                ))
            ),
            "{result:?}"
        );
        assert!(matches!(
            phase2_admission_error(false, &result),
            Some(ValidationError::Phase2ContextError(_))
        ));
    }

    /// A Byron-address output under PlutusV1 surfaces through the collect pass as the TYPED
    /// `ByronTxOutInContext` (the wire encoder names it), rejected at admission. A Byron
    /// output cannot MASK behind an earlier script: dugite's V2 and V3 builders refuse it
    /// too, so any earlier script fails to translate on the same output first.
    #[test]
    fn test_byron_output_under_v1_is_the_typed_collect_error() {
        use crate::validation::{phase2_admission_error, ValidationError};
        let (tx, utxo_set) = build_collect_tx(&CollectSpec {
            era: dugite_primitives::era::Era::Conway,
            reference_input: false,
            byron_output: true,
            v1_inline_datum: false,
            spends: vec![(0x31, 1, v1_ok())],
            mint: None,
            redeemer_order: vec![(0, 0)],
        });
        let result = eval_sequential(&tx, &utxo_set, 9);
        assert!(
            matches!(result, Err(PlutusError::ByronTxOutInContext(_))),
            "{result:?}"
        );
        assert!(matches!(
            phase2_admission_error(false, &result),
            Some(ValidationError::Phase2ByronTxOutInContext(_))
        ));
    }

    /// Conway control: the same two scripts WITHOUT the Byron output translate (Conway
    /// drops Babbage's V1 reference-input refusal), the V3 script fails, `is_valid = false`
    /// is admitted.
    #[test]
    fn test_conway_failing_v3_with_all_contexts_translatable_is_admitted() {
        use crate::validation::phase2_admission_error;
        let (tx, utxo_set) = build_collect_tx(&CollectSpec {
            era: dugite_primitives::era::Era::Conway,
            reference_input: true,
            byron_output: false,
            v1_inline_datum: false,
            spends: vec![
                (0x31, 3, build_script_cbor("(program 1.1.0 (error))")),
                (0x33, 1, v1_ok()),
            ],
            mint: None,
            redeemer_order: vec![(0, 0), (0, 1)],
        });
        let result = eval_sequential(&tx, &utxo_set, 9);
        assert!(
            matches!(result, Err(PlutusError::EvalFailed(_))),
            "{result:?}"
        );
        assert!(phase2_admission_error(false, &result).is_none());
    }

    /// An undecodable script does not hide a translation failure: Haskell's
    /// `mkSupportedPlutusRunnable` is total (decoding is deferred to evaluation), so every
    /// context is collected, and only then does the undecodable script FAIL. dugite used to
    /// stop at the undecodable script and admit the tx.
    #[test]
    fn test_undecodable_script_does_not_mask_a_later_translation_failure() {
        use crate::validation::{phase2_admission_error, ValidationError};
        let (tx, utxo_set) = build_collect_tx(&CollectSpec {
            era: dugite_primitives::era::Era::Babbage,
            reference_input: true,
            byron_output: false,
            v1_inline_datum: false,
            spends: vec![(0x31, 2, vec![0xde, 0xad, 0xbe, 0xef]), (0x33, 1, v1_ok())],
            mint: None,
            redeemer_order: vec![(0, 0), (0, 1)],
        });
        let result = eval_sequential(&tx, &utxo_set, 8);
        assert!(
            matches!(&result, Err(PlutusError::CollectError(m)) if m.contains("ReferenceInputsNotSupported")),
            "{result:?}"
        );
        assert!(matches!(
            phase2_admission_error(false, &result),
            Some(ValidationError::Phase2CollectError(_))
        ));
    }

    /// The same two cases on the parallel path block apply defaults to.
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn test_parallel_path_failing_script_does_not_mask_a_later_translation_failure() {
        let (tx, utxo_set) =
            build_failing_v2_then_v1_tx(dugite_primitives::era::Era::Babbage, true);
        let outcomes = run_phase2_parallel(vec![captured_item(&tx, &utxo_set, 8)]);
        assert!(
            matches!(&outcomes[0].result, Err(PlutusError::CollectError(m)) if m.contains("ReferenceInputsNotSupported")),
            "{:?}",
            outcomes[0].result
        );
        let (tx, utxo_set) =
            build_failing_v2_then_v1_tx(dugite_primitives::era::Era::Babbage, false);
        let outcomes = run_phase2_parallel(vec![captured_item(&tx, &utxo_set, 8)]);
        assert!(
            matches!(&outcomes[0].result, Err(PlutusError::EvalFailed(_))),
            "{:?}",
            outcomes[0].result
        );
    }

    // -----------------------------------------------------------------------
    // Bounded builtin arguments (CByteString / CInteger), driven through the
    // real Phase-2 consumer `evaluate_plutus_scripts` for PlutusV1, V2 and V3.
    //
    // plutus-core 1.71.0.0 (the version cardano-node 11.2.x resolves) unlifts
    // the arguments of ~36 builtins as `CByteString` (at most 65536 bytes) and
    // `CInteger` (within -2^262143 ..= 2^262143 - 1) under semantics variants
    // D/E (PV11) and, for byte strings only, F/G (PV12). Below PV11 nothing is
    // bounded. The failure happens while the argument is read, so the builtin
    // is not charged.
    // -----------------------------------------------------------------------

    /// A one-builtin probe: apply `builtin` to constant arguments, discard the
    /// result and return Unit, so that the script's verdict depends only on
    /// whether the builtin application evaluated. PlutusV1/V2 take three
    /// arguments (datum, redeemer, context), PlutusV3 one.
    fn bounds_probe_script(
        lang: u8,
        builtin: dugite_uplc::term::BuiltinId,
        args: Vec<dugite_uplc::term::Constant>,
    ) -> Vec<u8> {
        use dugite_uplc::term::Term;
        use dugite_uplc::Program;
        use std::rc::Rc;
        let mut app = Term::Builtin(builtin);
        for c in args {
            app = Term::App(Rc::new(app), Rc::new(Term::Const(c)));
        }
        let unit = Rc::new(Term::Const(dugite_uplc::term::Constant::Unit));
        // `(lam _ ()) app`: the CEK machine is call-by-value, so `app` is
        // evaluated (and may fail) before the lambda body returns Unit.
        let mut body = Term::App(Rc::new(Term::Lam(unit)), Rc::new(app));
        let (version, lams) = if lang == 3 {
            ((1, 1, 0), 1)
        } else {
            ((1, 0, 0), 3)
        };
        for _ in 0..lams {
            body = Term::Lam(Rc::new(body));
        }
        Program {
            version: dugite_uplc::program::Program::version_triple(version.0, version.1, version.2),
            term: body,
        }
        .to_cbor()
        .expect("CBOR encode failed")
    }

    /// Evaluate a spending script of the given Plutus language (1, 2 or 3)
    /// through `evaluate_plutus_scripts` at protocol major `pv`.
    fn eval_bounds_script_at(lang: u8, script_cbor: Vec<u8>, pv: u32) -> Result<(), PlutusError> {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{
            OutputDatum, PlutusData, TransactionInput, TransactionOutput,
        };
        use dugite_primitives::value::Value;

        let tx_input_hash = [0x5Au8 + lang; 32];
        let budget = (10_000_000_000u64, 10_000_000_000u64);
        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        let utxo_set;
        let input;
        match lang {
            2 => {
                let hash = script_hash_v2(&script_cbor);
                tx.raw_cbor = Some(build_conway_tx_cbor(
                    &tx_input_hash,
                    &script_cbor,
                    budget.0,
                    budget.1,
                ));
                (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &hash);
                tx.witness_set.plutus_v2_scripts = vec![script_cbor];
            }
            3 => {
                let hash = script_hash_v3(&script_cbor);
                tx.raw_cbor = Some(build_conway_tx_cbor_v3(
                    &tx_input_hash,
                    &script_cbor,
                    budget.0,
                    budget.1,
                ));
                (utxo_set, input) = build_script_utxo_set(&tx_input_hash, &hash);
                tx.witness_set.plutus_v3_scripts = vec![script_cbor];
            }
            1 => {
                // PlutusV1 has no inline datums: the output carries a datum
                // hash and the datum travels in the witness set.
                let mut tagged = vec![0x01u8];
                tagged.extend_from_slice(&script_cbor);
                let hash: [u8; 28] = *dugite_primitives::hash::blake2b_224(&tagged).as_bytes();
                let datum_cbor = vec![0xd8, 0x79, 0x80];
                let datum_hash = *dugite_primitives::hash::blake2b_256(&datum_cbor).as_bytes();
                let mut set = UtxoSet::new();
                let tx_in = TransactionInput {
                    transaction_id: Hash32::from_bytes(tx_input_hash),
                    index: 0,
                };
                set.insert(
                    tx_in.clone(),
                    TransactionOutput {
                        address: Address::Enterprise(EnterpriseAddress {
                            network: NetworkId::Mainnet,
                            payment: Credential::Script(Hash28::from_bytes(hash)),
                        }),
                        value: Value::lovelace(10_000_000),
                        datum: OutputDatum::DatumHash(Hash32::from_bytes(datum_hash)),
                        script_ref: None,
                        is_legacy: false,
                        raw_cbor: None,
                    },
                );
                use minicbor::Encoder;
                let mut buf = Vec::new();
                let mut enc = Encoder::new(&mut buf);
                enc.array(4).expect("infallible");
                enc.map(3).expect("infallible");
                enc.u8(0).expect("infallible");
                enc.array(1).expect("infallible");
                enc.array(2).expect("infallible");
                enc.bytes(&tx_input_hash).expect("infallible");
                enc.u8(0).expect("infallible");
                enc.u8(1).expect("infallible");
                enc.array(1).expect("infallible");
                enc.map(2).expect("infallible");
                enc.u8(0).expect("infallible");
                enc.bytes(&{
                    let mut a = vec![0x61u8];
                    a.extend_from_slice(&[0xBBu8; 28]);
                    a
                })
                .expect("infallible");
                enc.u8(1).expect("infallible");
                enc.u32(9_000_000).expect("infallible");
                enc.u8(2).expect("infallible");
                enc.u32(1_000_000).expect("infallible");
                enc.map(3).expect("infallible");
                enc.u8(3).expect("infallible");
                enc.array(1).expect("infallible");
                enc.bytes(&script_cbor).expect("infallible");
                enc.u8(4).expect("infallible");
                enc.array(1).expect("infallible");
                enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
                enc.array(0).expect("infallible");
                enc.u8(5).expect("infallible");
                enc.array(1).expect("infallible");
                enc.array(4).expect("infallible");
                enc.u8(0).expect("infallible");
                enc.u8(0).expect("infallible");
                enc.tag(minicbor::data::Tag::new(121)).expect("infallible");
                enc.array(0).expect("infallible");
                enc.array(2).expect("infallible");
                enc.u64(budget.1).expect("infallible");
                enc.u64(budget.0).expect("infallible");
                enc.bool(true).expect("infallible");
                enc.null().expect("infallible");
                tx.raw_cbor = Some(buf);
                utxo_set = set;
                input = tx_in;
                tx.witness_set.plutus_v1_scripts = vec![script_cbor];
                tx.witness_set.plutus_data = vec![PlutusData::Constr(0, vec![])];
            }
            other => panic!("unsupported Plutus language {other}"),
        }
        tx.body.inputs = vec![input];
        evaluate_plutus_scripts(&tx, &utxo_set, None, budget, &SlotConfig::preview(), pv)
    }

    /// `(language, pv)` pairs of the matrix: every ledger language at PV10
    /// (variants A/B/C: nothing bounded), PV11 (D/E) and PV12 (F/G).
    fn bounds_matrix() -> Vec<(u8, u32)> {
        let mut v = Vec::new();
        for lang in [1u8, 2, 3] {
            for pv in [10u32, 11, 12] {
                v.push((lang, pv));
            }
        }
        v
    }

    /// The failure is the unlift bound, not some other evaluation error: the
    /// message is Haskell's `operationalUnliftingError` text.
    fn is_bounds_failure(msg: &str) -> bool {
        msg.contains("ByteString overflow") || msg.contains("Integer out of bounds")
    }

    fn bs_const(len: usize) -> dugite_uplc::term::Constant {
        dugite_uplc::term::Constant::ByteString(vec![0x41; len].into())
    }

    fn int_const(n: num_bigint::BigInt) -> dugite_uplc::term::Constant {
        dugite_uplc::term::Constant::Integer(n.into())
    }

    fn pow2_big(e: u64) -> num_bigint::BigInt {
        num_bigint::BigInt::from(1) << e
    }

    /// Run one probe over the whole matrix and check the verdict at each
    /// `(language, pv)`. `rejected_from_pv11` and `rejected_at_pv12` say
    /// whether the probe must fail at PV11 (variants D/E) and PV12 (F/G);
    /// PV10 must always accept.
    fn assert_probe(
        label: &str,
        builtin: dugite_uplc::term::BuiltinId,
        args: &dyn Fn() -> Vec<dugite_uplc::term::Constant>,
        rejected_at_pv11: bool,
        rejected_at_pv12: bool,
    ) {
        for (lang, pv) in bounds_matrix() {
            let script = bounds_probe_script(lang, builtin, args());
            let r = eval_bounds_script_at(lang, script, pv);
            let should_fail = match pv {
                11 => rejected_at_pv11,
                12 => rejected_at_pv12,
                _ => false,
            };
            if should_fail {
                assert!(
                    matches!(&r, Err(PlutusError::EvalFailed(m)) if is_bounds_failure(m)),
                    "{label}: PlutusV{lang} at PV{pv} must fail on the argument bound, got {r:?}"
                );
            } else {
                assert!(
                    r.is_ok(),
                    "{label}: PlutusV{lang} at PV{pv} must evaluate, got {r:?}"
                );
            }
        }
    }

    #[test]
    fn bounded_bytestring_equals_byte_string_over_65536_fails_from_pv11() {
        use dugite_uplc::term::BuiltinId;
        assert_probe(
            "equalsByteString 65537/65537",
            BuiltinId::EqualsByteString,
            &|| vec![bs_const(65_537), bs_const(65_537)],
            true,
            true,
        );
        // One byte over the bound in a single argument is enough.
        assert_probe(
            "equalsByteString 0/65537",
            BuiltinId::EqualsByteString,
            &|| vec![bs_const(0), bs_const(65_537)],
            true,
            true,
        );
    }

    #[test]
    fn bounded_bytestring_index_byte_string_over_65536_fails_from_pv11() {
        use dugite_uplc::term::BuiltinId;
        assert_probe(
            "indexByteString 65537 0",
            BuiltinId::IndexByteString,
            &|| vec![bs_const(65_537), int_const(0.into())],
            true,
            true,
        );
    }

    #[test]
    fn bounded_bytestring_exactly_65536_is_accepted_everywhere() {
        use dugite_uplc::term::BuiltinId;
        assert_probe(
            "equalsByteString 65536/65536",
            BuiltinId::EqualsByteString,
            &|| vec![bs_const(65_536), bs_const(65_536)],
            false,
            false,
        );
        assert_probe(
            "indexByteString 65536 65535",
            BuiltinId::IndexByteString,
            &|| vec![bs_const(65_536), int_const(65_535.into())],
            false,
            false,
        );
    }

    /// `lengthOfByteString` keeps a plain `ByteString` argument in Haskell:
    /// a 65537-byte constant is fine there, so the script is not rejected for
    /// merely carrying one.
    #[test]
    fn bounded_bytestring_length_of_byte_string_is_unbounded() {
        use dugite_uplc::term::BuiltinId;
        assert_probe(
            "lengthOfByteString 65537",
            BuiltinId::LengthOfByteString,
            &|| vec![bs_const(65_537)],
            false,
            false,
        );
    }

    #[test]
    fn bounded_integer_add_integer_at_2_pow_262143_fails_at_pv11_only() {
        use dugite_uplc::term::BuiltinId;
        // CInteger applies to variants D/E (PV11), not to F/G (PV12).
        assert_probe(
            "addInteger 2^262143 0",
            BuiltinId::AddInteger,
            &|| vec![int_const(pow2_big(262_143)), int_const(0.into())],
            true,
            false,
        );
        // The second argument is bounded too.
        assert_probe(
            "addInteger 0 2^262143",
            BuiltinId::AddInteger,
            &|| vec![int_const(0.into()), int_const(pow2_big(262_143))],
            true,
            false,
        );
    }

    #[test]
    fn bounded_integer_boundaries_are_inclusive() {
        use dugite_uplc::term::BuiltinId;
        // Largest and smallest in-range integers: accepted everywhere.
        assert_probe(
            "addInteger (2^262143 - 1) 0",
            BuiltinId::AddInteger,
            &|| vec![int_const(pow2_big(262_143) - 1), int_const(0.into())],
            false,
            false,
        );
        assert_probe(
            "addInteger (-2^262143) 0",
            BuiltinId::AddInteger,
            &|| vec![int_const(-pow2_big(262_143)), int_const(0.into())],
            false,
            false,
        );
        // One below the minimum: out of bounds at PV11 only.
        assert_probe(
            "addInteger (-2^262143 - 1) 0",
            BuiltinId::AddInteger,
            &|| {
                vec![
                    int_const(-pow2_big(262_143) - num_bigint::BigInt::from(1)),
                    int_const(0.into()),
                ]
            },
            true,
            false,
        );
    }

    /// `equalsInteger` keeps plain `Integer` arguments in Haskell, so even a
    /// 2^262143 argument evaluates at every PV.
    #[test]
    fn bounded_integer_equals_integer_is_unbounded() {
        use dugite_uplc::term::BuiltinId;
        assert_probe(
            "equalsInteger 2^262143 2^262143",
            BuiltinId::EqualsInteger,
            &|| vec![int_const(pow2_big(262_143)), int_const(pow2_big(262_143))],
            false,
            false,
        );
    }

    /// Results are not bounded: `appendByteString` of two in-bounds 65536-byte
    /// strings yields 131072 bytes, which is fine; it only fails when such a
    /// result is passed to a bounded builtin. `multiplyInteger` likewise.
    #[test]
    fn bounded_results_are_not_bounded_but_reuse_as_an_argument_is() {
        use dugite_uplc::term::{BuiltinId, Constant, Term};
        use dugite_uplc::Program;
        use std::rc::Rc;
        let app2 = |b: BuiltinId, x: Term, y: Term| {
            Term::App(
                Rc::new(Term::App(Rc::new(Term::Builtin(b)), Rc::new(x))),
                Rc::new(y),
            )
        };
        let big = || Term::Const(bs_const(65_536));
        let appended = || app2(BuiltinId::AppendByteString, big(), big());
        let unit_after = |t: Term| {
            Term::App(
                Rc::new(Term::Lam(Rc::new(Term::Const(Constant::Unit)))),
                Rc::new(t),
            )
        };
        for (label, term, fails_at_pv11) in [
            // The 131072-byte result is produced and discarded: fine.
            ("append result discarded", unit_after(appended()), false),
            // ... but handing it to equalsByteString unlifts it as CByteString.
            (
                "append result reused as an argument",
                unit_after(app2(BuiltinId::EqualsByteString, appended(), big())),
                true,
            ),
            // `lengthOfByteString` takes a plain ByteString.
            (
                "append result measured by lengthOfByteString",
                unit_after(Term::App(
                    Rc::new(Term::Builtin(BuiltinId::LengthOfByteString)),
                    Rc::new(appended()),
                )),
                false,
            ),
        ] {
            for (lang, pv) in bounds_matrix() {
                let (version, lams) = if lang == 3 {
                    ((1, 1, 0), 1)
                } else {
                    ((1, 0, 0), 3)
                };
                let mut body = term.clone();
                for _ in 0..lams {
                    body = Term::Lam(Rc::new(body));
                }
                let script = Program {
                    version: dugite_uplc::program::Program::version_triple(
                        version.0, version.1, version.2,
                    ),
                    term: body,
                }
                .to_cbor()
                .expect("CBOR encode failed");
                let r = eval_bounds_script_at(lang, script, pv);
                if fails_at_pv11 && pv >= 11 {
                    assert!(
                        matches!(&r, Err(PlutusError::EvalFailed(m)) if is_bounds_failure(m)),
                        "{label}: PlutusV{lang} at PV{pv}: {r:?}"
                    );
                } else {
                    assert!(r.is_ok(), "{label}: PlutusV{lang} at PV{pv}: {r:?}");
                }
            }
        }
    }

    /// Builtin positions that Haskell unlifts as `CInteger` / `CByteString`,
    /// at PV11 (variants D/E) for PlutusV2 and PlutusV3. Each row is checked
    /// twice through the real Phase-2 path: with every argument in bounds the
    /// script evaluates (the control, which proves the builtin call itself
    /// is valid), and with one argument over the bound it fails. The rows
    /// are the builtins whose valid in-bounds call returns without a builtin
    /// error; the full position list, including the signature verifiers, is
    /// pinned in `dugite_uplc::builtin::unlift_bounds` (the Schnorr verifier is
    /// only there, since a valid in-bounds call needs a real curve point).
    #[test]
    fn bounded_builtin_positions_fail_only_when_over_the_bound() {
        use dugite_uplc::term::BuiltinId::*;
        use dugite_uplc::term::{BuiltinId, Constant};
        let one = || int_const(1.into());
        let flag = || Constant::Bool(false);
        let bs = bs_const;
        let big = || bs_const(65_537);
        let ok = || bs_const(65_536);
        let big_int = || int_const(pow2_big(262_143));
        let ok_int = || int_const(pow2_big(262_143) - 1);
        // (builtin, in-bounds arguments, over-bound arguments, integer bound?)
        let cases: Vec<(BuiltinId, Vec<Constant>, Vec<Constant>, bool)> = vec![
            (
                AddInteger,
                vec![ok_int(), one()],
                vec![big_int(), one()],
                true,
            ),
            (
                SubtractInteger,
                vec![one(), ok_int()],
                vec![one(), big_int()],
                true,
            ),
            (
                MultiplyInteger,
                vec![ok_int(), one()],
                vec![big_int(), one()],
                true,
            ),
            (
                DivideInteger,
                vec![ok_int(), one()],
                vec![big_int(), one()],
                true,
            ),
            (
                QuotientInteger,
                vec![one(), ok_int()],
                vec![one(), big_int()],
                true,
            ),
            (
                RemainderInteger,
                vec![ok_int(), one()],
                vec![big_int(), one()],
                true,
            ),
            (
                ModInteger,
                vec![one(), ok_int()],
                vec![one(), big_int()],
                true,
            ),
            (
                LessThanInteger,
                vec![ok_int(), one()],
                vec![big_int(), one()],
                true,
            ),
            (
                LessThanEqualsInteger,
                vec![one(), ok_int()],
                vec![one(), big_int()],
                true,
            ),
            (
                AppendByteString,
                vec![ok(), bs(1)],
                vec![big(), bs(1)],
                false,
            ),
            (ConsByteString, vec![one(), ok()], vec![one(), big()], false),
            (
                SliceByteString,
                vec![one(), one(), ok()],
                vec![one(), one(), big()],
                false,
            ),
            (
                IndexByteString,
                vec![ok(), one()],
                vec![big(), one()],
                false,
            ),
            (
                EqualsByteString,
                vec![bs(1), ok()],
                vec![bs(1), big()],
                false,
            ),
            (
                LessThanByteString,
                vec![ok(), bs(1)],
                vec![big(), bs(1)],
                false,
            ),
            (
                LessThanEqualsByteString,
                vec![bs(1), ok()],
                vec![bs(1), big()],
                false,
            ),
            (Sha2_256, vec![ok()], vec![big()], false),
            (Sha3_256, vec![ok()], vec![big()], false),
            (Blake2b_256, vec![ok()], vec![big()], false),
            (Blake2b_224, vec![ok()], vec![big()], false),
            (Keccak_256, vec![ok()], vec![big()], false),
            (Ripemd_160, vec![ok()], vec![big()], false),
            (
                VerifyEd25519Signature,
                vec![bs(32), ok(), bs(64)],
                vec![bs(32), big(), bs(64)],
                false,
            ),
            (DecodeUtf8, vec![ok()], vec![big()], false),
            (
                ByteStringToInteger,
                vec![flag(), bs(1_000)],
                vec![flag(), big()],
                false,
            ),
            (
                AndByteString,
                vec![flag(), ok(), bs(1)],
                vec![flag(), big(), bs(1)],
                false,
            ),
            (
                OrByteString,
                vec![flag(), bs(1), ok()],
                vec![flag(), bs(1), big()],
                false,
            ),
            (
                XorByteString,
                vec![flag(), ok(), bs(1)],
                vec![flag(), big(), bs(1)],
                false,
            ),
            (ComplementByteString, vec![ok()], vec![big()], false),
            (ReadBit, vec![ok(), one()], vec![big(), one()], false),
            (CountSetBits, vec![ok()], vec![big()], false),
            (FindFirstSetBit, vec![ok()], vec![big()], false),
            (
                Bls12_381_G1_HashToGroup,
                vec![ok(), bs(1)],
                vec![big(), bs(1)],
                false,
            ),
            (
                Bls12_381_G2_HashToGroup,
                vec![ok(), bs(1)],
                vec![big(), bs(1)],
                false,
            ),
        ];
        for (builtin, in_bounds, over, integer_bound) in cases {
            for lang in [2u8, 3] {
                let control = eval_bounds_script_at(
                    lang,
                    bounds_probe_script(lang, builtin, in_bounds.clone()),
                    11,
                );
                assert!(
                    control.is_ok(),
                    "{builtin:?} PlutusV{lang} control with in-bounds arguments: {control:?}"
                );
                let r = eval_bounds_script_at(
                    lang,
                    bounds_probe_script(lang, builtin, over.clone()),
                    11,
                );
                assert!(
                    matches!(&r, Err(PlutusError::EvalFailed(m)) if is_bounds_failure(m)),
                    "{builtin:?} PlutusV{lang} at PV11 must fail on the argument bound: {r:?}"
                );
                // PV10 (variants B/C): the same arguments are accepted.
                let r10 = eval_bounds_script_at(
                    lang,
                    bounds_probe_script(lang, builtin, over.clone()),
                    10,
                );
                // Below PV11 the argument bound does not exist: the call may
                // still fail for another reason (the builtin is not yet
                // available to the language, or its own cost exhausts the
                // budget), but never on the bound.
                assert!(
                    !matches!(&r10, Err(PlutusError::EvalFailed(m)) if is_bounds_failure(m)),
                    "{builtin:?} PlutusV{lang} at PV10 must not be bounded: {r10:?}"
                );
                // PV12 (variants F/G): bytestrings stay bounded, integers do not.
                let r12 = eval_bounds_script_at(
                    lang,
                    bounds_probe_script(lang, builtin, over.clone()),
                    12,
                );
                // Only the byte-string bound survives into PV12.
                assert_eq!(
                    matches!(&r12, Err(PlutusError::EvalFailed(m)) if is_bounds_failure(m)),
                    !integer_bound,
                    "{builtin:?} PlutusV{lang} at PV12: {r12:?}"
                );
            }
        }
    }
}
