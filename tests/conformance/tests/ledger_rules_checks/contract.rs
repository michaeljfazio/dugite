//! The expected-results contract for the replayed ImpSpec rules, tested on its
//! own: no corpus needed.
//!
//! The gate must fail on each of the things the contract names — an unknown id,
//! an entry that now matches, a changed observed result — and pass when nothing
//! has changed. The committed file must parse (every divergence linking an issue),
//! be bound to the manifest's corpus tag, and contain no harness-error entry.

use dugite_conformance::upstream::ledger_rules_replay::expected::{
    decode_reject_check, entry_for, gate, import_refused_observed, issue_for, manifest_tag,
    pinned_counts, DecodeRejectVector, Entry, Expected, Gate, DECODE_REJECT_VECTORS,
    IMPORT_REFUSED_CONSTITUTION, ISSUE_TITLES,
};
use dugite_conformance::upstream::ledger_rules_replay::replay::{
    decode_reject_observed, HaskellRule, Verdict,
};

fn exp(entries: &[(&str, &str, &str)]) -> Expected {
    Expected {
        corpus_tag: "t".into(),
        issue_titles: [(1, "t1"), (7, "t7")]
            .into_iter()
            .map(|(n, t)| (n, t.to_string()))
            .collect(),
        entries: entries
            .iter()
            .map(|(id, o, i)| {
                (
                    id.to_string(),
                    Entry {
                        observed: o.to_string(),
                        issue: i.to_string(),
                    },
                )
            })
            .collect(),
    }
}

#[test]
fn matching_vector_without_entry_is_ok() {
    assert_eq!(gate(&exp(&[]), "LEDGER/test_1", &Verdict::Match), Gate::Ok);
}

#[test]
fn divergence_without_entry_is_unknown() {
    let v = Verdict::Diverges("X".into());
    assert_eq!(
        gate(&exp(&[]), "LEDGER/test_1", &v),
        Gate::Unknown {
            observed: "X".into()
        }
    );
}

#[test]
fn entry_that_now_matches_must_be_removed() {
    assert_eq!(
        gate(
            &exp(&[("LEDGER/test_1", "X", "#1")]),
            "LEDGER/test_1",
            &Verdict::Match
        ),
        Gate::NowMatches {
            recorded: "X".into()
        }
    );
}

#[test]
fn changed_observed_result_is_a_failure() {
    let v = Verdict::Diverges("Y".into());
    assert_eq!(
        gate(&exp(&[("LEDGER/test_1", "X", "#1")]), "LEDGER/test_1", &v),
        Gate::Changed {
            recorded: "X".into(),
            observed: "Y".into()
        }
    );
}

#[test]
fn identical_observed_result_is_ok() {
    let v = Verdict::Diverges("X".into());
    assert_eq!(
        gate(&exp(&[("LEDGER/test_1", "X", "#1")]), "LEDGER/test_1", &v),
        Gate::Ok
    );
}

#[test]
fn an_agreed_rejection_is_pinned_like_a_divergence() {
    let e = exp(&[("LEDGER/test_1", "AGREED_REJECT validator=A", "-")]);
    assert_eq!(
        gate(
            &e,
            "LEDGER/test_1",
            &Verdict::AgreedReject("AGREED_REJECT validator=A".into())
        ),
        Gate::Ok
    );
    assert!(matches!(
        gate(
            &e,
            "LEDGER/test_1",
            &Verdict::AgreedReject("AGREED_REJECT validator=B".into())
        ),
        Gate::Changed { .. }
    ));
    assert!(matches!(
        gate(
            &exp(&[]),
            "LEDGER/test_1",
            &Verdict::AgreedReject("AGREED_REJECT validator=A".into())
        ),
        Gate::Unknown { .. }
    ));
}

#[test]
fn harness_error_is_never_recordable() {
    let v = Verdict::HarnessError("boom".into());
    assert!(matches!(
        gate(
            &exp(&[("LEDGER/test_1", "boom", "#1")]),
            "LEDGER/test_1",
            &v
        ),
        Gate::HarnessError(_)
    ));
}

#[test]
fn render_parse_round_trips_and_groups_by_class() {
    let e = exp(&[
        ("LEDGER/test_10", "A post=x #1", "#7"),
        ("LEDGER/test_2", "A post=x #2", "#7"),
        ("NEWEPOCH/test_5", "AGREED_REJECT y", "-"),
    ]);
    let text = e.render();
    assert!(text.contains("# 2 vector(s), issue #7: A post=x"), "{text}");
    let back = Expected::parse(&text).unwrap();
    assert_eq!(back.entries, e.entries);
    assert_eq!(back.corpus_tag, "t");
    assert!(text.find("test_2\t").unwrap() < text.find("test_10\t").unwrap());
}

#[test]
fn every_divergence_must_link_an_issue() {
    let h = "# issue #12: t12\n# issue #13: t13\n";
    // missing column
    assert!(Expected::parse("A/test_1\tX\n").is_err());
    // not an issue reference
    assert!(Expected::parse("A/test_1\tX\tTBD\n").is_err());
    assert!(Expected::parse("A/test_1\tX\t-\n").is_err());
    assert!(Expected::parse("A/test_1\tX\t#\n").is_err());
    assert!(Expected::parse(&format!("{h}A/test_1\tX\t#12\n")).is_ok());
    assert!(Expected::parse(&format!("{h}A/test_1\tX\t#12,#13\n")).is_ok());
    assert!(Expected::parse(&format!("{h}A/test_1\tX\t#12,\n")).is_err());
    // an issue with no pinned title cannot be checked against GitHub
    assert!(Expected::parse("A/test_1\tX\t#12\n").is_err());
    // an agreed rejection has no issue, and a divergence cannot hide as one
    assert!(Expected::parse("A/test_1\tAGREED_REJECT x\t-\n").is_ok());
    assert!(Expected::parse(&format!("{h}A/test_1\tAGREED_REJECT x\t#12\n")).is_err());
}

#[test]
fn duplicate_ids_are_rejected() {
    assert!(Expected::parse("A/test_1\tx\t#1\nA/test_1\ty\t#1\n").is_err());
}

#[test]
fn issue_assignment_follows_the_class() {
    let i = |id: &str, o: &str| issue_for(id, o).unwrap();
    assert_eq!(i("LEDGER/test_1", "AGREED_REJECT validator=X"), None);
    // every issue issue_for returns has a pinned title (checked against GitHub by
    // scripts/node-diversity/check-expected-issues.sh)
    assert!(
        ISSUE_TITLES.iter().any(|(m, _)| *m == 1197),
        "no title for #1197"
    );
    // The pulser, future-parameter and committee classes (#1132, #1133, #1134) are
    // fixed: a result in one of them fits no issue any more.
    for observed in [
        "STATE_MISMATCH post=gov:proposal/*,vstate:dormant_epochs pre=none #a",
        "STATE_MISMATCH post=vstate:dormant_epochs pre=none #a",
        "STATE_MISMATCH post=gov:future_pparams/tag pre=none #a",
        "STATE_MISMATCH post=gov:committee/present pre=none #a",
    ] {
        assert!(
            issue_for("NEWEPOCH/test_1", observed).is_err(),
            "{observed}"
        );
    }
    // #1194 (instant_stake zero entries) is fixed: its class no longer maps to an
    // issue, so a reappearing instant_stake divergence fails regeneration.
    assert!(issue_for(
        "LEDGER/test_1",
        "STATE_MISMATCH post=instant_stake:* pre=none #a"
    )
    .is_err());
    // no rule covers an accepted-by-dugite result any more
    assert!(issue_for(
        "LEDGER/test_5672",
        "ACCEPTED_BY_DUGITE_REJECTED_BY_HASKELL validator=ok applied pre=none #a"
    )
    .is_err());
    // a result that fits no issue is an error, never a placeholder
    assert!(issue_for("LEDGER/test_1", "STATE_MISMATCH post=pots:fees pre=none #a").is_err());
    // non-myopic likelihoods have no issue of their own any more (#1196 is fixed)
    assert!(issue_for(
        "NEWEPOCH/test_1",
        "STATE_MISMATCH post=non_myopic:likelihood/* pre=inputs:drep_pulsing_state #a"
    )
    .is_err());
}

#[test]
fn a_mark_delegation_issue_never_absorbs_another_class() {
    // The one class #1197 explains maps to it ...
    assert_eq!(
        issue_for(
            "NEWEPOCH/test_1",
            "STATE_MISMATCH post=snapshots:mark/deleg/* pre=none #a"
        )
        .unwrap()
        .as_deref(),
        Some("#1197")
    );
    // ... and any other class in the same result is unexplained, so it fails
    // instead of being absorbed.
    for observed in [
        "STATE_MISMATCH post=snapshots:mark/deleg/*,vstate:dormant_epochs pre=none #a",
        "STATE_MISMATCH post=gov:proposal/*,snapshots:mark/deleg/* pre=none #a",
        "STATE_MISMATCH post=snapshots:mark/deleg/* pre=inputs:nes_ru #a",
        "STATE_MISMATCH post=non_myopic:likelihood/*,snapshots:mark/deleg/* pre=none #a",
        "STATE_MISMATCH post=vstate:dormant_epochs pre=none #a",
    ] {
        let r = issue_for("NEWEPOCH/test_1", observed);
        assert!(r.is_err(), "absorbed as {r:?}: {observed}");
    }
}

#[test]
fn lists_of_failures_that_differ_get_the_issue_that_explains_all_of_it() {
    let i = |ours: &str, theirs: &str| {
        let lists = format!("REASON_DIFFERS dugite={ours} haskell={theirs} pre=none #a");
        issue_for("LEDGER/test_1", &lists).ok().flatten()
    };
    let (text, collection, both) = (Some("#2296"), Some("#2297"), Some("#2296,#2297"));
    for (ours, theirs, issue) in [
        ("text", "6.1.0", text),
        ("text", "1.0.0", text),
        ("text+text", "6.1.2", text),
        ("1.0.1+text", "6.1.0+1.0.1", text),
        ("1.0.0+text", "6.1.8+1.0.0", text),
        ("1.10", "1.10+1.0.0", collection),
        ("1.15+1.10", "1.15+1.10+1.0.0", collection),
        ("text", "1.10+1.0.0", both),
        // One of ours that Haskell does not have, in words or with a tag.
        ("1.0.1+text", "1.0.1", None),
        ("1.0.1+1.0.6", "1.0.1", None),
        ("1.0.1+1.0.1", "1.0.1", None),
        // One of Haskell's that we do not tell at all.
        ("1.0.1", "1.0.1+1.0.6", None),
        ("1.10", "1.10+1.0.6+1.0.0", None),
        // The same failures with other values.
        ("1.0.6", "1.0.6", None),
        ("1.0.0", "1.0.0", None),
    ] {
        assert_eq!(i(ours, theirs).as_deref(), issue, "{ours} / {theirs}");
    }
    for observed in [
        "REASON_ORDER dugite=1.10+1.15 haskell=1.15+1.10 pre=none #a",
        "REASON_DIFFERS dugite=text haskell=1.0.0 pre=pots:fees #a",
        "REASON_DIFFERS",
    ] {
        assert!(issue_for("LEDGER/test_1", observed).is_err(), "{observed}");
    }
}

#[test]
fn one_refusal_of_an_import_is_recorded_and_any_other_is_a_harness_error() {
    let id = "LEDGER/test_1";
    let reviewed = import_refused_observed(IMPORT_REFUSED_CONSTITUTION);
    let v = Verdict::ImportRefused(reviewed.clone());
    let recorded = exp(&[(id, &reviewed, "-")]);
    assert_eq!(gate(&recorded, id, &v), Gate::Ok);
    // One more of them than recorded, and one that is replayed again.
    assert!(matches!(gate(&exp(&[]), id, &v), Gate::Unknown { .. }));
    assert!(matches!(
        gate(&recorded, id, &Verdict::Match),
        Gate::NowMatches { .. }
    ));
    let entry = entry_for(id, &v).unwrap().unwrap();
    assert_eq!((entry.observed, entry.issue.as_str()), (reviewed, "-"));
    assert_eq!(
        Expected::parse(&recorded.render()).unwrap().entries,
        recorded.entries
    );

    for other in ["import refused: a pool has no account", "import refused: "] {
        let other = import_refused_observed(other);
        let v = Verdict::ImportRefused(other.clone());
        assert!(entry_for(id, &v).is_err());
        assert!(matches!(
            gate(&exp(&[(id, &other, "-")]), id, &v),
            Gate::HarnessError(_)
        ));
    }
}

#[test]
fn committed_file_is_bound_to_the_pinned_corpus() {
    let e = Expected::load().expect("the expected-results file must be committed and well formed");
    assert_eq!(
        e.corpus_tag,
        manifest_tag().unwrap(),
        "the expected-results file is for a different corpus than manifest.toml pins"
    );
}

// ── red proofs: a result that fits no issue never gets one ────────────────────

#[test]
fn an_unrecognised_class_fails_instead_of_getting_an_issue() {
    let unknown = "STATE_MISMATCH post=pots:fees pre=none #a";
    assert!(issue_for("LEDGER/test_1", unknown).is_err());
    // ...and so does the entry regeneration would write
    assert!(entry_for("LEDGER/test_1", &Verdict::Diverges(unknown.into())).is_err());
    // a harness error is never an entry
    assert!(entry_for("LEDGER/test_1", &Verdict::HarnessError("x".into())).is_err());
    // a plain match has none; a known class has the right one
    assert_eq!(entry_for("LEDGER/test_1", &Verdict::Match), Ok(None));
    let e = entry_for(
        "LEDGER/test_1",
        &Verdict::Diverges("STATE_MISMATCH post=snapshots:mark/deleg/* pre=none #a".into()),
    )
    .unwrap()
    .unwrap();
    assert_eq!(e.issue, "#1197");
}

#[test]
fn the_committed_titles_are_the_pinned_ones() {
    let e = Expected::load().unwrap();
    for (n, t) in ISSUE_TITLES {
        if let Some(committed) = e.issue_titles.get(n) {
            assert_eq!(committed, t, "#{n}");
        }
    }
    // every issue the entries use is titled (parse enforces it), and nothing else is
    for n in e.issue_titles.keys() {
        assert!(ISSUE_TITLES.iter().any(|(m, _)| m == n), "stray title #{n}");
    }
}

#[test]
fn a_corpus_count_is_pinned_for_the_manifest_tag() {
    let counts = pinned_counts(&manifest_tag().unwrap())
        .expect("vector counts must be pinned for the corpus manifest.toml names");
    assert!(!counts.is_empty());
    for (era, ledger, newepoch) in counts {
        assert!(*ledger > 0 && *newepoch > 0, "{era:?}");
    }
}

// ── DECODE_REJECT: the Haskell wire decoder's refusal, an explicit per-vector exception ──

const LISTED: &str = "LEDGER/test_1355";

fn listed() -> DecodeRejectVector {
    *DECODE_REJECT_VECTORS
        .iter()
        .find(|v| v.id == LISTED)
        .unwrap()
}

/// The result for a decode error text, on the listed vector's signal and rule verdict.
fn decode_obs(msg: &str) -> String {
    decode_reject_observed(msg, listed().sig_sha256, listed().rule)
}

/// The reviewed result of the listed vector.
fn reviewed_obs() -> String {
    listed().observed()
}

/// A contract file for the corpus the listed vector was reviewed on.
fn exp_on_listed_corpus(entries: &[(&str, &str, &str)]) -> Expected {
    let mut e = exp(entries);
    e.corpus_tag = listed().corpus_tag.to_string();
    e
}

#[test]
fn a_decode_rejection_is_judged_only_for_a_listed_and_recorded_vector() {
    let o = reviewed_obs();
    let v = Verdict::DecodeReject(o.clone());
    // listed and recorded: ok
    assert_eq!(
        gate(&exp_on_listed_corpus(&[(LISTED, &o, "-")]), LISTED, &v),
        Gate::Ok
    );
    // listed, not recorded: unknown (the file is the reviewed record)
    assert!(matches!(
        gate(&exp_on_listed_corpus(&[]), LISTED, &v),
        Gate::Unknown { .. }
    ));
    // not listed: a harness error, whether or not the file has an entry for it
    for e in [
        exp_on_listed_corpus(&[]),
        exp_on_listed_corpus(&[("LEDGER/test_1", &o, "-")]),
    ] {
        assert!(matches!(
            gate(&e, "LEDGER/test_1", &v),
            Gate::HarnessError(_)
        ));
    }
}

#[test]
fn a_different_decode_error_under_a_listed_id_is_a_harness_error() {
    // The id is positional: a regression can make the same vector fail to decode earlier,
    // on another field. That is not the reviewed rejection, whatever the file records.
    let other = decode_obs("CBOR decoding error: unexpected type at position 12");
    let v = Verdict::DecodeReject(other.clone());
    for e in [
        exp_on_listed_corpus(&[]),
        exp_on_listed_corpus(&[(LISTED, &other, "-")]),
        exp_on_listed_corpus(&[(LISTED, &reviewed_obs(), "-")]),
    ] {
        match gate(&e, LISTED, &v) {
            Gate::HarnessError(m) => assert!(m.contains("not the reviewed one"), "{m}"),
            g => panic!("a different decode error was not a harness error: {g:?}"),
        }
    }
    // ...and regeneration cannot record it.
    let r = entry_for(LISTED, &v);
    assert!(
        r.as_ref()
            .is_err_and(|m| m.contains("not the reviewed one")),
        "{r:?}"
    );
}

#[test]
fn another_signal_or_rule_verdict_under_a_listed_id_is_a_harness_error() {
    // The review is of exact signal bytes and of what Haskell's rule did with them. A
    // different signal under the same id (ids are positional, the ImpSpec is
    // randomised) or the other rule verdict is not the reviewed rejection.
    let v = listed();
    let other_rule = match v.rule {
        HaskellRule::Accepted => HaskellRule::Rejected,
        HaskellRule::Rejected => HaskellRule::Accepted,
    };
    let other_sig = "00".repeat(32);
    for o in [
        decode_reject_observed(v.error, v.sig_sha256, other_rule),
        decode_reject_observed(v.error, &other_sig, v.rule),
    ] {
        assert_ne!(o, v.observed());
        let verdict = Verdict::DecodeReject(o.clone());
        for e in [
            exp_on_listed_corpus(&[]),
            exp_on_listed_corpus(&[(LISTED, &o, "-")]),
            exp_on_listed_corpus(&[(LISTED, &v.observed(), "-")]),
        ] {
            match gate(&e, LISTED, &verdict) {
                Gate::HarnessError(m) => assert!(m.contains("not the reviewed one"), "{m}"),
                g => panic!("{o}: not a harness error: {g:?}"),
            }
        }
        assert!(entry_for(LISTED, &verdict).is_err());
    }
}

#[test]
fn every_listed_vector_pins_a_full_signal_digest_and_both_classes_are_distinct() {
    for v in DECODE_REJECT_VECTORS {
        assert_eq!(v.sig_sha256.len(), 64, "{}", v.id);
        assert!(
            v.sig_sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{}",
            v.id
        );
        let o = v.observed();
        match v.rule {
            HaskellRule::Accepted => assert!(o.starts_with("DECODE_REJECT_RULE_ACCEPTED "), "{o}"),
            HaskellRule::Rejected => assert!(o.starts_with("DECODE_REJECT tx-decode="), "{o}"),
        }
    }
    // a rule-accepted listing exists, and none shares an id
    assert!(DECODE_REJECT_VECTORS
        .iter()
        .any(|v| v.rule == HaskellRule::Accepted));
    let mut ids: Vec<_> = DECODE_REJECT_VECTORS.iter().map(|v| v.id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), DECODE_REJECT_VECTORS.len());
}

#[test]
fn a_listed_id_on_another_corpus_is_a_harness_error() {
    // After a corpus bump the id may name a different vector: the entry must be re-reviewed.
    let o = reviewed_obs();
    let v = Verdict::DecodeReject(o.clone());
    let mut e = exp(&[(LISTED, &o, "-")]);
    e.corpus_tag = "conformance-corpus-v29990101-000000".into();
    match gate(&e, LISTED, &v) {
        Gate::HarnessError(m) => assert!(m.contains("re-review"), "{m}"),
        g => panic!("another corpus was not a harness error: {g:?}"),
    }
    assert!(decode_reject_check(LISTED, "other", &o).is_err());
    assert!(decode_reject_check(LISTED, listed().corpus_tag, &o).is_ok());
}

#[test]
fn a_recorded_decode_rejection_that_now_decodes_fails_the_gate() {
    let o = reviewed_obs();
    let e = exp_on_listed_corpus(&[(LISTED, &o, "-")]);
    assert!(matches!(
        gate(&e, LISTED, &Verdict::Match),
        Gate::NowMatches { .. }
    ));
    for v in [
        Verdict::AgreedReject("AGREED_REJECT validator=A".into()),
        Verdict::Diverges("STATE_MISMATCH post=x pre=none #a".into()),
    ] {
        assert!(
            matches!(gate(&e, LISTED, &v), Gate::Changed { .. }),
            "{v:?}"
        );
    }
    // ...and the harness error stays one
    assert!(matches!(
        gate(&e, LISTED, &Verdict::HarnessError("boom".into())),
        Gate::HarnessError(_)
    ));
}

#[test]
fn regeneration_records_a_decode_rejection_only_for_a_listed_vector() {
    // The corpus the repository pins is the one the entries were reviewed on.
    assert_eq!(listed().corpus_tag, manifest_tag().unwrap());
    let v = Verdict::DecodeReject(reviewed_obs());
    assert!(entry_for("LEDGER/test_1", &v).is_err());
    let e = entry_for(LISTED, &v).unwrap().unwrap();
    assert_eq!(e.issue, "-");
    assert_eq!(e.observed, reviewed_obs());
    assert_eq!(issue_for(LISTED, &e.observed), Ok(None));
}

#[test]
fn a_decode_rejection_entry_has_no_issue_and_round_trips() {
    let o = decode_obs("x");
    assert!(Expected::parse(&format!("A/test_1\t{o}\t-\n")).is_ok());
    assert!(Expected::parse(&format!("# issue #1: t1\nA/test_1\t{o}\t#1\n")).is_err());
    let e = exp(&[(LISTED, &o, "-")]);
    assert_eq!(Expected::parse(&e.render()).unwrap().entries, e.entries);
}

#[test]
fn the_decode_error_text_is_one_line_and_digested() {
    let a = decode_obs("line one\n\tline #two");
    assert!(!a.contains('\n') && !a.contains('\t'), "{a}");
    // exactly one `#`: the digest separator
    assert_eq!(a.matches('#').count(), 1, "{a}");
    assert_ne!(decode_obs("a"), decode_obs("b"));
    assert_eq!(decode_obs("a"), decode_obs("a"));
    // text that differs only in a character the flattening changes still differs
    assert_ne!(decode_obs("a#b"), decode_obs("a?b"));
}

#[test]
fn the_committed_file_records_exactly_the_listed_decode_rejections() {
    let e = Expected::load().unwrap();
    for (id, ent) in &e.entries {
        if ent.observed.starts_with("DECODE_REJECT") {
            assert!(
                DECODE_REJECT_VECTORS.iter().any(|v| v.id == id),
                "{id}: a DECODE_REJECT entry for a vector that is not listed"
            );
        }
    }
    for v in DECODE_REJECT_VECTORS {
        let ent = e
            .entries
            .get(v.id)
            .unwrap_or_else(|| panic!("{}: listed but not recorded", v.id));
        // the FULL reviewed result, error text and digest, not a prefix
        assert_eq!(ent.observed, v.observed(), "{}", v.id);
        assert_eq!(ent.issue, "-", "{}", v.id);
        // the entry was reviewed on the corpus the file is bound to
        assert_eq!(v.corpus_tag, e.corpus_tag, "{}", v.id);
        // and the gate agrees
        assert!(decode_reject_check(v.id, &e.corpus_tag, &ent.observed).is_ok());
    }
}

#[test]
fn the_committed_file_is_exactly_what_the_suite_renders() {
    // A hand edit (or a stale header) would otherwise only surface at the next regeneration.
    let text = std::fs::read_to_string(
        dugite_conformance::upstream::ledger_rules_replay::expected::expected_path(),
    )
    .unwrap();
    assert_eq!(Expected::parse(&text).unwrap().render(), text);
}
