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
//! dropped. A file is scanned up to its first `#[cfg(test)] mod`, and `tests.rs` /
//! `*_tests.rs` files are skipped.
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
    ("DUGITE_VOLATILE_RETAIN", Kind::Operational),
    ("DUGITE_SHUTDOWN_DEADLINE_SECS", Kind::Operational),
    ("DUGITE_DECODE_FAIL_DUMP", Kind::Diagnostic),
    ("DUGITE_DUMP_DIGEST", Kind::Diagnostic),
    ("DUGITE_DUMP_LEDGER_PROBE", Kind::Diagnostic),
    ("DUGITE_POST_APPLY_TIMING", Kind::Diagnostic),
    ("RUST_LOG", Kind::Diagnostic),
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

fn names_in(src: &str) -> Vec<String> {
    let mut names = Vec::new();
    // Non-test part of the file only: up to the first `#[cfg(test)] mod ...` (a lone
    // `#[cfg(test)] use ...` near the top of a file does not end the production code).
    let mut end = src.len();
    for (i, _) in src.match_indices("#[cfg(test)]") {
        if src[i + "#[cfg(test)]".len()..]
            .trim_start()
            .starts_with("mod ")
        {
            end = i;
            break;
        }
    }
    let body = &src[..end];
    for call in ["env::var(", "env::var_os("] {
        let mut rest = body;
        while let Some(i) = rest.find(call) {
            rest = &rest[i + call.len()..];
            let arg = rest.trim_start();
            if let Some(lit) = arg.strip_prefix('"') {
                if let Some(end) = lit.find('"') {
                    names.push(lit[..end].to_string());
                }
            }
        }
    }
    names
}

#[test]
fn every_env_var_read_on_a_validation_path_is_reviewed() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = std::collections::BTreeSet::new();
    let mut production_source = String::new();
    for c in CRATES {
        let mut files = Vec::new();
        rust_files(&root.join(c).join("src"), &mut files);
        for f in files {
            let name = f.file_name().unwrap().to_string_lossy().to_string();
            if name == "tests.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            let src = std::fs::read_to_string(&f).unwrap();
            for n in names_in(&src) {
                found.insert(n);
            }
            production_source.push_str(&src);
        }
    }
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
