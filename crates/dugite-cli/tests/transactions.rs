//! `transaction build-raw`: whole transactions against those that cardano-cli 11.7.0.0 wrote for the
//! same command line.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The transaction, or the error.
fn build_raw(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = dir.join("tx");
    let _ = std::fs::remove_file(&out);
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(["transaction", "build-raw"])
        .args(args)
        .args(["--out-file", "tx"])
        .current_dir(dir)
        .output()
        .unwrap();
    if !output.status.success() {
        assert!(!out.exists(), "{args:?}");
        return Err(String::from_utf8(output.stderr).unwrap());
    }
    let envelope: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(envelope["type"], "Tx ConwayEra");
    Ok(envelope["cborHex"].as_str().unwrap().to_string())
}

/// Builds every case of `recorded`. All have to be byte for byte cardano-cli's, or refused by both,
/// but for the named ones. Returns how many are the same and how many both refuse.
fn compare(
    recorded: &str,
    refused_by_us: &[&str],
    taken_by_us: &[&str],
    other_index: &[(&str, &str)],
) -> (usize, usize) {
    const PARAMS: &str = include_str!("golden/tx-set-encoding/pp.json");
    let dir = tempfile::tempdir().unwrap();
    let recorded: Value = serde_json::from_str(recorded).unwrap();
    std::fs::write(dir.path().join("params"), PARAMS).unwrap();
    for (name, text) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), text.as_str().unwrap()).unwrap();
    }
    for (name, bytes) in recorded["binary_files"].as_object().unwrap() {
        let bytes = hex::decode(bytes.as_str().unwrap()).unwrap();
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let (mut same, mut refused, mut differ, mut wrong) = (0, 0, 0, Vec::new());
    for case in recorded["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let args = case["args"].as_array().unwrap().iter();
        let mut args: Vec<&str> = args.map(|arg| arg.as_str().unwrap()).collect();
        if case["without_params"].is_null() {
            args.extend(["--protocol-params-file", "params"]);
        }
        let ours = build_raw(dir.path(), &args);
        let theirs = case["tx"].as_str();
        if refused_by_us.contains(&name) {
            assert!(theirs.is_some() && ours.is_err(), "{name}: {ours:?}");
            differ += 1;
        } else if taken_by_us.contains(&name) {
            assert!(theirs.is_none() && ours.is_ok(), "{name}: {ours:?}");
            differ += 1;
        } else if let Some((_, once)) = other_index.iter().find(|(twice, _)| *twice == name) {
            let cases = recorded["cases"].as_array().unwrap();
            let once = cases.iter().find(|case| case["name"] == *once).unwrap();
            assert_ne!(once["tx"], case["tx"], "{name}");
            assert_eq!(ours.as_deref().ok(), once["tx"].as_str(), "{name}");
            differ += 1;
        } else if ours.as_deref().ok() != theirs {
            wrong.push(format!("{name}\n  ours:   {ours:?}\n  theirs: {case}"));
        } else if theirs.is_some() {
            same += 1;
        } else {
            refused += 1;
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(
        differ,
        refused_by_us.len() + taken_by_us.len() + other_index.len()
    );
    (same, refused)
}

/// What cardano-cli takes and dugite-cli refuses.
const REFUSED_BY_US: [&str; 6] = [
    // cardano-cli counts the redeemers of an account for each time it is given, and the body has
    // the account once: a node takes at most one of the two orders.
    "--withdrawal R:s1+5 --withdrawal-script-file s1 --withdrawal-redeemer-file j1 \
     --withdrawal-execution-units (11,12) --withdrawal R:s1+6 --withdrawal-script-file s1 \
     --withdrawal-redeemer-file j2 --withdrawal-execution-units (13,14)",
    "--withdrawal R:s2+5 --withdrawal-script-file s2 --withdrawal-redeemer-file j1 \
     --withdrawal-execution-units (11,12) --withdrawal R:s2+6",
    "--withdrawal R:s2+5 --withdrawal R:s2+6 --withdrawal-script-file s2 \
     --withdrawal-redeemer-file j1 --withdrawal-execution-units (11,12)",
    // numbers that the ledger has no room for
    "--withdrawal R:s2+5 --withdrawal-script-file s2 --withdrawal-redeemer-file j1 \
     --withdrawal-execution-units (11,18446744073709551616)",
    "--mint 9223372036854775808~H:n1.6161 --mint-script-file n1",
    "--mint -9223372036854775809~H:n1.6161 --mint-script-file n1",
];

/// What cardano-cli refuses and dugite-cli takes.
const TAKEN_BY_US: [&str; 5] = [
    // dugite-cli's own form of an amount
    "--mint H:n1.61+5 --mint-script-file n1",
    "--mint H:n1.61-5 --mint-script-file n1",
    // spaces around the amount
    "--withdrawal R:n1+~5~ --withdrawal-script-file n1",
    // `mem,steps` is dugite-cli's own
    "--withdrawal R:s2+5 --withdrawal-script-file s2 --withdrawal-redeemer-file j1 \
     --withdrawal-execution-units 11,12",
    // cardano-cli takes the policy before its script only for the first of several scripts
    "--mint 5~H:s2.61+1~H:s1.61 --policy-id H:s2 --mint-tx-in-reference Ib#1 \
     --mint-plutus-script-v3 --mint-reference-tx-in-redeemer-file j1 \
     --mint-reference-tx-in-execution-units (11,12) --mint-tx-in-reference Ib#2 \
     --mint-plutus-script-v2 --mint-reference-tx-in-redeemer-file j2 \
     --mint-reference-tx-in-execution-units (11,12) --policy-id H:s1",
];

/// Command lines that give an input or an account twice, each with the one that gives it once.
/// cardano-cli counts the redeemers of the later scripts as if the body had both, so no node takes
/// its transaction. Ours is the one that cardano-cli writes for the second line.
const OTHER_INDEX: [(&str, &str); 3] = [
    (
        "@@ --tx-in Ib#0 --tx-in Ib#0 --tx-in-script-file s1 --tx-in-redeemer-value 1 \
         --tx-in-datum-value 1 --tx-in-execution-units (11,12) --tx-in-collateral I0#0",
        "@@ --tx-in Ib#0 --tx-in-script-file s1 --tx-in-redeemer-value 1 --tx-in-datum-value 1 \
         --tx-in-execution-units (11,12) --tx-in-collateral I0#0",
    ),
    (
        "@@ --tx-in Ia#0 --tx-in-script-file n1 --tx-in Ia#0 --tx-in Ib#0 --tx-in-script-file s1 \
         --tx-in-redeemer-value 1 --tx-in-datum-value 1 --tx-in-execution-units (11,12) \
         --tx-in-collateral I0#0",
        "@@ --tx-in Ia#0 --tx-in-script-file n1 --tx-in Ib#0 --tx-in-script-file s1 \
         --tx-in-redeemer-value 1 --tx-in-datum-value 1 --tx-in-execution-units (11,12) \
         --tx-in-collateral I0#0",
    ),
    (
        "--withdrawal R:n1+5 --withdrawal R:n1+6 --withdrawal R:s0+7 --withdrawal-script-file s0 \
         --withdrawal-redeemer-value 1 --withdrawal-execution-units (1,2)",
        "--withdrawal R:n1+6 --withdrawal R:s0+7 --withdrawal-script-file s0 \
         --withdrawal-redeemer-value 1 --withdrawal-execution-units (1,2)",
    ),
];

#[test]
fn a_transaction_with_scripts_is_that_of_cardano_cli() {
    let recorded = include_str!("fixtures/script_witnesses/cardano-cli-11.7.json");
    let (same, refused) = compare(recorded, &REFUSED_BY_US, &TAKEN_BY_US, &OTHER_INDEX);
    assert_eq!((same, refused), (142, 57));
}

#[test]
fn a_transaction_with_rare_fields_is_that_of_cardano_cli() {
    let recorded = include_str!("fixtures/tx_fields/cardano-cli-11.7.json");
    // the ledger has no room for it, cardano-cli writes a big number that no node takes
    let refused_by_us = [
        "--tx-total-collateral 18446744073709551616",
        // no lovelace at all: cardano-cli writes 0, and no node takes that either
        "--tx-out A:k+3~H:n1.61",
    ];
    // dugite-cli's own order
    let taken_by_us = ["--tx-out A:k+1000000+H:n1.61~3"];
    let (same, refused) = compare(recorded, &refused_by_us, &taken_by_us, &[]);
    assert_eq!((same, refused), (86, 72));
}

/// cardano-cli's `build` limits the loss by itself, ours with a fee does not: it says so and writes
/// the transaction of `build-raw`, which says nothing, as in cardano-cli.
#[test]
fn build_warns_of_collateral_without_a_limit() {
    const ADDRESS: &str = "addr_test1vp2fg770ddmqxxduasjsas39l5wwvwa04nj8ud95fde7f7guscp6v";
    let dir = tempfile::tempdir().unwrap();
    let run = |command: &str, more: &[&str]| {
        let (input, collateral) = ("aa".repeat(32) + "#0", "00".repeat(32) + "#0");
        let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(["transaction", command, "--tx-in", &input, "--fee", "5"])
            .args(["--tx-out", &format!("{ADDRESS}+1000000")])
            .args(
                more.iter()
                    .map(|arg| arg.replace("COLLATERAL", &collateral)),
            )
            .args(["--out-file", "tx"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{command} {more:?}: {stderr}");
        (std::fs::read(dir.path().join("tx")).unwrap(), stderr)
    };
    let back = format!("{ADDRESS}+4700000");
    let inputs = ["--tx-in-collateral", "COLLATERAL"];
    let total = ["--tx-total-collateral", "300000"];
    let back = ["--tx-out-return-collateral", &back];
    for (more, warns) in [
        (vec![], false),
        (inputs.to_vec(), true),
        ([inputs, total].concat(), false),
        ([inputs, back].concat(), false),
        ([inputs, total, back].concat(), false),
    ] {
        let (built, warning) = run("build", &more);
        let (raw, silent) = run("build-raw", &more);
        assert_eq!(built, raw, "{more:?}");
        assert_eq!(silent, "", "{more:?}");
        match warns {
            false => assert_eq!(warning, "", "{more:?}"),
            true => {
                for option in [total[0], back[0]] {
                    assert!(warning.contains(option), "{warning}");
                }
            }
        }
    }
}
