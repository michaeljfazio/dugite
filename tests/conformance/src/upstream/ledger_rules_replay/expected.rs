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
//! * a **decode rejection** (`DECODE_REJECT ...` / `DECODE_REJECT_RULE_ACCEPTED ...`):
//!   dugite's WIRE decoder refuses the transaction before any rule runs, as the Haskell
//!   node's wire decoder refuses those exact bytes. See [`DECODE_REJECT_VECTORS`]. The
//!   entry pins dugite's decode error text, the signal's SHA-256 and whether Haskell's
//!   (in-memory) rule accepted the vector; its issue column is `-`.
//!
//! * an **import refused** (`IMPORT_REFUSED ...`): the vector's state is not one a chain gives, see
//!   [`IMPORT_REFUSED_CONSTITUTION`]; its issue column is `-`.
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
//! named in [`DECODE_REJECT_VECTORS`] — reviewed as exact signal bytes the Haskell wire
//! decoder refuses — that produces exactly the reviewed result and is recorded here.
//! Any other decode failure (in particular one on an unlisted vector Haskell's rule
//! accepted, a dugite false reject) and a listed vector that is not recorded fail the
//! gate; a recorded entry whose vector now decodes fails it too (the verdict differs).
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

use dugite_primitives::era::Era;

use crate::upstream::fixtures::workspace_root;
use crate::upstream::ledger_rules_replay::replay::{decode_reject_observed, HaskellRule, Verdict};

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
    (
        1197,
        "ledger: mark snapshot keeps delegations of zero-stake credentials",
    ),
    (
        2296,
        "n2c: some failures of a refused transaction are told as text, not as cardano-node's own failure",
    ),
    (
        2297,
        "n2c: script collection errors are left out of a rejection when another rule failed first",
    ),
];

/// The vectors whose signal the Haskell WIRE decoder refuses, and why. The only vectors
/// that may be recorded as a decode rejection; regeneration refuses any other decode
/// failure, and the gate reports it as a harness error.
///
/// ImpSpec builds transactions in memory and never decodes them, so the dump's rule
/// verdict is not the Haskell node's. A node decodes a Conway transaction with
/// `eraDecoder` at `eraProtVerLow @ConwayEra` = 9 (cardano-ledger rev
/// 8af7a3a915a28ddfb091948dadc90b5609376a07, `Core/Era.hs` L259-260,
/// `Internal/Definition/Era.hs` L132-133), on tx submission (ouroboros-consensus rev
/// 88ae3dbc203891130b77247d9efd0f5606da1533, `Shelley/Ledger/Mempool.hs` L286-290) and
/// in blocks (`Shelley/Ledger/Block.hs` L325-327).
///
/// * `HardForkInitiation` to protocol version 13 (Haskell's rule rejected it with
///   `ProposalCantFollow`): `decodeProtVer` (`BaseTypes.hs` L254-262) fails with
///   "Protocol version N exceeds the maximum expected version of M", M = succ
///   (ProtVerHigh era) = 12 in Conway; the `HardForkInitiation` decoder uses it
///   (`Conway/Governance/Procedures.hs` L946-965).
/// * A metadata `bytes` or `text` leaf over 64 bytes (Haskell's rule ACCEPTED it:
///   upstream's `UtxowSpec` "A malformed metadatum does nothing",
///   `genInvalidMetadata`): `decodeMetadatum` (`Metadata.hs` L156-180) fails with
///   "bytes .size (0..64): bytestring exceeds 64 bytes" / "text .size (0..64): text
///   exceeds 64 bytes" (UTF-8 byte length) whenever the decoder version is above 2. Since
///   Alonzo no rule checks metadata size (`validateAlonzoTxAuxData` checks scripts
///   only), so the wire decoder is the node's only guard.
///
/// The sources cited are the same in cardano-ledger 12.0.1, whose vectors these are. Dijkstra
/// refuses the metadata text as well.
///
/// Ids are positional and the ImpSpec is randomised (no seed), so a corpus bump can put
/// another vector under an id. Each entry is therefore bound to what was reviewed: the
/// corpus tag, the SHA-256 of the signal bytes, Haskell's rule verdict and the EXACT
/// decode error text. [`decode_reject_check`] requires all of them.
pub const DECODE_REJECT_VECTORS: &[DecodeRejectVector] = &[
    DecodeRejectVector {
        id: "LEDGER/test_1355",
        corpus_tag: CORPUS_12_0_1,
        sig_sha256: "31945f0b013c3e5fd99293d1fc2429a8504e92cf2f5fc79932e93e83aee459e8",
        rule: HaskellRule::Rejected,
        error: DECODE_REJECT_PV13_ERROR,
    },
    DecodeRejectVector {
        id: "LEDGER/test_1359",
        corpus_tag: CORPUS_12_0_1,
        sig_sha256: "23aaafc6426e9fbc0b4b7bf0a3acfdfe200d962eda867f32c97a5c61b31404f1",
        rule: HaskellRule::Rejected,
        error: DECODE_REJECT_PV13_ERROR,
    },
    // Conway and Dijkstra: a text of more than 64 bytes as metadata.
    DecodeRejectVector {
        id: "LEDGER/test_5679",
        corpus_tag: CORPUS_12_0_1,
        sig_sha256: "145501ab6c460fd4a6a734f2be03b693aa61a7bc91038cac5f2cf89e27330ff4",
        rule: HaskellRule::Accepted,
        error: DECODE_REJECT_METADATUM_TEXT_ERROR,
    },
    DecodeRejectVector {
        id: "LEDGER/test_19576",
        corpus_tag: CORPUS_12_0_1,
        sig_sha256: "d8966beffeadd51897d2239a4058e97c6dde93aeab1a361187e6de6a5a07f241",
        rule: HaskellRule::Accepted,
        error: DECODE_REJECT_METADATUM_TEXT_ERROR,
    },
];

/// The corpus the entries were reviewed on. Its ledger-rules vectors are of cardano-node 12.0.1.
const CORPUS_12_0_1: &str = "conformance-corpus-v20261231-203432";

const DECODE_REJECT_PV13_ERROR: &str =
    "CBOR decoding error: Protocol version 13 exceeds the maximum expected version of 12";

/// `genInvalidMetadata` draws a bytes or a text leaf; the corpus pinned has the text one.
const DECODE_REJECT_METADATUM_TEXT_ERROR: &str =
    "CBOR decoding error: text .size (0..64): text exceeds 64 bytes";

/// One reviewed decode rejection; see [`DECODE_REJECT_VECTORS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeRejectVector {
    pub id: &'static str,
    /// The corpus release tag the id was reviewed against.
    pub corpus_tag: &'static str,
    /// SHA-256 (lower-case hex) of the reviewed signal bytes (`conformance_dump_sig.cbor`).
    pub sig_sha256: &'static str,
    /// Haskell's (in-memory) rule verdict on the vector.
    pub rule: HaskellRule,
    /// dugite's decode error, exactly (`Display` of the decode error).
    pub error: &'static str,
}

impl DecodeRejectVector {
    /// The observed result this reviewed vector produces.
    pub fn observed(&self) -> String {
        decode_reject_observed(self.error, self.sig_sha256, self.rule)
    }
}

/// Whether `observed` (a decode-rejection result for `id`) is exactly the reviewed one
/// for the corpus `tag`: the id is listed, its pinned corpus is `tag`, and the observed
/// result is the one the pinned rule verdict, signal digest and error text produce.
/// `Err` names what differs.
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
    if observed != v.observed() {
        return Err(format!(
            "{id}: the decode rejection is not the reviewed one ({:?} rule verdict, signal \
             {}, error `{}`): {observed}",
            v.rule, v.sig_sha256, v.error
        ));
    }
    Ok(())
}

/// The one refusal of an imported state that may be recorded.
///
/// The ImpSpec of Dijkstra writes another constitution into the enact state by hand, for the
/// guardrails script of its proposals. The enact state is then not the one that the DRep pulser
/// carries, which no chain gives, and the production importer refuses it. Such a vector is not
/// compared at all: it is recorded, so that their number cannot grow unseen, and any other refusal
/// stays a harness error.
pub const IMPORT_REFUSED_CONSTITUTION: &str = "import refused: applying the imported DRep \
     pulser's plan produces a governance state that differs from the enact state it carries in: \
     constitution";

/// The observed result for a state the importer refuses.
pub fn import_refused_observed(msg: &str) -> String {
    format!("IMPORT_REFUSED {msg}")
}

/// Whether `observed` is the reviewed refusal of an import.
pub fn import_refused_check(observed: &str) -> Result<(), String> {
    if observed == import_refused_observed(IMPORT_REFUSED_CONSTITUTION) {
        Ok(())
    } else {
        Err(format!("not the reviewed refusal of an import: {observed}"))
    }
}

/// Whether a result carries no issue: both sides refuse, or nothing could be compared.
fn has_no_issue(observed: &str) -> bool {
    observed.starts_with("AGREED_REJECT")
        || observed.starts_with("IMPORT_REFUSED")
        || is_decode_reject(observed)
}

/// Whether `observed` is a decode-rejection result (either class).
pub fn is_decode_reject(observed: &str) -> bool {
    observed.starts_with("DECODE_REJECT")
}

/// `(era, LEDGER vectors, NEWEPOCH vectors)`.
pub type EraCount = (Era, usize, usize);

/// The number of LEDGER and NEWEPOCH vectors of each era that each pinned corpus holds. A corpus
/// with fewer (a truncated download) fails instead of passing on what is left; a
/// new corpus tag must be added here with its counts.
pub const CORPUS_COUNTS: &[(&str, &[EraCount])] = &[
    (
        "conformance-corpus-v20261128-084556",
        &[(Era::Conway, 7478, 530)],
    ),
    // Conway vectors only (Dijkstra excluded at capture: 8880 LEDGER, 591 NEWEPOCH).
    (
        "conformance-corpus-v20261217-144327",
        &[(Era::Conway, 7992, 559)],
    ),
    (
        CORPUS_12_0_1,
        &[(Era::Conway, 8365, 684), (Era::Dijkstra, 11235, 871)],
    ),
];

/// The vector counts pinned for `tag`.
pub fn pinned_counts(tag: &str) -> Option<&'static [EraCount]> {
    CORPUS_COUNTS
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, counts)| *counts)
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
            let agreed = has_no_issue(obs);
            if agreed && issue != "-" {
                return Err(format!(
                    "line {}: {id}: an agreed rejection, or a state that cannot be imported, has no issue",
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
             # an entry without an issue. A DECODE_REJECT[_RULE_ACCEPTED] is the Haskell wire decoder's\n\
             # refusal of those exact signal bytes, which dugite shares; only the vectors named in\n\
             # expected.rs DECODE_REJECT_VECTORS may carry one, with the cardano-ledger source cited there.\n\
             # IMPORT_REFUSED: the ImpSpec wrote a state by hand that no chain gives; nothing is compared.\n\
             # REASON_DIFFERS: both refuse, the lists of failures differ (constructor tags; `text` is a\n\
             # failure that dugite can only tell in words).\n\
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
/// * `#1197`: mark-snapshot delegations of zero-stake credentials. A
///   `dormant_epochs` or `non_myopic:likelihood/` difference has no issue (#1198
///   and #1196 are fixed).
/// * No `ACCEPTED_BY_DUGITE_REJECTED_BY_HASKELL` result has an issue: the last
///   ones (#1190, #1191, and `LEDGER/test_5672`, which was attributed to #1192
///   but was a cross-purpose proposal parent, #1223) are fixed. A new one is
///   an error until an issue is filed for it and a rule keyed by vector id is
///   added here (the observed result does not carry the transaction).
///
/// * `#2296` and `#2297`: lists of failures that differ, see [`issue_for_reasons`]. A list with
///   the same failures in another order has no issue.
///
/// `Ok(None)` for an `AGREED_REJECT`, `DECODE_REJECT` or `IMPORT_REFUSED` (no issue). `Err` for a result that fits
/// none of these: regeneration then fails instead of inventing an issue.
pub fn issue_for(id: &str, observed: &str) -> Result<Option<String>, String> {
    if has_no_issue(observed) {
        return Ok(None);
    }
    if let Some(lists) = observed.strip_prefix("REASON_DIFFERS ") {
        return issue_for_reasons(lists)
            .map(Some)
            .ok_or_else(|| format!("{id}: no issue covers `{observed}`"));
    }
    // `#1197` covers a result only when EVERY class it differs in is one it
    // explains: a mark-snapshot delegation difference. Another class alongside
    // it (a `dormant_epochs` or `gov:` difference, say) is unexplained and must
    // fail here instead of being absorbed by that issue.
    let keys_of = |tag: &str| -> Vec<&str> {
        observed
            .split_whitespace()
            .find_map(|w| w.strip_prefix(tag))
            .map(|v| v.split(',').filter(|k| *k != "none").collect())
            .unwrap_or_default()
    };
    let (post, pre) = (keys_of("post="), keys_of("pre="));
    let explained = |k: &&str| k.starts_with("snapshots:mark/deleg/");
    if !post.is_empty() && post.iter().chain(pre.iter()).all(explained) {
        return Ok(Some("#1197".into()));
    }
    Err(format!("{id}: no issue covers `{observed}`"))
}

/// The issues of two lists of failures, `dugite=<paths> haskell=<paths> pre=none #<digest>`.
///
/// What both sides tell with a tag is taken out first. Then there may be left, on our side, only
/// text (`#2296`), and on Haskell's the failures it stands for. CollectErrors (`1.0.0`) beside
/// other failures is missing with us because we stop after phase 1 (`#2297`). Anything else is
/// unexplained: a failure of ours that Haskell does not have, or one of Haskell's that we do not
/// tell at all.
fn issue_for_reasons(lists: &str) -> Option<String> {
    let of = |tag: &str| -> Option<Vec<&str>> {
        let paths = lists.split_whitespace().find_map(|w| w.strip_prefix(tag))?;
        Some(paths.split('+').collect())
    };
    let (ours, mut theirs) = (of("dugite=")?, of("haskell=")?);
    if of("pre=")? != ["none"] {
        return None;
    }
    let others = theirs.len() > 1;
    let mut text = false;
    for path in ours {
        if path == "text" {
            text = true;
        } else {
            theirs.remove(theirs.iter().position(|p| *p == path)?);
        }
    }
    let collection = others && theirs.contains(&"1.0.0");
    if collection {
        theirs.retain(|p| *p != "1.0.0");
    }
    match (text, collection, theirs.is_empty()) {
        (true, false, false) => Some("#2296".into()),
        (true, true, false) => Some("#2296,#2297".into()),
        (false, true, true) => Some("#2297".into()),
        _ => None,
    }
}

/// The entry to record for a vector's verdict, or `None` for a plain match. `Err`
/// when a result fits no issue (regeneration then fails; it never invents one).
pub fn entry_for(id: &str, verdict: &Verdict) -> Result<Option<Entry>, String> {
    match verdict {
        Verdict::Match | Verdict::SameReject => Ok(None),
        Verdict::HarnessError(e) => Err(format!("{id}: harness error: {e}")),
        Verdict::DecodeReject(o) => {
            decode_reject_check(id, &manifest_tag()?, o)
                .map_err(|e| format!("{id}: a harness error, never recorded: {e}"))?;
            Ok(Some(Entry {
                observed: o.clone(),
                issue: "-".into(),
            }))
        }
        Verdict::ImportRefused(o) => {
            import_refused_check(o).map_err(|e| format!("{id}: a harness error: {e}"))?;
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
        // The one reviewed refusal of an import is judged like any other result.
        (Verdict::ImportRefused(o), _) if import_refused_check(o).is_err() => {
            Gate::HarnessError(import_refused_check(o).expect_err("checked above"))
        }
        (Verdict::Match | Verdict::SameReject, None) => Gate::Ok,
        (Verdict::Match | Verdict::SameReject, Some(r)) => Gate::NowMatches {
            recorded: r.clone(),
        },
        (
            Verdict::Diverges(o)
            | Verdict::AgreedReject(o)
            | Verdict::DecodeReject(o)
            | Verdict::ImportRefused(o),
            None,
        ) => Gate::Unknown {
            observed: o.clone(),
        },
        (
            Verdict::Diverges(o)
            | Verdict::AgreedReject(o)
            | Verdict::DecodeReject(o)
            | Verdict::ImportRefused(o),
            Some(r),
        ) if o == r => Gate::Ok,
        (
            Verdict::Diverges(o)
            | Verdict::AgreedReject(o)
            | Verdict::DecodeReject(o)
            | Verdict::ImportRefused(o),
            Some(r),
        ) => Gate::Changed {
            recorded: r.clone(),
            observed: o.clone(),
        },
    }
}
