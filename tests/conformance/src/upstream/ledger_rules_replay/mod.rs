//! ImpSpec ledger-rule vectors.
//!
//! * **LEDGER and NEWEPOCH are APPLIED and COMPARED.** Each vector's state is
//!   decoded with the production Haskell-snapshot decoder, imported through
//!   `LedgerState::from_haskell_snapshot`, the signal is applied through
//!   `LedgerState::apply_block` (`ValidateAll`), and the result is compared with
//!   Haskell's `st_out` over an enumerated field list (`project.rs`, which also
//!   lists what is NOT compared and why). Known divergences are pinned in
//!   `tests/conformance/expected/ledger_rules_replay.tsv` (`expected.rs`), each
//!   linked to an open issue. See `imp_state.rs`, `apply.rs`, `replay.rs`, `compare.rs`.
//!   * LEDGER accept/reject is dugite's VALIDATOR's verdict, not `apply_block`'s
//!     (which applies Phase-1-invalid transactions of a confirmed block, #1131). A
//!     vector that Haskell rejected with its predicate failures in the dump (12.0.1) must
//!     be rejected with the same failures. One without them (11.2) is an `AGREED_REJECT`
//!     carrying dugite's reason when the validator rejects, and a divergence when it
//!     accepts. A panic or decode failure is a harness error.
//!   * NEWEPOCH exercises ratification, enactment and proposal expiry through the
//!     DRep pulser the import maps (`cgsDRepPulsingState`), the future parameters and
//!     the committee's `SNothing` state. The import must accept the reward update
//!     `nesRu`, but the replay computes its own (see `apply.rs`), so a vector that
//!     differs lists `pre=inputs:nes_ru` as well.
//!   * Each vector is gated by its own generated test; the umbrella
//!     `ledger_rules_apply_and_compare` checks the contract as a whole, and the
//!     ignored `ledger_rules_replay_report` (`just ledger-rules-replay-report`)
//!     replays everything (one fresh thread per vector) for the summary and for
//!     regenerating the file (local only; refuses under CI).
//! * **The other rules are DECODE-ONLY**: POOL, CERT, CERTS, DELEG, GOVCERT, GOV,
//!   ENACT and RATIFY (ExecSpecRule states, which are not a `NewEpochState`) get a
//!   signal-shape check in `runner.rs`; nothing is applied or compared.
//!
//! `ctx` is not read by the replay: an STS transition is `TRC (env, st, sig)`, and
//! for LEDGER `env` is the `LedgerEnv` (slot, epoch, protocol parameters, pots)
//! while NEWEPOCH's `env` is `()`.
//!
//! ## Corpus generation: patched ImpSpec (official Haskell test vectors)
//!
//! The corpus is produced by patching the official cardano-ledger ImpSpec
//! conformance machinery to dump ALL test cases when `CONFORMANCE_CBOR_DUMP_PATH`
//! is set (not just Haskell/Agda divergences).
//!
//! At the cardano-ledger of cardano-node 12.0.1 one file is patched,
//! `Conformance/ImpTest.hs`, and only LEDGER and NEWEPOCH are captured. At that of 11.2 two files
//! are patched by `patch-impspec-core.py`:
//!
//! 1. **`ExecSpecRule/Core.hs` — `testConformance`** (QuickCheck path)
//!    — captures ENACT, DELEG, GOVCERT, POOL, CERT, CERTS, GOV
//!
//! 2. **`Imp/Core.hs` — `conformanceHook`** (hook path)
//!    — captures NEWEPOCH (epoch boundaries) and LEDGER (tx submissions)
//!
//! The inputs come from ImpSpec's constrained-generator framework (authoritative).
//! The expected outputs (`st_out`) are the Haskell STS results (authoritative).
//!
//! ## Vector format (the first 4 files are in every test-case directory)
//!
//! ```text
//! <fixtures>/ledger-rules/<Rule>/<test_name>/
//!   conformance_dump_ctx.cbor     -- ExecContext (0xF6 CBOR null for NEWEPOCH)
//!   conformance_dump_env.cbor     -- Environment (0xF6 CBOR null for NEWEPOCH)
//!   conformance_dump_st.cbor      -- State (NewEpochState; LedgerState for LEDGER)
//!   conformance_dump_sig.cbor     -- Signal (EpochNo for NEWEPOCH; tx CBOR for LEDGER)
//!   conformance_dump_st_out.cbor  -- Haskell expected final state (absent when STS rejects)
//!   conformance_dump_failures.cbor -- The predicate failures, when LEDGER rejects (12.0.1)
//!   conformance_dump_era.txt      -- `Conway` or `Dijkstra`; absent is Conway
//! ```
//!
//! For LEDGER, `st` is a bare `LedgerState` (`array(2)`, `array(3)` at 12.0.1) and `env` a
//! `LedgerEnv`; for NEWEPOCH, `st` is a bare `NewEpochState` (`array(7)`, other fields at 12.0.1).
//! The UTxO is inline.
//!
//! Each test-case directory under a rule directory is decoded as one `ImpVector`.
//! See `vector.rs` for the decoder, `bridge.rs` for the decode-only checks,
//! `runner.rs` for those checks, and `replay.rs` for the apply-and-compare.

pub mod apply;
pub mod bridge;
pub mod compare;
pub mod expected;
pub mod imp_state;
pub mod project;
pub mod replay;
pub mod runner;
pub mod vector;

use std::path::Path;
use std::sync::OnceLock;

use dugite_primitives::era::Era;

use crate::upstream::ledger_rules_replay::expected::{gate, Entry, Expected, UPDATE_ENV};
use crate::upstream::ledger_rules_replay::replay::{
    replay_vector, replay_vector_with, PostHook, Replay, Verdict,
};

/// Test scenarios known to fail due to unimplemented Dugite features, for the
/// rules that are only DECODED (the ExecSpecRule rules).
///
/// Each entry is a tuple of (rule_substring, issue_url).  The pattern is
/// matched as a substring of the rule name.  Every entry must reference a
/// tracking issue.  **This list should decay to zero.**
///
/// LEDGER and NEWEPOCH do not use it: their known divergences live in the
/// expected-results file (see [`expected`]), which pins each one and fails on a
/// change in either direction.
const SKIP_LIST: &[(&str, &str)] = &[];

/// Returns the issue URL if a test's rule matches a skip entry, or `None`.
///
/// Patterns are matched as substrings of the rule name.
fn is_skipped(rule: &str) -> Option<&'static str> {
    for (pattern, issue) in SKIP_LIST {
        if rule.contains(pattern) {
            return Some(issue);
        }
    }
    None
}

/// The 4 required CBOR file names per test-case directory.
const REQUIRED_FILES: &[&str] = &[
    "conformance_dump_ctx.cbor",
    "conformance_dump_env.cbor",
    "conformance_dump_st.cbor",
    "conformance_dump_sig.cbor",
];

/// Returns `true` when `dir` contains all 4 required CBOR files.
fn is_test_case_dir(dir: &Path) -> bool {
    REQUIRED_FILES.iter().all(|name| dir.join(name).is_file())
}

/// Collect all test-case directories under `rule_dir` (two levels deep).
///
/// Structure: `<rule_dir>/<Rule>/<test_name>/` — each `<test_name>` directory
/// that contains all 4 required files is returned.
pub fn collect_test_case_dirs(rule_dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(rule_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // This is a rule directory (e.g. NEWEPOCH). Collect test-case dirs
            // inside it.
            let Ok(inner) = std::fs::read_dir(&path) else {
                continue;
            };
            for inner_entry in inner.flatten() {
                let inner_path = inner_entry.path();
                if inner_path.is_dir() && is_test_case_dir(&inner_path) {
                    out.push(inner_path);
                }
            }
        } else if path.is_file() && is_test_case_dir(rule_dir) {
            // Flat layout: the rule_dir itself is the test-case dir.
            // (Only push once, not once per file.)
            let rule_dir_buf = rule_dir.to_path_buf();
            if !out.contains(&rule_dir_buf) {
                out.push(rule_dir_buf);
            }
        }
    }
    out.sort();
    out
}

/// Outcome of validating one `test_N` vector directory.
#[derive(Debug, PartialEq, Eq)]
pub enum VectorOutcome {
    /// Vector ran successfully.
    Pass,
    /// Vector was intentionally skipped (matches `SKIP_LIST` or the
    /// runner returned `Skipped`).
    Skip(String),
    /// Vector failed validation.  String is a human-readable reason.
    Fail(String),
}

/// The vector id used in the expected-results file: `<Rule>/<test_dir>`.
pub fn vector_id(test_dir: &Path) -> String {
    let name = |p: Option<&Path>| {
        p.and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    format!("{}/{}", name(test_dir.parent()), name(Some(test_dir)))
}

/// Set to `1` to print, for every replayed vector, the field-level differences
/// behind its verdict (post-state and import fidelity).
pub const DETAIL_ENV: &str = "DUGITE_REPLAY_DETAIL";

/// Print the evidence behind a verdict.
pub fn report_detail(id: &str, r: &Replay) {
    // Written in one piece: the vectors are replayed in parallel.
    let mut out = String::new();
    out.push_str(&format!("[detail] {id}: {:?}\n", r.verdict));
    if let Some((ours, theirs)) = &r.reasons {
        for (side, failures) in [("dugite ", ours), ("haskell", theirs)] {
            for failure in failures {
                out.push_str(&format!(
                    "[detail]   {side} failure: {}\n",
                    hex::encode(failure)
                ));
            }
        }
    }
    if let Some(v) = &r.validator {
        for (class, error) in v.classes.iter().zip(&v.details) {
            out.push_str(&format!("[detail]   dugite error: {class}: {error}\n"));
        }
    }
    if let Some(refusal) = &r.refusal {
        out.push_str(&format!("[detail]   dugite refuses the block: {refusal}\n"));
    }
    if let Some(post) = &r.post {
        out.push_str(&format!(
            "[detail]   post-state differences ({}):\n",
            post.diffs.len()
        ));
        out.push_str(&post.render(30));
    }
    if !r.pre.diffs.is_empty() {
        out.push_str(&format!(
            "[detail]   import (pre-state) differences ({}):\n",
            r.pre.diffs.len()
        ));
        out.push_str(&r.pre.render(30));
    }
    eprint!("{out}");
}

fn committed_expected() -> &'static Result<Expected, String> {
    static EXPECTED: OnceLock<Result<Expected, String>> = OnceLock::new();
    EXPECTED.get_or_init(|| {
        let e = Expected::load()?;
        let tag = expected::manifest_tag()?;
        if e.corpus_tag != tag {
            return Err(format!(
                "expected-results file is for corpus `{}` but manifest.toml pins `{tag}`: \
                 regenerate it ({UPDATE_ENV}=1) and review the diff",
                e.corpus_tag
            ));
        }
        Ok(e)
    })
}

/// Validate one ledger-rules `test_N` directory.  Returns the outcome
/// so `build.rs`-generated per-vector tests can decide pass/skip/fail.
///
/// LEDGER and NEWEPOCH are applied through dugite's ledger and compared with
/// Haskell's `st_out`; the verdict is then judged against the expected-results
/// contract. The other rules are decode-only.
pub fn check_one_test_dir(test_dir: &Path) -> VectorOutcome {
    check_one_test_dir_with(test_dir, None)
}

/// [`check_one_test_dir`] with an optional hook that mutates dugite's post-state
/// before it is compared. Only tests use the hook: they drive a deliberately
/// perturbed state through this exact path (replay, projection, comparison,
/// observed result, contract gate) and require it to FAIL.
pub fn check_one_test_dir_with(test_dir: &Path, hook: Option<PostHook<'_>>) -> VectorOutcome {
    let vec = match vector::decode_vector(test_dir) {
        Ok(v) => v,
        Err(e) => return VectorOutcome::Fail(format!("decode: {e}")),
    };
    if let Some(issue) = is_skipped(&vec.rule) {
        return VectorOutcome::Skip(format!("rule={} ({issue})", vec.rule));
    }
    if let Some(replay) = replay_vector_with(&vec, hook) {
        if std::env::var(DETAIL_ENV).as_deref() == Ok("1") {
            report_detail(&vector_id(test_dir), &replay);
        }
        let expected = match committed_expected() {
            Ok(e) => e,
            Err(e) => return VectorOutcome::Fail(e.clone()),
        };
        let id = vector_id(test_dir);
        return match gate(expected, &id, &replay.verdict).describe(&id) {
            None => VectorOutcome::Pass,
            Some(msg) => VectorOutcome::Fail(msg),
        };
    }
    if let Err(e) = bridge::decode_state(&vec.st_cbor, "st") {
        return VectorOutcome::Fail(format!("st_cbor decode: {e}"));
    }
    match runner::run_vector(&vec) {
        runner::RunOutcome::UtxoDecoded { .. } | runner::RunOutcome::NativeSigDecoded { .. } => {
            VectorOutcome::Pass
        }
        runner::RunOutcome::Skipped { reason } => VectorOutcome::Skip(reason),
        runner::RunOutcome::Failed { detail } => VectorOutcome::Fail(detail),
    }
}

/// Set to `1` to make the report test print what every vector gives, by era and rule, without
/// judging it: the first look at a corpus that `manifest.toml` does not pin yet, such as the
/// artifact of a capture (`DUGITE_UPSTREAM_FIXTURES_DIR`). Never set in CI.
pub const SURVEY_ENV: &str = "DUGITE_REPLAY_SURVEY";

/// Per-rule tallies for the replayed rules.
#[derive(Default)]
struct Tally {
    applied: usize,
    matched: usize,
    /// Haskell refused and dugite refuses with the same predicate failures.
    same_reject: usize,
    diverged: usize,
    agreed_reject: usize,
    decode_reject: usize,
    /// Listed decode rejections of a vector Haskell's in-memory rule ACCEPTED: the
    /// node's wire decoder refuses those bytes, so no rule result is compared.
    decode_reject_rule_accepted: usize,
    /// The importer refuses the state the ImpSpec wrote by hand: nothing is compared.
    import_refused: usize,
    harness_errors: usize,
    counts: Counts,
}

/// What was compared, in comparisons: a vector gives one of its post-state or one of its failure
/// lists, and the first has as many fields as the state.
#[derive(Default, Clone, Copy)]
struct Counts {
    states: usize,
    states_different: usize,
    fields: usize,
    fields_different: usize,
    reasons: usize,
    reasons_different: usize,
}

impl Counts {
    fn of(r: &replay::Replay) -> Self {
        let mut c = Self::default();
        if let Some(post) = &r.post {
            (c.states, c.states_different) = (1, usize::from(!post.matches()));
            (c.fields, c.fields_different) = (post.fields, post.diffs.len());
        }
        if r.reasons.is_some() {
            let differ = matches!(&r.verdict, Verdict::Diverges(o) if o.starts_with("REASON_"));
            (c.reasons, c.reasons_different) = (1, usize::from(differ));
        }
        c
    }

    fn add(&mut self, other: Self) {
        self.states += other.states;
        self.states_different += other.states_different;
        self.fields += other.fields;
        self.fields_different += other.fields_different;
        self.reasons += other.reasons;
        self.reasons_different += other.reasons_different;
    }
}

/// Coarse class of an observed result, for the summary: the text before the
/// digest, `STATE_MISMATCH <groups>` for state diffs.
fn class_of(observed: &str) -> String {
    if let Some(rest) = observed.strip_prefix("STATE_MISMATCH ") {
        let post = rest.split_whitespace().next().unwrap_or("");
        format!("STATE_MISMATCH {post}")
    } else {
        observed.split(" #").next().unwrap_or(observed).to_string()
    }
}

/// What one vector contributed to the run, small enough to keep for all of them.
enum Outcome {
    /// LEDGER / NEWEPOCH, replayed.
    Replayed {
        rule: String,
        verdict: Verdict,
        counts: Counts,
        pre_groups: Vec<&'static str>,
    },
    /// A decode-only rule that passed.
    DecodePassed,
    /// Something that fails the run, with its description.
    Failed(String),
    /// Intentionally skipped (printed when produced).
    Skipped,
}

fn run_one(test_dir: &Path) -> Outcome {
    let id = vector_id(test_dir);
    let vec = match vector::decode_vector(test_dir) {
        Ok(v) => v,
        Err(e) => return Outcome::Failed(format!("{id}: decode: {e}")),
    };
    // `replay_vector` runs each replay on a fresh thread (see its doc), so the
    // verdict does not depend on what this worker thread replayed before.
    if let Some(replay) = replay_vector(&vec) {
        let agrees = matches!(replay.verdict, Verdict::Match | Verdict::SameReject);
        if !agrees && std::env::var(DETAIL_ENV).as_deref() == Ok("1") {
            report_detail(&id, &replay);
        }
        return Outcome::Replayed {
            rule: format!("{:?} {}", vec.era, vec.rule),
            verdict: replay.verdict.clone(),
            counts: Counts::of(&replay),
            pre_groups: replay.pre.groups(),
        };
    }
    if let Some(issue) = is_skipped(&vec.rule) {
        eprintln!(
            "[ledger-rules] SKIP {id} rule={} (tracked: {issue})",
            vec.rule
        );
        return Outcome::Skipped;
    }
    if let Err(e) = bridge::decode_state(&vec.st_cbor, "st") {
        return Outcome::Failed(format!("{id}: st_cbor decode: {e}"));
    }
    match runner::run_vector(&vec) {
        runner::RunOutcome::UtxoDecoded { .. } | runner::RunOutcome::NativeSigDecoded { .. } => {
            Outcome::DecodePassed
        }
        runner::RunOutcome::Skipped { reason } => {
            eprintln!("[ledger-rules] SKIP {id} rule={}: {reason}", vec.rule);
            Outcome::Skipped
        }
        runner::RunOutcome::Failed { detail } => Outcome::Failed(format!("{id}: {detail}")),
    }
}

/// Which half of the vectors a run covers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Selection {
    /// LEDGER and NEWEPOCH: applied through dugite and compared with `st_out`.
    Replayed,
    /// Every other rule: the signal is decoded, no rule is applied.
    DecodeOnly,
}

/// Whether a vector directory belongs to a replayed rule (`<Rule>/<test_N>`).
fn is_replayed_dir(test_dir: &Path) -> bool {
    test_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| replay::rule_kind(&n.to_string_lossy()).is_some())
        .unwrap_or(false)
}

/// Apply every LEDGER and NEWEPOCH vector under `dir` through dugite's ledger,
/// compare with Haskell's `st_out`, and judge each verdict against the
/// expected-results contract. Replays in parallel (~8,500 vectors).
///
/// This is the CHEAP umbrella. Each vector is replayed and gated by its own
/// per-vector test (so no single test carries the whole corpus and every one
/// finishes in well under a second or two); this test checks the contract as a
/// whole — corpus binding, stale ids, an issue on every entry — and prints the
/// run summary from the recorded entries. The full replay with its summary is
/// `run_apply_report` (the ignored `ledger_rules_replay_report` test).
pub fn run_apply_checks(dir: &Path) {
    let expected = match committed_expected() {
        Ok(e) => e,
        Err(e) => panic!("[ledger-rules] {e}"),
    };
    let mut per_rule: std::collections::BTreeMap<(Era, String), usize> = Default::default();
    let mut failures = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    for d in collect_test_case_dirs(dir)
        .into_iter()
        .filter(|d| is_replayed_dir(d))
    {
        let id = vector_id(&d);
        let rule = id.split('/').next().unwrap_or("").to_string();
        match vector::era_of(&d) {
            Err(e) => failures.push(format!("{id}: {e}")),
            Ok(era) => *per_rule.entry((era, rule)).or_default() += 1,
        }
        ids.insert(id);
    }
    match expected::pinned_counts(&expected.corpus_tag) {
        None => failures.push(format!(
            "no vector counts are pinned for corpus `{}` (expected.rs CORPUS_COUNTS)",
            expected.corpus_tag
        )),
        Some(counts) => {
            let pinned: std::collections::BTreeMap<_, _> = counts
                .iter()
                .flat_map(|(era, ledger, newepoch)| {
                    [("LEDGER", ledger), ("NEWEPOCH", newepoch)]
                        .map(|(rule, n)| ((*era, rule.to_string()), *n))
                })
                .collect();
            if per_rule != pinned {
                failures.push(format!(
                    "the corpus holds {per_rule:?} vectors but {pinned:?} are pinned — a short or changed corpus"
                ));
            }
        }
    }
    for id in expected.entries.keys() {
        if !ids.contains(id) {
            failures.push(format!(
                "{id}: recorded in the expected-results file but no such vector is in the corpus"
            ));
        }
    }
    eprintln!("[ledger-rules] ── contract (per-vector tests replay and gate each vector) ──");
    for ((era, rule), n) in &per_rule {
        eprintln!("[ledger-rules]   {era:?} {rule}: {n} vectors");
    }
    eprintln!(
        "[ledger-rules]   {} recorded entries, all others match",
        expected.entries.len()
    );
    let mut by_issue: std::collections::BTreeMap<&str, usize> = Default::default();
    for e in expected.entries.values() {
        *by_issue.entry(e.issue.as_str()).or_default() += 1;
    }
    for (issue, n) in by_issue {
        eprintln!("[ledger-rules]   {n:>5} entries linked to {issue}");
    }
    print_field_lists();
    if !failures.is_empty() {
        panic!(
            "[ledger-rules] {} contract violation(s):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}

/// The full replay of every LEDGER and NEWEPOCH vector, in parallel, with the
/// run summary, the contract gate over all of them and — when asked and allowed —
/// the regeneration of the expected-results file. Run by the ignored
/// `ledger_rules_replay_report` test; far too long for a gate test.
pub fn run_apply_report(dir: &Path) {
    run_checks(dir, Selection::Replayed);
}

fn print_field_lists() {
    eprintln!(
        "[ledger-rules] compared groups: {}",
        project::GROUPS.join(", ")
    );
    eprintln!("[ledger-rules] NOT compared (with reason):");
    for (field, rules, why) in project::NOT_COMPARED {
        eprintln!("[ledger-rules]   - {field} [{rules}]: {why}");
    }
}

/// Decode-only checks for the rules that are not replayed (the ExecSpecRule
/// rules and UTXO). Nothing is applied and nothing is compared.
pub fn run_decode_checks(dir: &Path) {
    run_checks(dir, Selection::DecodeOnly);
}

/// Both halves.
pub fn run_all_checks(dir: &Path) {
    run_apply_checks(dir);
    run_decode_checks(dir);
}

fn run_checks(dir: &Path, selection: Selection) {
    let test_cases: Vec<_> = collect_test_case_dirs(dir)
        .into_iter()
        .filter(|d| is_replayed_dir(d) == (selection == Selection::Replayed))
        .collect();

    if test_cases.is_empty() && selection == Selection::DecodeOnly {
        // The conformance suite of cardano-ledger 12.0.1 has no tests of single rules any more.
        eprintln!("[ledger-rules] no vector of a rule that is only decoded");
        return;
    }
    if test_cases.is_empty() {
        eprintln!(
            "[ledger-rules] SKIP: no test-case directories found under {} \
             (stub mode — run `just regenerate-corpus-local` to populate vectors)",
            dir.display()
        );
        return;
    }

    let replayed = selection == Selection::Replayed;
    let update = replayed && std::env::var(UPDATE_ENV).as_deref() == Ok("1");
    let survey = replayed && !update && std::env::var(SURVEY_ENV).as_deref() == Ok("1");
    if (update || survey)
        && (std::env::var_os("CI").is_some()
            || std::env::var("DUGITE_REQUIRE_UPSTREAM").as_deref() == Ok("1"))
    {
        panic!(
            "[ledger-rules] refusing to rewrite the expected-results file, or to survey without \
             judging: CI or DUGITE_REQUIRE_UPSTREAM=1 is set. Both are local, reviewed acts."
        );
    }
    // Updating records what was observed instead of judging it; a vector the
    // harness could not run still fails the run (see the `HarnessError` arm).
    let expected = if !replayed || update || survey {
        None
    } else {
        match committed_expected() {
            Ok(e) => Some(e.clone()),
            Err(e) => panic!("[ledger-rules] {e}"),
        }
    };

    // Replay in parallel: a vector is independent of every other.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<(usize, Outcome)>> = Default::default();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(test_dir) = test_cases.get(i) else {
                    break;
                };
                let outcome = run_one(test_dir);
                results.lock().expect("results lock").push((i, outcome));
            });
        }
    });
    let mut results = results.into_inner().expect("results lock");
    results.sort_by_key(|(i, _)| *i);

    let mut decode_passed = 0usize;
    let mut decode_failed = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut tallies: std::collections::BTreeMap<String, Tally> = Default::default();
    let mut observed: std::collections::BTreeMap<String, Entry> = Default::default();
    // Class -> how many, and the first of them.
    let mut classes: std::collections::BTreeMap<String, (usize, String)> = Default::default();
    let mut seen_ids: std::collections::BTreeSet<String> = Default::default();
    let mut pre_lossy: std::collections::BTreeMap<&'static str, usize> = Default::default();

    for (i, outcome) in results {
        let id = vector_id(&test_cases[i]);
        match outcome {
            Outcome::Skipped => {}
            Outcome::DecodePassed => decode_passed += 1,
            Outcome::Failed(msg) => {
                decode_failed += 1;
                failures.push(msg);
            }
            Outcome::Replayed {
                rule,
                verdict,
                counts,
                pre_groups,
            } => {
                seen_ids.insert(id.clone());
                for g in pre_groups {
                    *pre_lossy.entry(g).or_default() += 1;
                }
                let t = tallies.entry(rule.clone()).or_default();
                t.applied += 1;
                t.counts.add(counts);
                match &verdict {
                    Verdict::Match => t.matched += 1,
                    Verdict::SameReject => t.same_reject += 1,
                    Verdict::AgreedReject(_) => t.agreed_reject += 1,
                    // An unlisted (or unreviewed) decode rejection is a harness error.
                    Verdict::DecodeReject(o) => {
                        let tag = expected::manifest_tag().unwrap_or_default();
                        if expected::decode_reject_check(&id, &tag, o).is_ok() {
                            if o.starts_with("DECODE_REJECT_RULE_ACCEPTED") {
                                t.decode_reject_rule_accepted += 1
                            } else {
                                t.decode_reject += 1
                            }
                        } else {
                            t.harness_errors += 1
                        }
                    }
                    Verdict::Diverges(o) => {
                        t.diverged += 1;
                        classes
                            .entry(format!("{rule} :: {}", class_of(o)))
                            .or_insert((0, id.clone()))
                            .0 += 1;
                    }
                    Verdict::ImportRefused(o) if expected::import_refused_check(o).is_ok() => {
                        t.import_refused += 1
                    }
                    Verdict::ImportRefused(_) | Verdict::HarnessError(_) => t.harness_errors += 1,
                }
                // The entry to record; a harness error or a result that fits no
                // issue is a failure (and blocks regeneration), never a placeholder.
                match expected::entry_for(&id, &verdict) {
                    Ok(Some(e)) => {
                        observed.insert(id.clone(), e);
                    }
                    Ok(None) => {}
                    Err(e) => failures.push(e),
                }
                if let Some(exp) = &expected {
                    if let Some(msg) = gate(exp, &id, &verdict).describe(&id) {
                        failures.push(msg);
                    }
                }
            }
        }
    }

    if update && !failures.is_empty() {
        panic!(
            "[ledger-rules] refusing to regenerate: {} vector(s) failed or fit no issue, nothing written:\n{}",
            failures.len(),
            failures.iter().take(20).cloned().collect::<Vec<_>>().join("\n")
        );
    }
    if update {
        let summary = committed_expected()
            .as_ref()
            .map(|c| c.diff_summary(&observed))
            .unwrap_or_else(|_| "no readable committed file".into());
        eprintln!("[ledger-rules] regenerating: {summary}");
        let new = Expected {
            corpus_tag: expected::manifest_tag().expect("manifest tag"),
            entries: observed.clone(),
            issue_titles: expected::ISSUE_TITLES
                .iter()
                .map(|(n, t)| (*n, t.to_string()))
                .collect(),
        };
        let path = expected::expected_path();
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir expected");
        std::fs::write(&path, new.render()).expect("write expected-results file");
        eprintln!(
            "[ledger-rules] wrote {} entries to {}",
            new.entries.len(),
            path.display()
        );
    } else if let Some(exp) = &expected {
        // A recorded id whose vector is not in the corpus can never be judged.
        for id in exp.entries.keys() {
            if !seen_ids.contains(id) {
                failures.push(format!(
                    "{id}: recorded in the expected-results file but no such vector was replayed"
                ));
            }
        }
    }

    if replayed {
        eprintln!(
            "[ledger-rules] ── replayed rules (applied through dugite, compared with st_out) ──"
        );
        for (rule, t) in &tallies {
            eprintln!(
                "[ledger-rules]   {rule}: applied {} · matched {} · same reject {} · agreed-reject {} · decode-reject {} · decode-reject (rule accepted, not compared) {} · diverged {} · import refused (not compared) {} · harness errors {}",
                t.applied,
                t.matched,
                t.same_reject,
                t.agreed_reject,
                t.decode_reject,
                t.decode_reject_rule_accepted,
                t.diverged,
                t.import_refused,
                t.harness_errors
            );
            let c = t.counts;
            eprintln!(
                "[ledger-rules]     comparisons: post-states {} ({} differ) · their fields {} ({} differ) · failure lists {} ({} differ)",
                c.states,
                c.states_different,
                c.fields,
                c.fields_different,
                c.reasons,
                c.reasons_different
            );
        }
        for (class, (n, first)) in &classes {
            eprintln!("[ledger-rules]   diverged  {n:>5}  {class}  (first: {first})");
        }
        eprintln!(
            "[ledger-rules] groups compared, post-state: {}",
            project::GROUPS
                .iter()
                .filter(|g| **g != "inputs")
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        );
        eprintln!(
            "[ledger-rules] groups compared, import (pre=): {} (NEWEPOCH adds inputs)",
            project::GROUPS
                .iter()
                .filter(|g| !matches!(**g, "utxo" | "inputs"))
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        );
        for (g, n) in &pre_lossy {
            eprintln!(
                "[ledger-rules]   import not faithful for group `{g}` on {n} vector(s) (pre=)"
            );
        }
        print_field_lists();
    } else {
        eprintln!(
            "[ledger-rules] decode-only rules (nothing applied, nothing compared): \
             {decode_passed} passed, {decode_failed} failed"
        );
    }

    if survey {
        eprintln!(
            "[ledger-rules] SURVEY: nothing was judged. {} vector(s) would fail; the first:\n{}",
            failures.len(),
            failures
                .iter()
                .take(40)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        return;
    }
    if !failures.is_empty() {
        let shown: Vec<_> = failures.iter().take(40).cloned().collect();
        panic!(
            "[ledger-rules] {} vector(s) violate the expected-results contract or failed:\n{}{}",
            failures.len(),
            shown.join("\n"),
            if failures.len() > shown.len() {
                format!("\n… {} more", failures.len() - shown.len())
            } else {
                String::new()
            }
        );
    }
}
