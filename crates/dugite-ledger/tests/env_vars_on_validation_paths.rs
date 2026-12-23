//! Every environment variable read by the crates that decide a verdict is on a reviewed list.
//!
//! A verdict (block validity, `is_valid` agreement, collateral, a decode refusal, mempool
//! admission) must be a pure function of the chain and the node's configured protocol
//! parameters: cardano-node has no environment switch on that path, so a stray variable must
//! not be able to make this node diverge. `DUGITE_PHASE2_UNCAPPED` once lifted the
//! per-redeemer budget cap that way, silently (#1220).
//!
//! This scans the non-test source of the verdict-bearing crates for `env::var("NAME")` /
//! `env::var_os("NAME")` and compares the names with `REVIEWED` in both directions: a new read
//! fails the test until someone classifies it here, and a removed read fails it until it is
//! dropped. Comments and the bodies of inline `#[cfg(test)] mod { ... }` blocks are not scanned
//! (production code AFTER an inline test module still is), and `tests.rs` / `*_tests.rs` files
//! are skipped. A read whose argument is not a string literal (`env::var(SOME_CONST)`) cannot
//! be classified by name, so it fails the test unless its file is in
//! `CONST_NAMED_DIAGNOSTICS`.
//!
//! Categories:
//! * `Diagnostic`: output only (dump directories, timing, traces, logging); no effect on a
//!   result.
//! * `Performance`: sizes, thread counts, batching; the result is the same for every value.
//! * `Operational`: storage, networking or shutdown behaviour that does not decide whether a
//!   block or transaction is accepted.
//! * `VerdictEscapeHatch`: CAN change a verdict. Each is an operator-only switch, default off,
//!   that is read once per process and logs a WARN naming itself when it is on, so a node
//!   running one is never silently divergent. Do not add one for convenience: remove the need
//!   instead.
use std::path::PathBuf;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Kind {
    Diagnostic,
    Performance,
    Operational,
    VerdictEscapeHatch,
}

const REVIEWED: &[(&str, Kind)] = &[
    // dugite-ledger, state/apply.rs
    ("DUGITE_PHASE2_APPLY_FATAL", Kind::VerdictEscapeHatch),
    ("DUGITE_PHASE1_COUNT_AND_CONTINUE", Kind::VerdictEscapeHatch),
    ("DUGITE_BLOCK_APPLY_TIMING", Kind::Diagnostic),
    ("DUGITE_BLOCK_APPLY_TIMING_MIN_MS", Kind::Diagnostic),
    // dugite-ledger, plutus.rs
    ("DUGITE_PHASE2_DUMP_DIR", Kind::Diagnostic),
    ("DUGITE_PHASE2_POOL_THREADS", Kind::Performance),
    // dugite-ledger, state/epoch_state_debug.rs and reward_debug.rs
    ("DUGITE_EPOCH_STATE_DUMP_SKIP_UTXO", Kind::Diagnostic),
    ("DUGITE_EPOCH_STATE_DUMP_SKIP_ASSETS", Kind::Diagnostic),
    // dugite-uplc
    ("DUGITE_UPLC_BUILTIN_TRACE", Kind::Diagnostic),
    ("DUGITE_DUMP_CTX", Kind::Diagnostic),
    ("DUGITE_DUMP_APPLIED_DIR", Kind::Diagnostic),
    ("DUGITE_DUMP_FAILED_ONLY", Kind::Diagnostic),
    // dugite-node: the switches that change a verdict.
    ("DUGITE_TRUSTED_CATCHUP", Kind::VerdictEscapeHatch),
    ("DUGITE_REPLAY_LIMIT", Kind::VerdictEscapeHatch),
    // dugite-node: everything else.
    ("DUGITE_DEFER_PHASE2_WINDOW", Kind::Performance),
    ("DUGITE_DEFER_PHASE2_MAX_ITEMS", Kind::Performance),
    ("DUGITE_BLOCKFETCH_MAX_RANGE", Kind::Performance),
    ("DUGITE_FETCHED_BLOCKS_CAP", Kind::Performance),
    ("DUGITE_PIPELINE_DEPTH", Kind::Performance),
    ("DUGITE_MITHRIL_DOWNLOAD_PARALLELISM", Kind::Performance),
    ("DUGITE_LSM_WAL_DURING_SYNC", Kind::Operational),
    ("DUGITE_NO_MAINT", Kind::Operational),
    ("DUGITE_METRICS_HOST", Kind::Operational),
    ("DUGITE_VOLATILE_RETAIN", Kind::Operational),
    ("DUGITE_SHUTDOWN_DEADLINE_SECS", Kind::Operational),
    ("DUGITE_DECODE_FAIL_DUMP", Kind::Diagnostic),
    ("DUGITE_DUMP_DIGEST", Kind::Diagnostic),
    ("DUGITE_DUMP_LEDGER_PROBE", Kind::Diagnostic),
    ("DUGITE_POST_APPLY_TIMING", Kind::Diagnostic),
    ("RUST_LOG", Kind::Diagnostic),
    // dugite-node, child_test.rs: only in the test binary (`#[cfg(test)] mod child_test;`).
    ("DUGITE_TEST_CHILD_DIR", Kind::Operational),
];

/// Names read through a constant (`env::var(ENV_OUTPUT_DIR)`), which the textual scan cannot see.
/// They are all in the two `*_debug.rs` dump modules, which only write files.
const CONST_NAMED_DIAGNOSTICS: &[&str] = &["epoch_state_debug.rs", "reward_debug.rs"];

const CRATES: &[&str] = &[
    "dugite-ledger",
    "dugite-uplc",
    "dugite-serialization",
    "dugite-consensus",
    "dugite-primitives",
    "dugite-crypto",
    "dugite-mempool",
    "dugite-node",
];

fn rust_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `src` with comments blanked and every inline `#[cfg(test)] mod NAME { ... }` body removed.
/// String, raw-string and char literals are kept and skipped over, so a brace or `//` inside
/// one does not confuse the scan.
fn production_code(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    // Copy one literal starting at `i` (b[i] is its opening quote or `r`), returning its end.
    let literal_end = |i: usize| -> usize {
        if b[i] == b'r' {
            let mut j = i + 1;
            let mut hashes = 0;
            while b[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            j += 1; // opening quote
            loop {
                if b[j] == b'"'
                    && b[j + 1..]
                        .iter()
                        .take(hashes)
                        .filter(|c| **c == b'#')
                        .count()
                        == hashes
                {
                    return j + 1 + hashes;
                }
                j += 1;
            }
        }
        let quote = b[i];
        let mut j = i + 1;
        while b[j] != quote {
            if b[j] == b'\\' {
                j += 1;
            }
            j += 1;
        }
        j + 1
    };
    // Is b[i..] the start of a char literal (and not a lifetime)?
    let is_char = |i: usize| -> bool {
        if b.get(i + 1) == Some(&b'\\') {
            return true;
        }
        let rest = &src[i + 1..];
        let mut cs = rest.char_indices();
        matches!((cs.next(), cs.next()), (Some(_), Some((_, '\''))))
    };
    let is_raw = |i: usize| -> bool {
        b[i] == b'r'
            && {
                let ident = |k: usize| b[k].is_ascii_alphanumeric() || b[k] == b'_';
                // `r"`, or the byte form `br"`.
                i == 0 || !ident(i - 1) || (b[i - 1] == b'b' && (i == 1 || !ident(i - 2)))
            }
            && matches!(b.get(i + 1), Some(b'"') | Some(b'#'))
            && {
                let mut j = i + 1;
                while b.get(j) == Some(&b'#') {
                    j += 1;
                }
                b.get(j) == Some(&b'"')
            }
    };
    while i < b.len() {
        if src[i..].starts_with("//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if src[i..].starts_with("/*") {
            let mut depth = 0;
            while i < b.len() {
                if src[i..].starts_with("/*") {
                    depth += 1;
                    i += 2;
                } else if src[i..].starts_with("*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(' ');
        } else if b[i] == b'"' || is_raw(i) || (b[i] == b'\'' && is_char(i)) {
            let end = literal_end(i);
            out.push_str(&src[i..end]);
            i = end;
        } else if src[i..].starts_with("#[cfg(test)]") && {
            let after = src[i + "#[cfg(test)]".len()..].trim_start();
            after.starts_with("mod ") && {
                let semi = after.find(';');
                let brace = after.find('{');
                matches!((brace, semi), (Some(br), Some(se)) if br < se)
                    || (brace.is_some() && semi.is_none())
            }
        } {
            // Skip the attribute, `mod NAME`, and the balanced `{ ... }` body.
            while b[i] != b'{' {
                i += 1;
            }
            let mut depth = 0;
            while i < b.len() {
                if src[i..].starts_with("//") {
                    while i < b.len() && b[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                if b[i] == b'"' || is_raw(i) || (b[i] == b'\'' && is_char(i)) {
                    i = literal_end(i);
                    continue;
                }
                if b[i] == b'{' {
                    depth += 1;
                } else if b[i] == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                i += 1;
            }
        } else {
            let ch = src[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// The `env::var` / `env::var_os` reads in `code`: the literal names, and the text of every
/// argument that is not a string literal.
fn reads_in(code: &str) -> (Vec<String>, Vec<String>) {
    let mut names = Vec::new();
    let mut non_literal = Vec::new();
    for call in ["env::var(", "env::var_os("] {
        let mut rest = code;
        while let Some(i) = rest.find(call) {
            rest = &rest[i + call.len()..];
            let arg = rest.trim_start();
            match arg.strip_prefix('"') {
                Some(lit) => {
                    if let Some(end) = lit.find('"') {
                        names.push(lit[..end].to_string());
                    }
                }
                None => {
                    let end = arg.find(')').unwrap_or(arg.len()).min(60);
                    non_literal.push(arg[..end].to_string());
                }
            }
        }
    }
    (names, non_literal)
}

/// The scanner itself: a read after an inline test module is seen, reads inside one (and in
/// comments and strings) are not, and a non-literal argument is reported.
#[test]
fn the_scanner_sees_production_code_after_an_inline_test_module() {
    let src = r##"
fn a() { std::env::var("BEFORE"); }
// std::env::var("IN_A_COMMENT");
/* std::env::var("IN_A_BLOCK_COMMENT") */
#[cfg(test)]
mod tests {
    fn t() { let _ = '{'; let s = "}"; let r = r#"}"#; std::env::var("IN_TESTS"); }
}
fn b<'a>(x: &'a str) { std::env::var("AFTER"); std::env::var_os(SOME_CONST); }
#[cfg(test)]
mod other_tests;
fn c() { std::env::var("AFTER_FILE_MODULE"); }
"##;
    let (names, non_literal) = reads_in(&production_code(src));
    assert_eq!(names, vec!["BEFORE", "AFTER", "AFTER_FILE_MODULE"]);
    assert_eq!(non_literal, vec!["SOME_CONST"]);
}

#[test]
fn every_env_var_read_on_a_validation_path_is_reviewed() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = std::collections::BTreeSet::new();
    let mut production_source = String::new();
    let mut unclassifiable = Vec::new();
    for c in CRATES {
        let mut files = Vec::new();
        rust_files(&root.join(c).join("src"), &mut files);
        for f in files {
            let name = f.file_name().unwrap().to_string_lossy().to_string();
            if name == "tests.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            let code = production_code(&std::fs::read_to_string(&f).unwrap());
            let (names, non_literal) = reads_in(&code);
            found.extend(names);
            if !CONST_NAMED_DIAGNOSTICS.contains(&name.as_str()) {
                for arg in non_literal {
                    unclassifiable.push(format!("{}: env::var({arg})", f.display()));
                }
            }
            production_source.push_str(&code);
        }
    }
    assert!(
        unclassifiable.is_empty(),
        "environment read(s) whose name is not a string literal, so this scan cannot classify \
         them: {unclassifiable:#?}. Read the variable by its literal name, or (for a dump-only \
         module) add the file to CONST_NAMED_DIAGNOSTICS"
    );
    let reviewed: std::collections::BTreeSet<String> =
        REVIEWED.iter().map(|(n, _)| n.to_string()).collect();
    let unreviewed: Vec<_> = found.difference(&reviewed).collect();
    let stale: Vec<_> = reviewed.difference(&found).collect();
    assert!(
        unreviewed.is_empty(),
        "environment variable(s) read on a validation path and not in REVIEWED: {unreviewed:?}. \
         A verdict must not depend on the environment; classify it (and justify a \
         VerdictEscapeHatch) or remove the read"
    );
    assert!(
        stale.is_empty(),
        "REVIEWED lists variable(s) no longer read: {stale:?}; drop them"
    );
    // The switch this guard was written for stays gone.
    assert!(!found.contains("DUGITE_PHASE2_UNCAPPED"));
    // Every switch that can change a verdict announces itself: some `warn!` names it.
    let warns: Vec<&str> = production_source
        .match_indices("warn!(")
        .map(|(i, _)| {
            let mut end = (i + 600).min(production_source.len());
            while !production_source.is_char_boundary(end) {
                end -= 1;
            }
            &production_source[i..end]
        })
        .collect();
    for (name, kind) in REVIEWED {
        if *kind == Kind::VerdictEscapeHatch {
            assert!(
                warns.iter().any(|w| w.contains(name)),
                "{name} can change a verdict, so it must log a WARN naming itself when it is on"
            );
        }
    }
    // The constant-named reads are in files that only write dump files.
    for f in CONST_NAMED_DIAGNOSTICS {
        let hit = std::fs::read_dir(root.join("dugite-ledger/src/state"))
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy() == *f);
        assert!(hit, "{f} moved: update CONST_NAMED_DIAGNOSTICS");
    }
}
