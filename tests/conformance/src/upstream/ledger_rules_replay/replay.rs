//! Replay one LEDGER / NEWEPOCH vector end to end: decode, import, apply
//! through dugite's production path, project both sides, compare.
//!
//! The result is a [`Verdict`]: `Match`, `AgreedReject`, or an *observed result*
//! string that the expected-results contract records and later runs must
//! reproduce exactly (see [`expected`](super::expected)).
//!
//! ## Like with like
//!
//! * **post-state** — dugite after the apply vs Haskell's `st_out`;
//! * **precondition** (`pre=`) — dugite right after the import vs Haskell's `st`,
//!   including the transition INPUTS the import drops (`inputs:*`). A difference
//!   here is something the production importer does not carry across, so a
//!   post-state difference is not mistaken for a rule divergence;
//! * **acceptance** — see below.
//!
//! ## Accept / reject
//!
//! * LEDGER: dugite's verdict is its VALIDATOR's (`validate_transaction_with_context`
//!   on the imported pre-state), never `apply_block`'s: for a confirmed block
//!   `apply_block` logs a Phase-1 failure and applies the transaction anyway
//!   (#1131). The validator's error list goes into the observed result.
//! * `st_out` present (Haskell accepted) and the validator rejects: a divergence,
//!   whatever the post-state looks like.
//! * `st_out` absent (Haskell rejected) and the predicate failures dumped (a capture of
//!   cardano-node 12.0.1's cardano-ledger): dugite's failures, as its node would send them, must
//!   be the same bytes ([`compare_reasons`]). Then the verdict is [`Verdict::SameReject`], else a
//!   divergence.
//! * `st_out` absent and no failures (a capture of 11.2's): the dump does not say WHICH predicate
//!   failed, so a validator rejection is recorded as `AgreedReject` with dugite's
//!   reason, not as a proof that the two reasons agree. A validator that accepts is
//!   a divergence.
//! * A panic is a harness error, never a verdict.
//! * A transaction dugite's WIRE decoder refuses (a LEDGER signal that does not
//!   decode) is [`Verdict::DecodeReject`]. ImpSpec builds transactions in memory and
//!   never decodes them, so Haskell's STS verdict in the dump is NOT the Haskell
//!   node's: the node's wire decoder can refuse bytes the rule accepted (a metadata
//!   leaf over 64 bytes, `Metadata.hs` `decodeMetadatum`) or rejected (a
//!   `HardForkInitiation` to protocol version 13). The observed result says which
//!   (`DECODE_REJECT` where `st_out` is absent, `DECODE_REJECT_RULE_ACCEPTED` where it
//!   is present) and carries the SHA-256 of the signal bytes. The gate accepts it
//!   only for a vector named in `expected::DECODE_REJECT_VECTORS` with that exact
//!   rule verdict, signal digest, corpus and decode error, AND recorded in the file:
//!   the review is of exact bytes the Haskell wire decoder refuses, which no dugite
//!   change can move. Anything else, in particular a decode failure on an unlisted
//!   vector Haskell accepted (a dugite false reject), is a harness error.
//! * NEWEPOCH has no validator; `apply_block` returning an error is the verdict.

use sha2::{Digest, Sha256};

use crate::upstream::ledger_rules_replay::apply::{
    apply_ledger, apply_newepoch, import_state, list_members, Applied, ValidatorVerdict,
};
use crate::upstream::ledger_rules_replay::bridge::decode_epoch_no;
use crate::upstream::ledger_rules_replay::compare::{compare_projections, CompareResult};
use crate::upstream::ledger_rules_replay::expected::import_refused_observed;
use crate::upstream::ledger_rules_replay::imp_state::{decode_imp_state, RuleKind};
use crate::upstream::ledger_rules_replay::project::{from_dugite, from_haskell, Projection, Scope};
use crate::upstream::ledger_rules_replay::vector::ImpVector;
use dugite_ledger::LedgerState;

/// What the replay concluded for one vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// dugite agrees with Haskell on every compared field.
    Match,
    /// Haskell rejected and dugite's validator rejects with the same predicate failures.
    SameReject,
    /// Haskell rejected and dugite's validator rejects too; carries dugite's
    /// reason (Haskell's predicate is not in the dump).
    AgreedReject(String),
    /// A divergence, as the observed-result string the contract records.
    Diverges(String),
    /// The harness could not run the vector (a decode failure of anything but a
    /// rejected-by-Haskell signal, a panic and the like). Never recordable: the
    /// gate fails on it.
    HarnessError(String),
    /// dugite's wire decoder refuses the signal, so no validator ran. Carries the
    /// observed-result string ([`decode_reject_observed`]), which records whether
    /// Haskell's rule accepted the vector and the signal's SHA-256. Recordable only
    /// for a vector in `expected::DECODE_REJECT_VECTORS` reviewed with exactly that
    /// result; see the gate.
    DecodeReject(String),
    /// The importer refuses the vector's pre-state, so nothing was compared. Recordable only for
    /// the refusal reviewed in `expected::IMPORT_REFUSED_CONSTITUTION`.
    ImportRefused(String),
}

/// Predicate failures, each in its CBOR.
pub type Failures = Vec<Vec<u8>>;

/// A replayed vector with the evidence behind its verdict.
#[derive(Debug)]
pub struct Replay {
    pub kind: RuleKind,
    pub verdict: Verdict,
    /// The post-state comparison, when dugite accepted and Haskell produced a
    /// state.
    pub post: Option<CompareResult>,
    /// The import-fidelity comparison (dugite after import vs Haskell `st`).
    pub pre: CompareResult,
    /// dugite's validator verdict (LEDGER).
    pub validator: Option<ValidatorVerdict>,
    /// The predicate failures of dugite and of Haskell, where both refused and the dump has them.
    pub reasons: Option<(Failures, Failures)>,
    /// Why dugite refuses the block with the signal, where it does.
    pub refusal: Option<String>,
    /// dugite's post-state, when it accepted. Kept so a test can perturb it.
    pub dugite_state: Option<Box<LedgerState>>,
    /// Haskell's post-state projection (`st_out`), when present.
    pub haskell_post: Option<Projection>,
}

/// `Some(kind)` for the two rules this module replays.
pub fn rule_kind(rule: &str) -> Option<RuleKind> {
    let upper = rule.to_uppercase();
    if upper.contains("NEWEPOCH") {
        Some(RuleKind::NewEpoch)
    } else if upper.ends_with("LEDGER") {
        Some(RuleKind::Ledger)
    } else {
        None
    }
}

/// A hook that mutates dugite's post-state before it is projected. Used only by
/// tests that prove the comparison goes red on a perturbed state.
pub type PostHook<'a> = &'a (dyn Fn(&mut LedgerState) + Sync);

/// Replay `vec`. Returns `None` when its rule is not replayed here.
pub fn replay_vector(vec: &ImpVector) -> Option<Replay> {
    replay_vector_with(vec, None)
}

/// [`replay_vector`] with an optional post-state hook.
///
/// Every replay runs on a FRESH thread, and that is what makes the verdict
/// independent of what was replayed before it. `LedgerState::apply_block` sets the
/// thread-local `SKIP_PHASE2_EVAL` flag (`apply.rs`, `suppress_phase2_eval`) and
/// restores it only on the success path; an early `return Err` / `?` leaves it set
/// on that thread, so the NEXT transaction validated on the same thread skips
/// Phase-2 evaluation and gets a different verdict. A vector replayed after one
/// that failed inside `apply_block` therefore saw a different validator verdict
/// than it does cold (observed on `LEDGER/test_7892`, `7945`, `7975`, ...). A fresh
/// thread starts with the flag clear, so no child process is needed. The defect
/// itself is #1193; keep this isolation until it is fixed.
pub fn replay_vector_with(vec: &ImpVector, hook: Option<PostHook<'_>>) -> Option<Replay> {
    let kind = rule_kind(&vec.rule)?;
    let replay = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("imp-replay".into())
            .stack_size(64 * 1024 * 1024)
            .spawn_scoped(scope, || replay_inner(vec, kind, hook))
            .expect("spawn replay thread")
            .join()
    });
    Some(replay.unwrap_or_else(|_| harness_error(kind, "replay thread panicked".into())))
}

/// Where a failure is, by its leading constructor tags: `[1, [0, [5, ..]]]` is `1.0.5`. One that
/// dugite can only tell as text is `text`.
fn failure_path(failure: &[u8]) -> String {
    let mut d = minicbor::Decoder::new(failure);
    let mut path = Vec::new();
    while let Ok(Some(len)) = d.array() {
        let Ok(tag) = d.u64() else { break };
        if path.is_empty() && matches!(d.datatype(), Ok(minicbor::data::Type::String)) {
            return "text".into();
        }
        path.push(tag.to_string());
        // `[tag, failure]` of LEDGER and UTXOW wraps another one; below them are values.
        if len != 2 || path.len() == 3 {
            break;
        }
    }
    path.join(".")
}

/// What differs between the predicate failures of both sides, or `None`.
///
/// The bytes of every failure have to be equal, with all the values in them, and the order:
/// small-steps adds a new failure at the end, whatever the depth of the rule (cardano-ledger 12.0.1
/// `Control/State/Transition/Extended.hs` L722-738), so LEDGER alone gives the list that a node
/// sends, whose MEMPOOL calls it. That holds for every era.
pub fn compare_reasons(dugite: &[Vec<u8>], haskell: &[Vec<u8>]) -> Option<String> {
    let mut ours: Vec<&Vec<u8>> = dugite.iter().collect();
    let mut theirs: Vec<&Vec<u8>> = haskell.iter().collect();
    let same_order = ours == theirs;
    ours.sort();
    theirs.sort();
    let what = match (ours == theirs, same_order) {
        (true, true) => return None,
        (true, false) => "REASON_ORDER",
        (false, _) => "REASON_DIFFERS",
    };
    let paths = |failures: &[Vec<u8>]| {
        let paths: Vec<_> = failures.iter().map(|f| failure_path(f)).collect();
        paths.join("+")
    };
    Some(format!(
        "{what} dugite={} haskell={}",
        paths(dugite),
        paths(haskell)
    ))
}

fn harness_error(kind: RuleKind, msg: String) -> Replay {
    Replay {
        kind,
        verdict: Verdict::HarnessError(msg),
        post: None,
        pre: CompareResult::default(),
        validator: None,
        reasons: None,
        refusal: None,
        dugite_state: None,
        haskell_post: None,
    }
}

fn digest_of(parts: &[String]) -> String {
    let h = Sha256::digest(parts.join("\n").as_bytes());
    h.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// What Haskell's STS rule did with a vector, as the dump shows it (`st_out`
/// present = accepted). Not the Haskell node's verdict: see the module doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaskellRule {
    Accepted,
    Rejected,
}

/// Lower-case hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The observed result for a signal dugite's wire decoder refuses: the class
/// (`DECODE_REJECT` where Haskell's rule rejected, `DECODE_REJECT_RULE_ACCEPTED`
/// where it accepted), the decode error's text flattened to one line (it is a TSV
/// column) with `#` replaced so it cannot be read as the digest separator, the
/// signal's SHA-256, then a digest of the UNflattened text and the signal digest.
/// A changed decode error, signal or rule verdict changes the result.
pub fn decode_reject_observed(msg: &str, sig_sha256: &str, rule: HaskellRule) -> String {
    let text: String = msg
        .chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            '#' => '?',
            c => c,
        })
        .collect();
    let class = match rule {
        HaskellRule::Rejected => "DECODE_REJECT",
        HaskellRule::Accepted => "DECODE_REJECT_RULE_ACCEPTED",
    };
    format!(
        "{class} tx-decode={} sig={sig_sha256} #{}",
        text.trim(),
        digest_of(&[msg.to_string(), sig_sha256.to_string()])
    )
}

fn kinds_or(c: &CompareResult, empty: &str) -> String {
    let k = c.kinds();
    if k.is_empty() {
        empty.to_string()
    } else {
        k.join(",")
    }
}

/// A short digest of an entire projection.
fn projection_digest(p: &Projection) -> String {
    let mut lines = Vec::new();
    for (g, m) in &p.groups {
        for (k, v) in m {
            lines.push(format!("{g}|{k}|{v}"));
        }
    }
    digest_of(&lines)
}

fn replay_inner(vec: &ImpVector, kind: RuleKind, hook: Option<PostHook<'_>>) -> Replay {
    // Decode `st` twice: once to project (borrowed), once consumed by the import.
    let st_for_projection = match decode_imp_state(kind, &vec.st_cbor, vec) {
        Ok(s) => s,
        Err(e) => return harness_error(kind, format!("st decode: {e}")),
    };
    let st_for_import = match decode_imp_state(kind, &vec.st_cbor, vec) {
        Ok(s) => s,
        Err(e) => return harness_error(kind, format!("st decode: {e}")),
    };
    let haskell_pre = from_haskell(&st_for_projection, Scope::Pre);

    let (imported, env_slot) = match import_state(st_for_import) {
        Ok(imported) => imported,
        Err(e) => {
            let mut refused = harness_error(kind, e.clone());
            refused.verdict = Verdict::ImportRefused(import_refused_observed(&e));
            return refused;
        }
    };
    let dugite_pre = from_dugite(&imported, kind, Scope::Pre);
    let pre = compare_projections(&dugite_pre, &haskell_pre);

    // (validator verdict, predicate failures, apply result)
    let (validator, failures, applied) = match kind {
        RuleKind::Ledger => {
            let run = apply_ledger(imported, vec, env_slot);
            (run.validator, run.failures, run.applied)
        }
        RuleKind::NewEpoch => match decode_epoch_no(&vec.sig_cbor) {
            Ok(e) => (None, vec![], apply_newepoch(imported, e)),
            Err(e) => return harness_error(kind, format!("sig decode: {e}")),
        },
    };
    if let Applied::Harness(msg) = &applied {
        return harness_error(kind, msg.clone());
    }
    if let Applied::TxDecodeRejected(msg) = &applied {
        // Judged by the gate against the reviewed list; see the module doc. A decode
        // failure on a vector Haskell's rule accepted is recordable only as an exact,
        // listed `DECODE_REJECT_RULE_ACCEPTED`.
        let rule = if vec.st_out_cbor.is_some() {
            HaskellRule::Accepted
        } else {
            HaskellRule::Rejected
        };
        return Replay {
            kind,
            verdict: Verdict::DecodeReject(decode_reject_observed(
                msg,
                &sha256_hex(&vec.sig_cbor),
                rule,
            )),
            post: None,
            pre,
            validator: None,
            reasons: None,
            refusal: None,
            dugite_state: None,
            haskell_post: None,
        };
    }

    let refusal = match &applied {
        Applied::Rejected(_, text) => Some(text.clone()),
        _ => None,
    };
    let mk = |verdict, post, state, haskell_post| Replay {
        kind,
        verdict,
        post,
        pre: pre.clone(),
        validator: validator.clone(),
        reasons: None,
        refusal: refusal.clone(),
        dugite_state: state,
        haskell_post,
    };

    let v_rejects = validator.as_ref().is_some_and(|v| !v.accepts());
    let v_class = validator
        .as_ref()
        .map(|v| v.class_string())
        .unwrap_or_else(|| "n/a".into());
    let v_details = validator
        .as_ref()
        .map(|v| v.details.clone())
        .unwrap_or_default();

    match (&vec.st_out_cbor, applied) {
        (_, Applied::Harness(_) | Applied::TxDecodeRejected(_)) => unreachable!("handled above"),

        // ── Haskell rejected ────────────────────────────────────────────────
        (None, applied) => {
            let haskell_failures = match vec.failures_cbor.as_deref().map(list_members) {
                Some(Err(e)) => return harness_error(kind, format!("failures decode: {e}")),
                Some(Ok(failures)) => Some(failures),
                None => None,
            };
            if let (true, Some(theirs)) = (v_rejects, &haskell_failures) {
                let verdict = match compare_reasons(&failures, theirs) {
                    // An import that is not faithful is pinned also where the outcome agrees.
                    None if pre.matches() => Verdict::SameReject,
                    differs => {
                        let mut parts: Vec<_> = failures.iter().map(hex::encode).collect();
                        parts.push("--haskell--".into());
                        parts.extend(theirs.iter().map(hex::encode));
                        parts.push("--pre--".into());
                        parts.extend(pre.digest_lines());
                        Verdict::Diverges(format!(
                            "{} pre={} #{}",
                            differs.unwrap_or_else(|| "SAME_REJECT".into()),
                            kinds_or(&pre, "none"),
                            digest_of(&parts)
                        ))
                    }
                };
                Replay {
                    reasons: Some((failures.clone(), theirs.clone())),
                    ..mk(verdict, None, None, None)
                }
            } else if v_rejects {
                // Haskell's predicate is not in the dump: record dugite's reason.
                // The digest covers every validator error WITH its values and the
                // import diff, so a swap between reasons that share a class name
                // (e.g. the several Phase2CollectError messages) changes the entry.
                let mut parts = vec![v_class.clone()];
                parts.extend(v_details.clone());
                parts.push("--pre--".into());
                parts.extend(pre.digest_lines());
                mk(
                    Verdict::AgreedReject(format!(
                        "AGREED_REJECT validator={v_class} pre={} #{}",
                        kinds_or(&pre, "none"),
                        digest_of(&parts)
                    )),
                    None,
                    None,
                    None,
                )
            } else {
                let (apply_note, state_digest) = match &applied {
                    Applied::Accepted(s) => (
                        "applied".to_string(),
                        projection_digest(&from_dugite(s, kind, Scope::Post)),
                    ),
                    Applied::Rejected(c, _) => (format!("apply_rejected={c}"), String::new()),
                    Applied::Harness(_) | Applied::TxDecodeRejected(_) => unreachable!(),
                };
                let mut parts = vec![v_class.clone(), apply_note.clone(), state_digest];
                parts.extend(pre.digest_lines());
                mk(
                    Verdict::Diverges(format!(
                        "ACCEPTED_BY_DUGITE_REJECTED_BY_HASKELL validator={v_class} {apply_note} pre={} #{}",
                        kinds_or(&pre, "none"),
                        digest_of(&parts)
                    )),
                    None,
                    None,
                    None,
                )
            }
        }

        // ── Haskell accepted, dugite's apply failed ─────────────────────────
        (Some(_), Applied::Rejected(class, _)) => {
            let mut parts = vec![v_class.clone(), class.clone()];
            parts.extend(v_details.clone());
            parts.extend(pre.digest_lines());
            mk(
                Verdict::Diverges(format!(
                    "REJECTED_BY_DUGITE validator={v_class} apply={class} pre={} #{}",
                    kinds_or(&pre, "none"),
                    digest_of(&parts)
                )),
                None,
                None,
                None,
            )
        }

        // ── Haskell accepted, dugite applied ────────────────────────────────
        (Some(out), Applied::Accepted(mut state)) => {
            let st_out = match decode_imp_state(kind, out, vec) {
                Ok(s) => s,
                Err(e) => return harness_error(kind, format!("st_out decode: {e}")),
            };
            if let Some(h) = hook {
                h(&mut state);
            }
            let haskell_post = from_haskell(&st_out, Scope::Post);
            let dugite_post = from_dugite(&state, kind, Scope::Post);
            let post = compare_projections(&dugite_post, &haskell_post);

            let verdict = if v_rejects || !post.matches() {
                let mut parts = vec![v_class.clone()];
                parts.extend(v_details.clone());
                parts.extend(post.digest_lines());
                parts.push("--pre--".into());
                parts.extend(pre.digest_lines());
                Verdict::Diverges(format!(
                    "{} post={} pre={} #{}",
                    if v_rejects {
                        format!("VALIDATOR_REJECTS validator={v_class}")
                    } else {
                        "STATE_MISMATCH".to_string()
                    },
                    kinds_or(
                        &post,
                        if post.matches() {
                            "none"
                        } else {
                            "not-comparable"
                        }
                    ),
                    kinds_or(&pre, "none"),
                    digest_of(&parts)
                ))
            } else {
                Verdict::Match
            };
            mk(verdict, Some(post), Some(state), Some(haskell_post))
        }
    }
}
