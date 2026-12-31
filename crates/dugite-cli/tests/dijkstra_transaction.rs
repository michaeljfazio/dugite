//! `dijkstra transaction` without a node, against cardano-cli 12.0.0.0:
//! `fixtures/dijkstra_transaction/cardano-cli-12.json`. `balance.rs` has `build`.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The recording, with its files in a new folder.
fn recorded() -> (tempfile::TempDir, Value) {
    let text = include_str!("fixtures/dijkstra_transaction/cardano-cli-12.json");
    let recorded: Value = serde_json::from_str(text).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), content.to_string()).unwrap();
    }
    (dir, recorded)
}

/// What the command printed, or its error.
fn run(dir: &Path, era: &[&str], args: &[&str]) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(era)
        .arg("transaction")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    match output.status.success() {
        true => Ok(String::from_utf8(output.stdout).unwrap()),
        false => Err(String::from_utf8(output.stderr).unwrap()),
    }
}

fn args(case: &Value) -> Vec<&str> {
    let args = case["args"].as_array().unwrap().iter();
    args.map(|arg| arg.as_str().unwrap()).collect()
}

fn read(dir: &Path, name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap()
}

#[test]
fn every_transaction_is_that_of_cardano_cli() {
    let (dir, recorded) = recorded();
    let dir = dir.path();
    let cases = recorded["cases"].as_array().unwrap().iter();
    let cases: Vec<_> = cases
        .filter(|case| case["args"][0] == "build-raw")
        .collect();
    assert_eq!(cases.len(), 22);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let line = [&args(case)[..], &["--out-file", "out"]].concat();
        let built = run(dir, &["dijkstra"], &line);
        if !case["file"].is_null() {
            built.unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(read(dir, "out"), case["file"], "{name}");
            std::fs::remove_file(dir.join("out")).unwrap();
            continue;
        }
        let reason = match name {
            "raw_dup" | "raw_dd2" | "raw_intdup" => "is given twice",
            "raw_intbad" => "must be less than the upper bound",
            "raw_flag" => "has no --script-valid",
            "raw_flag2" => "has no --script-invalid",
            other => panic!("no reason for {other}"),
        };
        let error = built.unwrap_err();
        assert!(error.contains(reason), "{name}: {error}");
        assert!(!dir.join("out").exists(), "{name}");
    }
}

/// Without `dijkstra` in front too: the era of a transaction that exists is in its file.
#[test]
fn it_is_signed_and_costs_as_in_cardano_cli() {
    let (dir, recorded) = recorded();
    let dir = dir.path();
    for step in recorded["steps"].as_array().unwrap() {
        let cases = recorded["cases"].as_array().unwrap();
        let case = cases.iter().find(|case| case["name"] == step["case"]);
        std::fs::write(dir.join("body"), case.unwrap()["file"].to_string()).unwrap();
        for era in [&["dijkstra"][..], &[]] {
            let write = |line: &str, out: &str| {
                let line = [
                    &line.split(' ').collect::<Vec<_>>()[..],
                    &["--out-file", out],
                ];
                run(dir, era, &line.concat()).unwrap();
                read(dir, out)
            };
            let sign = "sign --tx-body-file body --signing-key-file key";
            assert_eq!(write(sign, "signed"), step["sign"]);
            let witness = "witness --tx-body-file body --signing-key-file key";
            assert_eq!(write(witness, "witness"), step["witness"]);
            let assemble = "assemble --tx-body-file body --witness-file witness";
            assert_eq!(write(assemble, "assembled"), step["assemble"]);
            let id = run(dir, era, &["txid", "--tx-file", "signed", "--output-text"]).unwrap();
            assert_eq!(id.trim(), step["txid"]);
            let fee = "calculate-min-fee --tx-body-file body --protocol-params-file pp.json \
                       --witness-count 2 --reference-script-size 60000 --output-text";
            let fee = run(dir, era, &fee.split_whitespace().collect::<Vec<_>>()).unwrap();
            assert_eq!(fee.trim(), step["fee"]);
        }
    }
}

#[test]
fn a_conway_transaction_has_none_of_it() {
    let (dir, recorded) = recorded();
    let cases = recorded["cases"].as_array().unwrap();
    for (name, option) in [
        ("raw_sub", "--signed-sub-tx-file"),
        ("raw_dd", "--direct-deposit"),
        ("raw_int2", "--account-balance-interval"),
    ] {
        let case = cases.iter().find(|case| case["name"] == name).unwrap();
        let line = [&args(case)[..], &["--out-file", "out"]].concat();
        let error = run(dir.path(), &[], &line).unwrap_err();
        assert!(error.contains(&format!("has no {option}")), "{error}");
    }
}
