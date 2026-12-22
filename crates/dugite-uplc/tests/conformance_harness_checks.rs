//! The UPLC conformance harness must not be able to pass on less than the
//! pinned corpus, or keep a skip entry for a case that passes (#1866). Needs
//! no corpus and no feature, so every workspace test run covers it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../conformance_support.rs"]
#[allow(dead_code)]
mod support;

use std::fs;
use std::path::Path;
use support::{
    assert_skip_still_fails, check_counts, load_corpus, SkipList, FLAT_CASES, TEXTUAL_CASES,
};

/// A synthetic corpus of the pinned shape; `FLAT_CASES` of the
/// `TEXTUAL_CASES` directories carry a `.flat`.
fn write_corpus(root: &Path) {
    for i in 0..TEXTUAL_CASES {
        let parser_only = i >= FLAT_CASES;
        let group = if parser_only { "term/parser" } else { "term/x" };
        let dir = root.join(format!("{group}/case-{i}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("c.uplc"), "").unwrap();
        if !parser_only {
            fs::write(dir.join("c.flat"), "").unwrap();
        }
    }
}

fn error(root: &Path, require: bool) -> String {
    load_corpus(root, require).expect_err("the corpus must be refused")
}

#[test]
fn a_missing_corpus_fails_only_when_required() {
    let tmp = tempfile::tempdir().unwrap();
    let absent = tmp.path().join("plutus");
    assert!(load_corpus(&absent, false).unwrap().is_none());
    assert!(error(&absent, true).contains("is missing"));
}

#[test]
fn the_pinned_corpus_loads_and_a_partial_one_does_not() {
    let tmp = tempfile::tempdir().unwrap();
    write_corpus(tmp.path());
    let all = load_corpus(tmp.path(), true).unwrap().unwrap();
    assert_eq!(all.len(), TEXTUAL_CASES + FLAT_CASES);

    // One whole case gone: both counts are off by one, required or not.
    fs::remove_dir_all(tmp.path().join("term/x/case-0")).unwrap();
    for require in [false, true] {
        let e = error(tmp.path(), require);
        assert!(e.contains("1008 textual and 905 flat"), "{e}");
    }
}

#[test]
fn an_empty_corpus_directory_is_not_a_corpus() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(error(tmp.path(), false).contains("0 textual and 0 flat"));
}

#[test]
fn a_missing_flat_input_fails() {
    // `term/var/var.flat` used to switch flat mode off for the whole corpus.
    let tmp = tempfile::tempdir().unwrap();
    write_corpus(tmp.path());
    fs::remove_file(tmp.path().join("term/x/case-7/c.flat")).unwrap();
    assert!(error(tmp.path(), true).contains("term/x/case-7 has no .flat input"));
}

#[test]
fn check_counts_compares_both_halves() {
    assert!(check_counts(&[], 0, 0).is_ok());
    assert!(check_counts(&[], 1, 0).is_err());
    assert!(check_counts(&[], 0, 1).is_err());
}

#[test]
fn a_skip_entry_that_passes_fails_the_run() {
    let passed = std::panic::catch_unwind(|| assert_skip_still_fails("term/x", || ()));
    let message = *passed.unwrap_err().downcast::<String>().unwrap();
    assert!(message.contains("remove the stale entry"), "{message}");
    assert_skip_still_fails("term/x", || panic!("still a gap"));
}

#[test]
fn skip_entries_select_modes_and_must_match_a_case() {
    let tmp = tempfile::tempdir().unwrap();
    write_corpus(tmp.path());
    let all = load_corpus(tmp.path(), true).unwrap().unwrap();
    let skipped = |text: &str| {
        let skip = SkipList::parse(text).unwrap();
        all.iter().filter(|v| skip.skips(v)).count()
    };
    assert_eq!(skipped("term/x/case-1 # why"), 2);
    assert_eq!(skipped("term/x/case-1 flat"), 1);
    assert_eq!(skipped("term/x/case-1 textual"), 1);
    assert_eq!(skipped("# term/x/case-1"), 0);

    // A parser-only directory has no flat case to skip.
    let parser = format!("term/parser/case-{FLAT_CASES}");
    let skip = SkipList::parse(&format!("{parser} flat\nterm/x/gone")).unwrap();
    assert_eq!(
        skip.unmatched(&all),
        [format!("{parser} flat"), "term/x/gone".to_string()]
    );
    assert!(SkipList::parse("term/x/case-1 flatt").is_err());
}
