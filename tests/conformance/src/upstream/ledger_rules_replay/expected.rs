//! The expected-results contract for the replayed rules (LEDGER, NEWEPOCH).
//!
//! `tests/conformance/expected/ledger_rules_replay.tsv` holds one
//! `(vector id, observed result, issue)` triple per vector whose result is not a
//! plain match with Haskell:
//!
//! * a **divergence** from Haskell, which names the OPEN GitHub issue that tracks
//!   it (`#NNNN`); and
//! * an **agreed rejection** (`AGREED_REJECT ...`): Haskell rejected the signal
//!   and dugite's validator rejects it too. The dump does not carry Haskell's
//!   predicate, so the entry pins dugite's reason; its issue column is `-`; and
//! * a **decode rejection** (`DECODE_REJECT ...`): Haskell rejected the signal and
//!   dugite's WIRE decoder refuses the transaction before any rule runs, as the Haskell
//!   node's wire decoder does. See [`DECODE_REJECT_VECTORS`]. The entry pins dugite's
//!   decode error text (and a digest of it); its issue column is `-`.
//!
//! The gate fails on:
//!
//! * an **unknown id** — a divergence with no entry (a new regression, or a new
//!   vector);
//! * an entry that now **matches** — it must be removed, so the file only ever
//!   shrinks as divergences are fixed;
//! * an observed result that **differs** from the recorded one — the divergence
//!   changed, which a reviewer must look at (every observed result ends in a
//!   digest of the evidence, so a changed validator verdict or a changed value
//!   changes it);
//! * a **stale id** — an entry whose vector is not in the corpus;
//! * an entry **without an issue** (or an `AGREED_REJECT` with one).
//!
//! A decode failure is a harness error, never a verdict, with ONE exception: a vector
//! named in [`DECODE_REJECT_VECTORS`] whose Haskell verdict is a rejection (no `st_out`)
//! and which is recorded here with the decode error it produces. Any other decode
//! failure, a decode failure on a vector Haskell ACCEPTED (a dugite false reject) and a
//! listed vector that is not recorded all fail the gate; a recorded entry whose vector
//! now decodes fails it too (the verdict then differs).
//!
//! This is NOT the `conformance_skip.txt` contract, which only notices a path
//! that stopped existing. Nothing here skips a vector: every entry is a vector
//! that is replayed and whose result is pinned.
//!
//! The file is bound to the corpus: its `# corpus:` header must equal
//! `manifest.toml`'s release tag, so bumping the pin forces the file to be
//! regenerated and its diff reviewed.
//!
//! ## Regenerating
//!
//! Only the ignored `ledger_rules_replay_report` test rewrites the file, and only
//! with `DUGITE_UPDATE_EXPECTED_RESULTS=1`; it refuses to run when `CI` or
//! `DUGITE_REQUIRE_UPSTREAM=1` is set and prints an added / changed / removed
//! summary. The issue column is assigned by [`issue_for`]; a new class without a
//! rule there fails the regeneration instead of getting a placeholder.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::upstream::fixtures::workspace_root;
use crate::upstream::ledger_rules_replay::replay::Verdict;

/// Environment variable that makes the report test rewrite the file from what it
/// observed instead of failing. Never set in CI.
pub const UPDATE_ENV: &str = "DUGITE_UPDATE_EXPECTED_RESULTS";

/// Path of the committed file.
pub fn expected_path() -> PathBuf {
    workspace_root().join("tests/conformance/expected/ledger_rules_replay.tsv")
}

/// The corpus release tag `manifest.toml` pins.
pub fn manifest_tag() -> Result<String, String> {
    let p = workspace_root().join("tests/conformance/upstream/manifest.toml");
    let text = std::fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == "tag").then(|| v.trim().trim_matches('"').to_string())
        })
        .ok_or_else(|| format!("no `tag` in {}", p.display()))
}

/// The title each issue must have on GitHub. Written into the file header and
/// checked against GitHub by `scripts/node-diversity/check-expected-issues.sh`
/// (open, in this repository, titled as here), so a closed, missing or retitled
/// issue fails the CI gate. Every issue [`issue_for`] can return is listed.
pub const ISSUE_TITLES: &[(u64, &str)] = &[
    (1132, "ledger: Haskell snapshot import drops cgsDRepPulsingState, so nothing ratifies at the first Conway boundary after import"),
    (1133, "ledger: Haskell snapshot import drops cgsFuturePParams"),
    (1134, "ledger: Haskell snapshot import ignores cgsCommittee = SNothing (no-confidence)"),
    (1197, "ledger: mark snapshot keeps delegations of zero-stake credentials"),
];

/// The vectors whose signal the Haskell WIRE decoder refuses, and why. The only vectors
/// that may be recorded as `DECODE_REJECT`; regeneration refuses any other decode
/// failure, and the gate reports it as a harness error.
///
/// `LEDGER/test_6004`, `LEDGER/test_6008`: Conway transactions proposing a
/// `HardForkInitiation` to protocol version 13. Upstream ImpSpec builds the transaction
/// in memory and never decodes it, so Haskell's LEDGER rule rejects it with
/// `ProposalCantFollow`. A node receiving those bytes refuses them at decode:
/// cardano-ledger rev 95b369053fd32422695a81fb7d5289d6dd35eee2,
/// `libs/cardano-ledger-core/src/Cardano/Ledger/BaseTypes.hs` L247-264, `decodeProtVer`
/// fails with "Protocol version N exceeds the maximum expected version of M" where
/// M = succ (ProtVerHigh era) (12 in Conway), and
/// `eras/conway/impl/src/Cardano/Ledger/Conway/Governance/Procedures.hs` L946-965,
/// the `HardForkInitiation` decoder, uses it. dugite rejects at decode too.
///
/// Each entry is bound to what it was reviewed against: the vector id is positional, so a
/// corpus bump can renumber vectors, and a regression can make the same vector fail to
/// decode earlier on another field. An entry therefore also pins the corpus tag it was
/// reviewed on and the EXACT decode error text. The gate and regeneration treat a decode
/// rejection as a harness error unless the id, the file's `# corpus:` tag and the error
/// text all match the entry ([`decode_reject_check`]).
pub const DECODE_REJECT_VECTORS: &[DecodeRejectVector] = &[
    DecodeRejectVector {
        id: "LEDGER/test_6004",
        corpus_tag: "conformance-corpus-v20261128-084556",
        error: DECODE_REJECT_PV13_ERROR,
    },
    DecodeRejectVector {
        id: "LEDGER/test_6008",
        corpus_tag: "conformance-corpus-v20261128-084556",
        error: DECODE_REJECT_PV13_ERROR,
    },
];

const DECODE_REJECT_PV13_ERROR: &str =
    "CBOR decoding error: Protocol version 13 exceeds the maximum expected version of 12";

/// One reviewed decode rejection; see [`DECODE_REJECT_VECTORS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeRejectVector {
    pub id: &'static str,
    /// The corpus release tag the id was reviewed against.
    pub corpus_tag: &'static str,
    /// dugite's decode error, exactly (`Display` of the decode error).
    pub error: &'static str,
}

/// Whether `observed` (a `DECODE_REJECT` result for `id`) is exactly the reviewed one for
/// the corpus `tag`: the id is listed, its pinned corpus is `tag`, and the observed result
/// is the one the pinned error text produces. `Err` names what differs.
pub fn decode_reject_check(id: &str, tag: &str, observed: &str) -> Result<(), String> {
    let Some(v) = DECODE_REJECT_VECTORS.iter().find(|v| v.id == id) else {
        return Err(format!(
            "the transaction does not decode and the vector is not one of the \
             DECODE_REJECT_VECTORS: {observed}"
        ));
    };
    if v.corpus_tag != tag {
        return Err(format!(
            "DECODE_REJECT_VECTORS reviewed {id} on corpus `{}` but the corpus is `{tag}`: \
             re-review the vector (ids are positional) and update the entry: {observed}",
            v.corpus_tag
        ));
    }
    let want = crate::upstream::ledger_rules_replay::replay::decode_reject_observed(v.error);
    if observed != want {
        return Err(format!(
            "{id}: the decode error is not the reviewed one `{}`: {observed}",
            v.error
        ));
    }
    Ok(())
}

/// Whether `observed` is a decode-rejection result.
pub fn is_decode_reject(observed: &str) -> bool {
    observed.starts_with("DECODE_REJECT")
}

/// The number of LEDGER and NEWEPOCH vectors each pinned corpus holds. A corpus
/// with fewer (a truncated download) fails instead of passing on what is left; a
/// new corpus tag must be added here with its counts.
pub const CORPUS_COUNTS: &[(&str, usize, usize)] =
    &[("conformance-corpus-v20261128-084556", 7478, 530)];

/// `(LEDGER, NEWEPOCH)` vector counts pinned for `tag`.
pub fn pinned_counts(tag: &str) -> Option<(usize, usize)> {
    CORPUS_COUNTS
        .iter()
        .find(|(t, _, _)| *t == tag)
        .map(|(_, l, n)| (*l, *n))
}

/// One recorded entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub observed: String,
    /// `#NNNN` or `-` (agreed rejection).
    pub issue: String,
}

/// The parsed contract.
#[derive(Debug, Clone, Default)]
pub struct Expected {
    pub corpus_tag: String,
    pub entries: BTreeMap<String, Entry>,
    /// `# issue #N: title` header lines: what each linked issue must be titled.
    pub issue_titles: BTreeMap<u64, String>,
}

/// `#NNNN`, or several joined by commas.
fn is_issue_ref(s: &str) -> bool {
    s.split(',').all(|one| {
        one.strip_prefix('#')
            .is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
    })
}

impl Expected {
    /// Parse the file text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut e = Expected::default();
        for (n_idx, line) in text.lines().enumerate() {
            let n = n_idx;
            if let Some(rest) = line.strip_prefix("# corpus:") {
                e.corpus_tag = rest.trim().to_string();
                continue;
            }
            if let Some(rest) = line.strip_prefix("# issue #") {
                let (n, title) = rest.split_once(": ").ok_or_else(|| {
                    format!("line {}: malformed `# issue #N: title`", (n_idx + 1))
                })?;
                let n: u64 = n
                    .parse()
                    .map_err(|_| format!("line {}: bad issue number", (n_idx + 1)))?;
                e.issue_titles.insert(n, title.to_string());
                continue;
            }
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let mut cols = line.split('\t');
            let (Some(id), Some(obs), Some(issue), None) =
                (cols.next(), cols.next(), cols.next(), cols.next())
            else {
                return Err(format!(
                    "line {}: expected `<id>\\t<observed result>\\t<issue>`",
                    n + 1
                ));
            };
            let agreed = obs.starts_with("AGREED_REJECT") || is_decode_reject(obs);
            if agreed && issue != "-" {
                return Err(format!(
                    "line {}: {id}: an agreed rejection has no issue",
                    n + 1
                ));
            }
            if !agreed && !is_issue_ref(issue) {
                return Err(format!(
                    "line {}: {id}: a divergence must link an open issue as `#NNNN`, got `{issue}`",
                    n + 1
                ));
            }
            let entry = Entry {
                observed: obs.to_string(),
                issue: issue.to_string(),
            };
            if e.entries.insert(id.to_string(), entry).is_some() {
                return Err(format!("line {}: duplicate id {id}", n + 1));
            }
        }
        for (id, ent) in &e.entries {
            for one in ent.issue.split(',').filter(|i| *i != "-") {
                let num: u64 = one.trim_start_matches('#').parse().unwrap_or(0);
                if !e.issue_titles.contains_key(&num) {
                    return Err(format!(
                        "{id}: issue {one} has no `# issue #N: title` header line"
                    ));
                }
            }
        }
        Ok(e)
    }

    /// Load the committed file. A missing file is an error: an empty contract
    /// must be written down, not implied.
    pub fn load() -> Result<Self, String> {
        let p = expected_path();
        let text = std::fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
        Self::parse(&text)
    }

    /// Render in the committed format: grouped by class, largest first.
    pub fn render(&self) -> String {
        let mut s = String::new();
        s.push_str(
            "# Vectors on which dugite does not simply match Haskell, among the replayed ImpSpec rules.\n\
             # One `<vector id><TAB><observed result><TAB><issue>` per line. The gate fails on an unknown id,\n\
             # on an entry that now matches (delete it), on a changed observed result, on a stale id and on\n\
             # an entry without an issue. A DECODE_REJECT is the Haskell wire decoder's refusal, which dugite\n\
             # shares; only the vectors named in expected.rs may carry one (cardano-ledger rev\n\
             # 95b369053fd32422695a81fb7d5289d6dd35eee2: Cardano/Ledger/BaseTypes.hs L247-264 decodeProtVer,\n\
             # used by the HardForkInitiation decoder, Conway/Governance/Procedures.hs L946-965).\n\
             # Regenerate only to RECORD a reviewed change (see expected.rs).\n",
        );
        s.push_str(&format!("# corpus: {}\n", self.corpus_tag));
        for (n, title) in &self.issue_titles {
            s.push_str(&format!("# issue #{n}: {title}\n"));
        }
        // Class = the observed result without its digest.
        let class_of = |obs: &str| obs.split(" #").next().unwrap_or(obs).to_string();
        let mut by_class: BTreeMap<String, Vec<(&String, &Entry)>> = BTreeMap::new();
        for (id, e) in &self.entries {
            by_class
                .entry(class_of(&e.observed))
                .or_default()
                .push((id, e));
        }
        let mut classes: Vec<_> = by_class.into_iter().collect();
        classes.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        for (class, mut members) in classes {
            members.sort_by_key(|(id, _)| natural_key(id));
            s.push_str(&format!(
                "\n# {} vector(s), issue {}: {class}\n",
                members.len(),
                members[0].1.issue
            ));
            for (id, e) in members {
                s.push_str(&format!("{id}\t{}\t{}\n", e.observed, e.issue));
            }
        }
        s
    }

    /// What regenerating from `observed` would add, change and remove.
    pub fn diff_summary(&self, observed: &BTreeMap<String, Entry>) -> String {
        let added = observed
            .keys()
            .filter(|k| !self.entries.contains_key(*k))
            .count();
        let removed = self
            .entries
            .keys()
            .filter(|k| !observed.contains_key(*k))
            .count();
        let changed = observed
            .iter()
            .filter(|(k, v)| self.entries.get(*k).is_some_and(|o| o != *v))
            .count();
        format!("added {added}, changed {changed}, removed {removed}")
    }
}

/// The open issues that track an observed result, comma-separated.
///
/// Mapped from what differs, so an entry that shows several classes lists each:
///
/// * `#1132`: NEWEPOCH proposals not ratified / enacted / expired (the import
///   never maps `cgsDRepPulsingState`); `#1133`: `cgsFuturePParams` dropped;
///   `#1134`: `cgsCommittee = SNothing` ignored.
/// * `#1197`: mark-snapshot delegations of zero-stake credentials. A
///   `dormant_epochs` difference is covered by `#1132` (see the arm below). A
///   `non_myopic:likelihood/` difference has no issue (#1196 is fixed).
/// * No `ACCEPTED_BY_DUGITE_REJECTED_BY_HASKELL` result has an issue: the last
///   ones (#1190, #1191, and `LEDGER/test_5672`, which was attributed to #1192
///   but was a cross-purpose proposal parent, #1223) are fixed. A new one is
///   an error until an issue is filed for it and a rule keyed by vector id is
///   added here (the observed result does not carry the transaction).
///
/// `Ok(None)` for an `AGREED_REJECT` or `DECODE_REJECT` (no issue). `Err` for a result that fits
/// none of these: regeneration then fails instead of inventing an issue.
pub fn issue_for(id: &str, observed: &str) -> Result<Option<String>, String> {
    if observed.starts_with("AGREED_REJECT") || is_decode_reject(observed) {
        return Ok(None);
    }
    let has = |needle: &str| observed.contains(needle);
    let mut issues: Vec<&str> = Vec::new();
    if has("gov:future_pparams/") {
        issues.push("#1133");
    }
    if has("gov:committee/present") {
        issues.push("#1134");
    }
    if has("gov:proposal/") && has("inputs:drep_pulsing_state") {
        issues.push("#1132");
    }
    if has("snapshots:mark/deleg/") {
        issues.push("#1197");
    }
    // `vstate:dormant_epochs` has no issue of its own (#1198 is fixed). Haskell's
    // `updateNumDormantEpochs` reads the proposals AFTER the pulser's enacted and expired
    // actions are removed, and the import drops that result (#1132): every remaining
    // `dormant_epochs` difference co-occurs with a `gov:proposal/` difference (81 of 81 vector
    // rows in the contract regenerated on `conformance-corpus-v20261128-084556`; in each,
    // Haskell has removed the proposal that dugite still holds, so its count has the extra
    // dormant epoch). It is covered by #1132 only then. A `dormant_epochs` difference WITHOUT a
    // `gov:proposal/` difference is unexplained, even when another class in the same result
    // maps to an issue: it fails here instead of being absorbed by that issue.
    if has("vstate:dormant_epochs") && !has("gov:proposal/") {
        return Err(format!(
            "{id}: `vstate:dormant_epochs` differs without a `gov:proposal/` difference, \
             which no issue covers: `{observed}`"
        ));
    }
    if issues.is_empty() {
        return Err(format!("{id}: no issue covers `{observed}`"));
    }
    issues.sort();
    Ok(Some(issues.join(",")))
}

/// The entry to record for a vector's verdict, or `None` for a plain match. `Err`
/// when a result fits no issue (regeneration then fails; it never invents one).
pub fn entry_for(id: &str, verdict: &Verdict) -> Result<Option<Entry>, String> {
    match verdict {
        Verdict::Match => Ok(None),
        Verdict::HarnessError(e) => Err(format!("{id}: harness error: {e}")),
        Verdict::DecodeReject(o) => {
            decode_reject_check(id, &manifest_tag()?, o)
                .map_err(|e| format!("{id}: a harness error, never recorded: {e}"))?;
            Ok(Some(Entry {
                observed: o.clone(),
                issue: "-".into(),
            }))
        }
        Verdict::AgreedReject(o) | Verdict::Diverges(o) => Ok(Some(Entry {
            observed: o.clone(),
            issue: issue_for(id, o)?.unwrap_or_else(|| "-".into()),
        })),
    }
}

/// `Rule/test_N` sorted by rule, then N numerically.
fn natural_key(id: &str) -> (String, u64) {
    let (rule, test) = id.split_once('/').unwrap_or((id, ""));
    let n = test
        .rsplit('_')
        .next()
        .and_then(|d| d.parse().ok())
        .unwrap_or(u64::MAX);
    (rule.to_string(), n)
}

/// What the gate says about one vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Ok,
    /// Diverges (or agreed-rejects), no entry.
    Unknown {
        observed: String,
    },
    /// Entry exists but the vector now matches.
    NowMatches {
        recorded: String,
    },
    /// Entry exists and differs from what was observed.
    Changed {
        recorded: String,
        observed: String,
    },
    /// The harness failed to run the vector, or it did not decode and is not a
    /// listed, recorded `DECODE_REJECT`.
    HarnessError(String),
}

impl Gate {
    pub fn describe(&self, id: &str) -> Option<String> {
        match self {
            Gate::Ok => None,
            Gate::Unknown { observed } => Some(format!(
                "{id}: not in the expected-results file: {observed}"
            )),
            Gate::NowMatches { recorded } => Some(format!(
                "{id}: now MATCHES Haskell but is still recorded as `{recorded}` — remove the entry"
            )),
            Gate::Changed { recorded, observed } => Some(format!(
                "{id}: observed result changed\n    recorded: {recorded}\n    observed: {observed}"
            )),
            Gate::HarnessError(e) => Some(format!("{id}: harness error: {e}")),
        }
    }
}

/// Judge one verdict against the contract.
pub fn gate(expected: &Expected, id: &str, verdict: &Verdict) -> Gate {
    let recorded = expected.entries.get(id).map(|e| &e.observed);
    match (verdict, recorded) {
        (Verdict::HarnessError(e), _) => Gate::HarnessError(e.clone()),
        // A decode rejection is judged only for a listed vector on the corpus and with the
        // decode error it was reviewed for (`decode_reject_check`), and only against its
        // recorded entry: otherwise it is a harness error; listed but unrecorded it is
        // unknown (the entry is the reviewed record); recorded it must reproduce.
        (Verdict::DecodeReject(o), _)
            if decode_reject_check(id, &expected.corpus_tag, o).is_err() =>
        {
            Gate::HarnessError(
                decode_reject_check(id, &expected.corpus_tag, o).expect_err("checked above"),
            )
        }
        (Verdict::Match, None) => Gate::Ok,
        (Verdict::Match, Some(r)) => Gate::NowMatches {
            recorded: r.clone(),
        },
        (Verdict::Diverges(o) | Verdict::AgreedReject(o) | Verdict::DecodeReject(o), None) => {
            Gate::Unknown {
                observed: o.clone(),
            }
        }
        (Verdict::Diverges(o) | Verdict::AgreedReject(o) | Verdict::DecodeReject(o), Some(r))
            if o == r =>
        {
            Gate::Ok
        }
        (Verdict::Diverges(o) | Verdict::AgreedReject(o) | Verdict::DecodeReject(o), Some(r)) => {
            Gate::Changed {
                recorded: r.clone(),
                observed: o.clone(),
            }
        }
    }
}
