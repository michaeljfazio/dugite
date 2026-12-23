//! The node-diversity `ledger-rules` strict gate and its red-proofs (#1125, Phase 2b of #1114).
//!
//! `ledger_rules_gate` is the gate: it runs all 368 fixtures through dugite's own validation path
//! and compares the result, read off the `ApplyTxErr` bytes, with the committed expected-results
//! contract (`tests/conformance/node-diversity/ledger-rules/expected-results.toml`).  Every other
//! test here proves the gate can fail:
//!
//! * the context a fixture is validated in comes from a real `LedgerState`, and exactly the
//!   documented fields of it are `None` ([`context_none_set_is_the_documented_one`]);
//! * dropping any `initial_state` section turns a fixture red, or is recorded as a section no
//!   rule reads ([`dropping_each_initial_state_section_is_observable`]);
//! * a wrong tag-table entry turns a fixture red ([`a_wrong_tag_table_entry_turns_a_fixture_red`]);
//! * the generic fallback bytes are a failure, never a match ([`generic_fallback_bytes_are_never_a_match`]);
//! * a removed entry, a stale entry, a changed observed result and an unknown id each fail the gate;
//! * the table decodes a real Haskell-produced `ApplyTxErr` ([`the_tag_table_decodes_the_haskell_golden`]);
//! * the oracle's own report scores 368/368 under the same reading of the fixtures.
//!
//! The corpus must be fetched (`just ndc-fetch`).  Without it these tests skip, loudly, unless
//! `DUGITE_NDC_REQUIRE=1` (the just recipes and CI set it), in which case they fail.

use std::collections::{BTreeMap, BTreeSet};

use dugite_conformance::node_diversity::ledger_rules::contract::{self, Entry};
use dugite_conformance::node_diversity::ledger_rules::decode::{
    decode_apply_tx_err, with_rules_override, Wire,
};
use dugite_conformance::node_diversity::ledger_rules::fixture::{corpus_root, load_all, Fixture};
use dugite_conformance::node_diversity::ledger_rules::names::{Named, Vocabulary};
use dugite_conformance::node_diversity::ledger_rules::ndc_names::{
    HASKELL_TO_NDC, NDC_NAMES_WITHOUT_CONSTRUCTOR,
};
use dugite_conformance::node_diversity::ledger_rules::report::{generate, run_all, vocabulary};
use dugite_conformance::node_diversity::ledger_rules::run::{
    run_fixture, Run, Verdict, CONTEXT_NONE_EXPECTED,
};
use dugite_conformance::node_diversity::ledger_rules::state::Section;
use dugite_conformance::node_diversity::ledger_rules::tag_table::{
    Rule, Variant, ARITY, PAYLOAD_ARITY, PAYLOAD_RULES, RULES,
};
use dugite_conformance::node_diversity::pins::{corpora_dir, Pins};
use dugite_conformance::node_diversity::report::{validate_report, RunInfo, Scenario};

const REQUIRE_ENV: &str = "DUGITE_NDC_REQUIRE";
const UPDATE_ENV: &str = "DUGITE_NDC_UPDATE_SNAPSHOT";

/// The corpus is there, or this test says so and returns `false` (and panics when required).
fn have_corpus(test: &str) -> bool {
    let schema = Scenario::LedgerRules.schema_path(&corpora_dir());
    if schema.is_file() && corpus_root().join("scenarios").is_dir() {
        return true;
    }
    if std::env::var(REQUIRE_ENV).as_deref() == Ok("1") {
        panic!("{test}: {REQUIRE_ENV}=1 but the ledger-rules corpus is not fetched; run scripts/node-diversity/fetch-corpora.sh");
    }
    eprintln!("SKIPPED {test}: ledger-rules corpus not fetched (just ndc-fetch)");
    false
}

fn entries() -> Vec<Entry> {
    contract::load(&contract::expected_results_path()).expect("expected-results.toml parses")
}

// ── the gate ───────────────────────────────────────────────────────────────────────────────

#[test]
fn ledger_rules_gate() {
    if !have_corpus("ledger_rules_gate") {
        return;
    }
    let (fixtures, runs) = run_all().expect("every fixture must be preparable");
    let entries = entries();
    let gate = contract::check(&fixtures, &runs, &entries);
    eprintln!(
        "ledger-rules: {}/{} fixtures match; {} tracked divergences (expected-results.toml: {} entries)",
        gate.matched,
        gate.total,
        gate.tracked,
        entries.len()
    );

    // The raised-set snapshot: over-rejection and changed wire shapes show as a diff. A diff and
    // the contract's problems are reported together, so that neither hides the other.
    let mut failures = Vec::new();
    let current = contract::snapshot(&runs);
    if std::env::var(UPDATE_ENV).as_deref() == Ok("1") {
        std::fs::write(contract::snapshot_path(), contract::snapshot_text(&runs))
            .expect("write snapshot");
        eprintln!(
            "{UPDATE_ENV}=1: wrote {}",
            contract::snapshot_path().display()
        );
    } else {
        let committed = std::fs::read_to_string(contract::snapshot_path())
            .expect("raised-snapshot.json is committed");
        let diff = contract::snapshot_diff(&committed, &current);
        if !diff.is_empty() {
            failures.push(format!(
                "the raised-failure snapshot changed (review, then rerun with {UPDATE_ENV}=1):\n{}",
                diff.join("\n")
            ));
        }
    }
    if !gate.ok() {
        failures.push(format!(
            "ledger-rules gate failed ({} problems):\n{}",
            gate.problems.len(),
            gate.problems.join("\n")
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));

    // The score itself. A fix that removes an entry raises the first number.
    assert_eq!((gate.matched, gate.total), (364, 368));
    assert_eq!(gate.matched + gate.tracked, gate.total);
}

/// A copy of the live gate inputs the red-proofs below mutate.
fn live() -> (Vec<Fixture>, Vec<Run>, Vec<Entry>) {
    let (f, r) = run_all().expect("run");
    (f, r, entries())
}

#[test]
fn gate_fails_on_a_removed_entry() {
    if !have_corpus("gate_fails_on_a_removed_entry") {
        return;
    }
    let (f, r, mut e) = live();
    assert!(!e.is_empty(), "the contract is empty: nothing to remove");
    let removed = e.remove(0);
    let gate = contract::check(&f, &r, &e);
    assert!(
        gate.problems
            .iter()
            .any(|p| p.starts_with(&removed.id) && p.contains("a new divergence has no entry")),
        "removing {} did not fail the gate: {:?}",
        removed.id,
        gate.problems
    );
}

#[test]
fn gate_fails_on_a_stale_entry() {
    if !have_corpus("gate_fails_on_a_stale_entry") {
        return;
    }
    let (f, r, mut e) = live();
    let matching = r.iter().find(|x| x.matched()).expect("a matching fixture");
    e.push(Entry {
        id: matching.id.clone(),
        expected: matching.expected.gate_name(),
        observed: "something".into(),
        class: "stale".into(),
        issue: 1,
    });
    let gate = contract::check(&f, &r, &e);
    assert!(
        gate.problems
            .iter()
            .any(|p| p.starts_with(&matching.id) && p.contains("now matches")),
        "{:?}",
        gate.problems
    );
}

#[test]
fn gate_fails_on_a_changed_observed_result() {
    if !have_corpus("gate_fails_on_a_changed_observed_result") {
        return;
    }
    let (f, r, mut e) = live();
    let first = e.first_mut().expect("an entry");
    let id = first.id.clone();
    first.observed = format!("{}-but-different", first.observed);
    let gate = contract::check(&f, &r, &e);
    assert!(
        gate.problems
            .iter()
            .any(|p| p.starts_with(&id) && p.contains("dugite now gives")),
        "{:?}",
        gate.problems
    );
}

#[test]
fn gate_fails_on_an_unknown_id_and_a_missing_issue() {
    if !have_corpus("gate_fails_on_an_unknown_id_and_a_missing_issue") {
        return;
    }
    let (f, r, mut e) = live();
    e.push(Entry {
        id: "99999".into(),
        expected: "pass".into(),
        observed: "x".into(),
        class: "c".into(),
        issue: 7,
    });
    e[0].issue = 0;
    let gate = contract::check(&f, &r, &e);
    assert!(gate
        .problems
        .iter()
        .any(|p| p.contains("99999: not a fixture id")));
    assert!(gate.problems.iter().any(|p| p.contains("no issue number")));
}

// ── names come from bytes ──────────────────────────────────────────────────────────────────

/// The upstream golden: a real `ApplyTxErr` for the Conway era, produced by ouroboros-consensus'
/// golden test.  `[[6, [ConwayCertsFailure (CertFailure (DelegFailure (DelegateeStakePoolNotRegisteredDELEG kh)))]]]`.
#[test]
fn the_tag_table_decodes_the_haskell_golden() {
    let bytes = std::fs::read(contract::data_dir().join("goldens/ApplyTxErr_Conway"))
        .expect("golden is committed");
    let Wire::Failures(failures) = decode_apply_tx_err(&bytes) else {
        panic!("the Haskell golden did not decode");
    };
    assert_eq!(failures.len(), 1);
    let f = &failures[0];
    assert_eq!(
        f.path,
        [
            "ConwayCertsFailure",
            "CertFailure",
            "DelegFailure",
            "DelegateeStakePoolNotRegisteredDELEG"
        ]
    );
    assert_eq!(f.tags, [2, 1, 1, 6]);
    assert!(!f.unknown);
}

/// Swap the names of two constructors of the same rule and arity.  A table with a wrong entry
/// must turn a fixture that depends on it red.
#[test]
fn a_wrong_tag_table_entry_turns_a_fixture_red() {
    if !have_corpus("a_wrong_tag_table_entry_turns_a_fixture_red") {
        return;
    }
    let (fixtures, runs, _) = live();
    let vocab = vocabulary().unwrap();
    // A fixture that matches today, expects ValueNotConservedUTxO, and reaches it through the table.
    let target = runs
        .iter()
        .find(|r| r.matched() && r.expected.result_name() == "ValueNotConservedUTxO")
        .expect("a matching ValueNotConservedUTxO fixture");
    let fixture = fixtures.iter().find(|f| f.id == target.id).unwrap();

    let mut rules: Vec<Rule> = RULES.to_vec();
    let utxo = rules
        .iter_mut()
        .find(|r| r.name == "ConwayUtxoPredFailure")
        .unwrap();
    let mut variants: Vec<Variant> = utxo.variants.to_vec();
    let a = variants
        .iter()
        .position(|v| v.name == "ValueNotConservedUTxO")
        .unwrap();
    let b = variants
        .iter()
        .position(|v| v.name == "FeeTooSmallUTxO")
        .unwrap();
    assert_eq!(arity("ValueNotConservedUTxO"), arity("FeeTooSmallUTxO"));
    let (name_a, name_b) = (variants[a].name, variants[b].name);
    variants[a].name = name_b;
    variants[b].name = name_a;
    utxo.variants = Box::leak(variants.into_boxed_slice());
    let wrong: &'static [Rule] = Box::leak(rules.into_boxed_slice());

    let mutated = with_rules_override(wrong, || run_fixture(fixture, &vocab, None).unwrap());
    assert!(
        !mutated.matched(),
        "a table that swaps ValueNotConservedUTxO and FeeTooSmallUTxO still matched {}: {:?}",
        target.id,
        mutated.raised_lines()
    );
    // And the untouched table still matches.
    assert!(run_fixture(fixture, &vocab, None).unwrap().matched());
}

fn arity(constructor: &str) -> Option<usize> {
    ARITY
        .iter()
        .chain(PAYLOAD_ARITY.iter())
        .find(|(n, _)| *n == constructor)
        .map(|(_, a)| *a)
}

/// A run whose rejection is dugite's generic `ConwayMempoolFailure`, built from the bytes the
/// encoder emits for an error it has no typed arm for.  The red-proofs below must not name a
/// fixture that falls back: every divergence fixed makes one fewer fall back, so a fixture named
/// here would turn these proofs vacuous (or red) the day it is fixed.
fn generic_fallback_run(base: &Run, ledger_variant: &str) -> Run {
    use dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err;
    use dugite_network::TxValidationError;
    let bytes = encode_apply_tx_err(&TxValidationError::Other("unmapped".into()), 6);
    let Wire::Failures(failures) = decode_apply_tx_err(&bytes) else {
        panic!("not an ApplyTxErr");
    };
    assert!(failures.iter().all(|f| f.is_generic_fallback()));
    let mut r = base.clone();
    r.wire_hex = Some(hex::encode(&bytes));
    r.ledger_errors = vec![ledger_variant.to_string()];
    r.verdict = Verdict::Rejected(vec![Named {
        path: "ConwayMempoolFailure".into(),
        tags: vec![7],
        haskell: "ConwayMempoolFailure".into(),
        ndc: vec![],
        generic: true,
        detail: Some("text: \"transaction validation failed\"".into()),
    }]);
    r
}

/// The generic `ConwayMempoolFailure` bytes name nothing, even when the failure they stood in for
/// is exactly what the fixture expects.
#[test]
fn generic_fallback_bytes_are_never_a_match() {
    if !have_corpus("generic_fallback_bytes_are_never_a_match") {
        return;
    }
    let (_, runs, _) = live();
    // Any fixture's expectation, answered with the generic fallback.
    let base = runs.iter().find(|r| r.id == "00076").unwrap();
    let r = &generic_fallback_run(base, "SomeUnmappedFailure");
    let bytes = hex::decode(r.wire_hex.as_ref().expect("wire bytes recorded")).unwrap();
    let Wire::Failures(failures) = decode_apply_tx_err(&bytes) else {
        panic!("not an ApplyTxErr");
    };
    assert!(failures.iter().all(|f| f.is_generic_fallback()));
    assert!(!r.matched());
    assert!(r.observed().starts_with("unmapped:ConwayMempoolFailure"));

    // Synthetic: the same bytes against an expectation of BadInputsUTxO (the name another
    // implementation maps the fallback text to) must not match either.
    let mut forged = r.clone();
    forged.expected =
        dugite_conformance::node_diversity::ledger_rules::fixture::Expected::Predicate {
            name: "BadInputsUTxO".into(),
            description: None,
        };
    assert!(!forged.matched());
    // The report still carries a schema-valid name that is not the expectation.
    assert_ne!(forged.report_result(), "BadInputsUTxO");
    // A rejected run with only a generic failure never has a scenario name.
    let named = Named {
        path: "ConwayMempoolFailure".into(),
        tags: vec![7],
        haskell: "ConwayMempoolFailure".into(),
        ndc: vec![],
        generic: true,
        detail: None,
    };
    forged.verdict = Verdict::Rejected(vec![named]);
    assert!(!forged.matched());
}

// ── the context is the ledger's ────────────────────────────────────────────────────────────

/// Every run that reached validation had a context whose `None` fields are exactly the documented
/// ones: the Shelley-Babbage-only MIR fields, and `drep_deposits`, which the node's own
/// `mempool_validation_context()` leaves unset.  No other field is ever `None`.
#[test]
fn context_none_set_is_the_documented_one() {
    if !have_corpus("context_none_set_is_the_documented_one") {
        return;
    }
    let (_, runs, _) = live();
    let expected: BTreeSet<&str> = CONTEXT_NONE_EXPECTED.iter().map(|(n, _)| *n).collect();
    // SCORED results only: a fixture refused at decode builds no context in the scored run, and
    // the diagnostic shadow run is not a result the gate or the report counts.
    let mut checked = 0;
    for r in runs
        .iter()
        .filter(|r| !matches!(r.verdict, Verdict::DecodingFailure(_)))
    {
        let got: BTreeSet<&str> = r.context_none.iter().copied().collect();
        assert_eq!(
            got, expected,
            "fixture {}: the context's `None` fields are not the documented set",
            r.id
        );
        checked += 1;
    }
    // Not vacuous: every fixture that reached validation is checked (366 at the pinned corpus;
    // the two that expect a decoding failure are refused at decode).
    assert!(
        checked >= 250,
        "only {checked} scored fixtures had a context to check"
    );
}

/// Dropping an `initial_state` section must turn at least one SCORED fixture red (one that matches
/// today and does not once the section is gone), or the section is one no scored fixture's result
/// depends on.  Those are listed with the reason and the list is exact: a section that starts to
/// matter must leave it.  The shadow run is a diagnostic and never counts here.
const SECTIONS_NOT_OBSERVABLE_ON_SCORED_RESULTS: &[(&str, &str)] = &[(
    "governance_activity",
    "the dormant-epoch counter only feeds a DRep's expiry when a DRep is registered, updated or \
         votes (the apply path); no phase-one rule on the admission path reads it",
)];

#[test]
fn dropping_each_initial_state_section_is_observable() {
    if !have_corpus("dropping_each_initial_state_section_is_observable") {
        return;
    }
    let (fixtures, runs, _) = live();
    let vocab = vocabulary().unwrap();
    let base: BTreeMap<&str, &Run> = runs.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut unobservable: Vec<&'static str> = Vec::new();
    for section in Section::ALL {
        let mut red = Vec::new();
        let mut changed = Vec::new();
        let mut scored = 0;
        for f in fixtures
            .iter()
            .filter(|f| f.initial_state.contains_key(section.key()))
        {
            let before = base[f.id.as_str()];
            // SCORED results only: a fixture refused at decode has no scored result to change.
            if matches!(before.verdict, Verdict::DecodingFailure(_)) {
                continue;
            }
            scored += 1;
            let after = run_fixture(f, &vocab, Some(section)).expect("run");
            if before.observed() != after.observed() {
                changed.push(f.id.clone());
                if before.matched() && !after.matched() {
                    red.push(f.id.clone());
                }
            }
        }
        eprintln!(
            "section {:>20}: {scored} scored fixtures, {} change, {} turn red {:?}",
            section.key(),
            changed.len(),
            red.len(),
            &red[..red.len().min(4)]
        );
        if red.is_empty() {
            unobservable.push(section.key());
        }
    }
    let allowed: Vec<&str> = SECTIONS_NOT_OBSERVABLE_ON_SCORED_RESULTS
        .iter()
        .map(|(s, _)| *s)
        .collect();
    assert_eq!(
        unobservable, allowed,
        "the sections no scored fixture turns red on changed; update SECTIONS_NOT_OBSERVABLE_ON_SCORED_RESULTS with the reason"
    );
}

// ── the vocabulary and the tables ──────────────────────────────────────────────────────────

#[test]
fn the_tables_are_internally_consistent() {
    let mut seen_constructors = BTreeSet::new();
    for rule in RULES.iter().chain(PAYLOAD_RULES.iter()) {
        let mut tags = BTreeSet::new();
        for v in rule.variants {
            assert!(
                tags.insert(v.tag),
                "{}: tag {} is listed twice",
                rule.name,
                v.tag
            );
            assert!(
                v.source.contains(".hs:"),
                "{}.{}: no source line",
                rule.name,
                v.name
            );
            assert!(
                arity(v.name).is_some(),
                "{}.{}: no arity",
                rule.name,
                v.name
            );
            if let Some(n) = v.nested {
                assert!(
                    RULES
                        .iter()
                        .chain(PAYLOAD_RULES.iter())
                        .any(|r| r.name == n),
                    "{}.{} wraps `{n}`, which has no rule",
                    rule.name,
                    v.name
                );
                assert!(v.nested_field >= 1);
            } else {
                assert_eq!(v.nested_field, 0, "{}.{}", rule.name, v.name);
            }
            seen_constructors.insert(v.name);
        }
    }
    // An arity row for a constructor that does not exist is a typo.
    for (n, _) in ARITY.iter().chain(PAYLOAD_ARITY.iter()) {
        assert!(
            seen_constructors.contains(n),
            "arity row for unknown constructor {n}"
        );
    }
}

#[test]
fn every_fixture_result_name_is_reachable_and_in_the_vocabulary() {
    if !have_corpus("every_fixture_result_name_is_reachable_and_in_the_vocabulary") {
        return;
    }
    let vocab = vocabulary().unwrap();
    assert_eq!(
        vocab.len(),
        81,
        "the scenario's result vocabulary is 81 names"
    );
    let constructors: BTreeSet<&str> = RULES
        .iter()
        .chain(PAYLOAD_RULES.iter())
        .flat_map(|r| r.variants.iter().map(|v| v.name))
        .collect();
    // Every row of the name table points at a name the scenario has, from a constructor that exists.
    for (haskell, ndc, evidence) in HASKELL_TO_NDC {
        assert!(
            vocab.contains(ndc),
            "{haskell} -> {ndc}: not in the vocabulary"
        );
        assert!(
            constructors.contains(haskell),
            "{haskell} is not a constructor in the tag table"
        );
        assert!(!evidence.is_empty());
    }
    for (name, why) in NDC_NAMES_WITHOUT_CONSTRUCTOR {
        assert!(vocab.contains(name), "{name}: not in the vocabulary");
        assert!(!why.is_empty());
    }
    // Every name some fixture expects is reachable: identical to a constructor, a table row, or
    // one of the documented constructor-less names.
    let fixtures = load_all(&corpus_root()).unwrap();
    let reachable = |name: &str| {
        constructors.contains(name)
            || HASKELL_TO_NDC.iter().any(|(_, n, _)| *n == name)
            || NDC_NAMES_WITHOUT_CONSTRUCTOR
                .iter()
                .any(|(n, _)| *n == name)
    };
    for f in &fixtures {
        let name = f.expected.result_name();
        assert!(
            vocab.contains(name),
            "{}: `{name}` not in the vocabulary",
            f.id
        );
        assert!(
            reachable(name),
            "{}: `{name}` is not reachable from any constructor",
            f.id
        );
    }
    // The placeholders used for names the report cannot carry are in the vocabulary.
    for p in dugite_conformance::node_diversity::ledger_rules::run::UNREPRESENTABLE_PLACEHOLDERS {
        assert!(vocab.contains(p));
    }
}

/// cardano-node's own report scores 368/368 under the reading of the fixtures this harness uses:
/// a check the oracle fails is a wrong check.
#[test]
fn the_oracle_report_scores_every_fixture() {
    if !have_corpus("the_oracle_report_scores_every_fixture") {
        return;
    }
    let path = corpora_dir().join("ndc/scenarios/ledger-rules/preview/cardano-node.json.zst");
    let compressed = std::fs::read(&path).expect("the oracle report is in the NDC checkout");
    let json = zstd::decode_all(compressed.as_slice()).expect("zstd");
    let report: serde_json::Value = serde_json::from_slice(&json).unwrap();
    let pins = Pins::load_default().unwrap();
    assert_eq!(
        report["dataset_commit"].as_str().unwrap(),
        pins.ledger_rules_dataset_commit(),
        "the oracle report is for a different corpus than the pinned one"
    );
    let results: BTreeMap<String, String> = report["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["id"].as_str().unwrap().to_string(),
                c["result"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let fixtures = load_all(&corpus_root()).unwrap();
    let mut scored = 0;
    for f in &fixtures {
        // The report carries the name only, so the comparison is on the name.
        assert_eq!(
            results.get(&f.id).map(String::as_str),
            Some(f.expected.result_name()),
            "fixture {}: the oracle and this harness read the expectation differently",
            f.id
        );
        scored += 1;
    }
    assert_eq!(scored, 368);
}

/// The oracle report above is read with the `zstd` crate, and the corpus is not always present, so
/// this pins the reader on its own: frames written by zstd 1.5.7 (the library the `zstd` 0.13 line
/// bundled; made with the `zstd` 1.5.7 CLI, with its default content checksum) still decode to the
/// same bytes after the bump to the `zstd` 0.14 line, which bundles zstd 1.6.0.
#[test]
fn zstd_frames_written_by_zstd_1_5_7_still_decode() {
    // `json.dumps(..., sort_keys=True)` of a report-shaped document, compressed at levels 3 and 19.
    const LEVEL_3: &str = concat!(
        "28b52ffd64dd05dd0500a247191b70c73adee3c385693e0a7c0a4a40f5b1724bb64c961208ff7f28018fe0b9c674a952",
        "d5ab35e9738d7d5d5dfffbe9cf35e66565f56d273fd7d852fa5d6830229e4c222424874518c011d309a02277890c2c20",
        "c6262232252ab2898ab218830659d8c0239d2f20d0531a03b4800ec440adb22ddbb22ddbb255b6a5800ec440adb22ddb",
        "b22ddbb255b6a5800ec440adb22ddbb22ddbb255b6a528d0a584211f880109e8400c246aeaf26d3bb927afa29d1909d9",
        "44c02a33138e56f72d",
    );
    const LEVEL_19: &str = concat!(
        "28b52ffd64dd05150500f286171880ab035a18c777cbbb426c9011acdd2575669e260b9aa304d1009f6bcd56f3aa86cf",
        "35b69a9957317cae2ddbd5bc6ae1738dade67f6736019122d30fe479d904518da99090a2fe321b5764f19a00559aa23a",
        "3349968270e4bbe38642012da811c0b2b0a5f56e602f69c6112404084142a01046102111fe697ec49098e2f9866286fc",
        "f62327d2ef8420f68e1471012d040f6a23acf70480f69a626b6ea0028e56f72d",
    );
    let scenarios: Vec<String> = (0..40)
        .map(|i| {
            let result = if i % 7 == 0 { "fail" } else { "pass" };
            format!("{{\"id\": \"scenario-{i:03}\", \"result\": \"{result}\"}}")
        })
        .collect();
    let expected = format!(
        "{{\"dataset_commit\": \"{}\", \"scenarios\": [{}]}}",
        "0".repeat(40),
        scenarios.join(", ")
    );
    assert_eq!(expected.len(), 1757);
    for (level, hex_frame) in [(3, LEVEL_3), (19, LEVEL_19)] {
        let frame = hex::decode(hex_frame).unwrap();
        let decoded = zstd::decode_all(frame.as_slice())
            .unwrap_or_else(|e| panic!("level {level} frame: {e}"));
        assert_eq!(decoded, expected.as_bytes(), "level {level} frame");
    }
    // And this library's own frames round-trip at the levels used above.
    for level in [3, 19] {
        let frame = zstd::encode_all(expected.as_bytes(), level).unwrap();
        assert_eq!(
            zstd::decode_all(frame.as_slice()).unwrap(),
            expected.as_bytes()
        );
    }
}

// ── the report ─────────────────────────────────────────────────────────────────────────────

#[test]
fn the_report_is_complete_and_schema_valid() {
    if !have_corpus("the_report_is_complete_and_schema_valid") {
        return;
    }
    let pins = Pins::load_default().unwrap();
    let run = RunInfo::detect().expect("commit");
    let (status, note, report) = generate(&pins, &run).expect("generate");
    assert_eq!(status.as_str(), "ok");
    assert!(note.contains("/368"), "{note}");
    validate_report(&corpora_dir(), Scenario::LedgerRules, &report).unwrap();
    let cases = report["scenarios"].as_array().unwrap();
    assert_eq!(cases.len(), 368);
    let vocab: Vocabulary = vocabulary().unwrap();
    for c in cases {
        assert!(vocab.contains(c["result"].as_str().unwrap()));
    }
}

/// 00362 and 00363 expect a decoding failure.  They must fail for the reason the fixture names
/// (the decoder's own reason about the reference script), never because an output map is
/// indefinite (#1138, fixed): with the outer output maps made definite they fail the same way.
#[test]
fn decoding_failure_fixtures_fail_for_their_own_reason() {
    if !have_corpus("decoding_failure_fixtures_fail_for_their_own_reason") {
        return;
    }
    let (_, runs, _) = live();
    for (id, needle) in PINNED_DECODING_REASONS {
        let r = runs.iter().find(|r| r.id == *id).unwrap();
        assert!(r.matched(), "{id}");
        let why = r
            .shadow_decode_error
            .as_deref()
            .unwrap_or_else(|| panic!("{id}: decodes once its outputs are made definite"));
        eprintln!("{id}: {why}");
        assert!(
            !why.contains("indefinite map"),
            "{id} still fails only because of #1138: {why}"
        );
        assert!(why.contains(needle), "{id}: unexpected reason: {why}");
    }
}

const PINNED_DECODING_REASONS: &[(&str, &str)] = &[
    ("00362", "script_ref: unknown script type 99"),
    ("00363", "script_ref: expected array(2), got array(3)"),
];

/// Two different failures that both fall back to `ConwayMempoolFailure` must not read as the same
/// result: the fallback's text and the ledger failures behind it are part of the observed result
/// and of the snapshot.
#[test]
fn a_different_generic_failure_changes_observed_and_snapshot() {
    if !have_corpus("a_different_generic_failure_changes_observed_and_snapshot") {
        return;
    }
    let (_, runs, _) = live();
    let base = runs.iter().find(|r| r.id == "00076").unwrap();
    let a = &generic_fallback_run(base, "InvalidWitnessSignature");
    assert!(a
        .observed()
        .contains("text: \"transaction validation failed\""));
    assert!(a.observed().contains("ledger: InvalidWitnessSignature"));
    let mut b = a.clone();
    b.ledger_errors = vec!["MissingRequiredSigner(\"x\")".into()];
    assert_ne!(a.observed(), b.observed());
    assert_ne!(a.raised_lines(), b.raised_lines());
    // Every generic-fallback entry of the contract records the text and the ledger failure.
    for e in entries()
        .iter()
        .filter(|e| e.observed.contains("generic fallback"))
    {
        assert!(
            e.observed.contains("text: ") && e.observed.contains("ledger: "),
            "{}",
            e.id
        );
    }
}

/// Fixture 00302 mints/spends token quantities whose PRODUCED sum is `2^65 - 2`, above `u64::MAX`.
/// Haskell's `ValueNotConservedUTxO` carries the true `Integer` sum: a CBOR tag-2 bignum
/// (`c2 49 01ff..fe`), not a clamp to `u64::MAX`. The gate scores names only, so it scored the
/// clamped bytes as a match; this pins the payload byte for byte:
/// `[1,[0,[6, consumed = 5_000_000, produced = [5_000_000, {policy: {"toko"..: bignum}}]]]]`.
#[test]
fn value_not_conserved_of_00302_carries_the_unclamped_bignum_sum() {
    if !have_corpus("value_not_conserved_of_00302_carries_the_unclamped_bignum_sum") {
        return;
    }
    let (_, runs, _) = live();
    let r = runs.iter().find(|r| r.id == "00302").unwrap();
    assert_eq!(
        r.wire_hex.as_deref(),
        Some(
            "818206818201820083061a004c4b40821a004c4b40a1581ccde2f65b42f8e81cea3baea55a39485a0b29607e34da517ab9bb4464a143746f6bc24901fffffffffffffffe"
        )
    );
}
