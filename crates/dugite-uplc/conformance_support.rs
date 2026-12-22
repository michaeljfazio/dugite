//! Corpus discovery, size pins and the skip list of the UPLC conformance
//! harness. Included by `#[path]` from `build.rs`, `tests/conformance.rs` and
//! `tests/conformance_harness_checks.rs`, so the checks that keep the suite
//! from passing on less than the whole corpus are themselves tested without
//! the corpus (#1866).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

/// Textual (`.uplc`) cases in the pinned corpus: plutus 1.71.0.0,
/// `plutus-conformance/test-cases/uplc/evaluation`.
pub const TEXTUAL_CASES: usize = 1009;

/// Flat (`.flat`) cases in the same corpus: every textual case outside
/// [`DIRS_WITH_NO_FLAT_FILES`].
pub const FLAT_CASES: usize = 906;

/// Directories whose vectors test the textual parser only, so they ship no
/// `.flat` input (`PlutusConformance.Common.dirsWithNoFlatFiles`).
const DIRS_WITH_NO_FLAT_FILES: [&str; 2] = ["builtin/parser", "term/parser"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `<name>.uplc`, golden `<name>.uplc.expected`.
    Textual,
    /// `<name>.flat`, golden `<name>.flat.expected` (plutus >= 1.67).
    Flat,
}

#[derive(Debug)]
pub struct Vector {
    pub format: Format,
    /// Sanitised Rust identifier for the `#[test]` fn name.
    pub test_name: String,
    /// Forward-slashed directory relative to the corpus root (used for skip
    /// list lookup and runner diagnostics).
    pub rel_dir: String,
    /// Absolute path to the `.uplc` / `.flat` input.
    pub input_path: PathBuf,
    /// Absolute path to the `.uplc.expected` / `.flat.expected` golden.
    pub expected_path: PathBuf,
    /// Absolute path to the budget golden.
    pub budget_path: PathBuf,
}

/// The vectors under `root`, sorted by test name.
///
/// `Ok(None)` only when `root` is absent and the corpus is not `require`d. A
/// corpus that is present must hold exactly the pinned number of cases.
pub fn load_corpus(root: &Path, require: bool) -> Result<Option<Vec<Vector>>, String> {
    if !root.is_dir() {
        return if require {
            Err(format!(
                "DUGITE_REQUIRE_UPSTREAM=1 but the Plutus conformance corpus is missing at {}. \
                 Run: cargo xtask download-upstream-fixtures --area plutus",
                root.display()
            ))
        } else {
            Ok(None)
        };
    }

    let mut vectors = Vec::new();
    collect(root, root, &mut vectors)?;
    vectors.sort_by(|a, b| a.test_name.cmp(&b.test_name));
    check_counts(&vectors, TEXTUAL_CASES, FLAT_CASES)
        .map_err(|e| format!("{e} (corpus at {})", root.display()))?;
    Ok(Some(vectors))
}

pub fn check_counts(vectors: &[Vector], textual: usize, flat: usize) -> Result<(), String> {
    let count = |f: Format| vectors.iter().filter(|v| v.format == f).count();
    let (got_textual, got_flat) = (count(Format::Textual), count(Format::Flat));
    if (got_textual, got_flat) == (textual, flat) {
        return Ok(());
    }
    Err(format!(
        "the Plutus conformance corpus has {got_textual} textual and {got_flat} flat cases, \
         but conformance_support.rs pins {textual} and {flat}. A partial or stale download: \
         re-run `cargo xtask download-upstream-fixtures --area plutus`. If the pin in \
         manifest.toml moved, update the counts from the new corpus."
    ))
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<Vector>) -> Result<(), String> {
    let read = fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
    for ent in read {
        let path = ent
            .map_err(|e| format!("read {}: {e}", dir.display()))?
            .path();
        if path.is_dir() {
            collect(root, &path, out)?;
            continue;
        }
        // Match exactly *.uplc (NOT *.uplc.expected / *.budget.expected).
        // The `.flat` sibling is picked up alongside it.
        if path.extension().and_then(OsStr::to_str) != Some("uplc") {
            continue;
        }
        let rel_dir = dir
            .strip_prefix(root)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");

        let test_name = sanitise_test_name(&rel_dir);
        // plutus >= 1.67 names the budget golden `<name>.budget.expected`;
        // it is shared by the `.uplc` and `.flat` inputs.
        let budget_path = path.with_extension("budget.expected");

        out.push(Vector {
            format: Format::Textual,
            test_name: test_name.clone(),
            rel_dir: rel_dir.clone(),
            input_path: path.clone(),
            expected_path: path.with_extension("uplc.expected"),
            budget_path: budget_path.clone(),
        });

        // Upstream treats a missing `.flat` as an error outside the
        // parser-only directories; so do we.
        let flat = path.with_extension("flat");
        if flat.exists() {
            out.push(Vector {
                format: Format::Flat,
                test_name: format!("flat_{test_name}"),
                rel_dir,
                input_path: flat,
                expected_path: path.with_extension("flat.expected"),
                budget_path,
            });
        } else if !DIRS_WITH_NO_FLAT_FILES
            .iter()
            .any(|d| rel_dir == *d || rel_dir.starts_with(&format!("{d}/")))
        {
            return Err(format!("conformance vector {rel_dir} has no .flat input"));
        }
    }
    Ok(())
}

/// Map a corpus-relative directory like `builtin/semantics/addInteger/addInteger-1`
/// to a Rust identifier `builtin_semantics_addinteger_addinteger_1`.
fn sanitise_test_name(rel_forward: &str) -> String {
    let mut s: String = rel_forward
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .to_lowercase();
    // Cargo test names must not start with a digit.
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert(0, '_');
    }
    s
}

/// The parsed skip list: `<dir>` (both modes) or `<dir> textual|flat`.
#[derive(Debug, Default)]
pub struct SkipList(BTreeSet<(String, Option<&'static str>)>);

impl SkipList {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut out = BTreeSet::new();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let mut words = line.split_whitespace();
            let Some(dir) = words.next() else { continue };
            let mode = match words.next() {
                None => None,
                Some("textual") => Some("textual"),
                Some("flat") => Some("flat"),
                Some(other) => return Err(format!("skip list: unknown mode `{other}`: {line}")),
            };
            if words.next().is_some() {
                return Err(format!("skip list: trailing words: {line}"));
            }
            out.insert((dir.to_string(), mode));
        }
        Ok(Self(out))
    }

    pub fn skips(&self, v: &Vector) -> bool {
        self.0
            .iter()
            .any(|(dir, mode)| *dir == v.rel_dir && mode.is_none_or(|m| m == mode_of(v)))
    }

    /// Entries that name no case in `vectors`.
    pub fn unmatched(&self, vectors: &[Vector]) -> Vec<String> {
        self.0
            .iter()
            .filter(|(dir, mode)| {
                !vectors
                    .iter()
                    .any(|v| v.rel_dir == *dir && mode.is_none_or(|m| m == mode_of(v)))
            })
            .map(|(dir, mode)| match mode {
                Some(m) => format!("{dir} {m}"),
                None => dir.clone(),
            })
            .collect()
    }
}

fn mode_of(v: &Vector) -> &'static str {
    match v.format {
        Format::Textual => "textual",
        Format::Flat => "flat",
    }
}

/// Run a skip-listed case and fail if it passes: the entry is stale.
pub fn assert_skip_still_fails(rel_dir: &str, case: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(case)).is_ok() {
        panic!(
            "[{rel_dir}] is listed in tests/conformance_skip.txt but passes: \
             remove the stale entry"
        );
    }
}
