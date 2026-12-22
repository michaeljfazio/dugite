//! Script data against what cardano-cli 11.7.0.0 made of the same input:
//! `fixtures/script_data/cardano-cli-11.7.json`. `hash` is `null` where it refused the input.

use serde_json::Value;
use std::process::{Command, Output};

fn recorded(kind: &str, count: usize) -> Vec<(String, Option<String>)> {
    let all: Value =
        serde_json::from_str(include_str!("fixtures/script_data/cardano-cli-11.7.json")).unwrap();
    let cases: Vec<_> = all[kind]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            let hash = case["hash"].as_str().map(str::to_owned);
            (case["input"].as_str().unwrap().to_owned(), hash)
        })
        .collect();
    assert_eq!(cases.len(), count);
    cases
}

fn hash_script_data(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(["transaction", "hash-script-data"])
        .args(args)
        .output()
        .unwrap()
}

fn check(input: &str, args: &[&str], expected: Option<&str>) {
    let output = hash_script_data(args);
    let printed = String::from_utf8(output.stdout).unwrap();
    let hash = output.status.success().then(|| printed.trim_end());
    assert_eq!(hash, expected, "{input}");
    if hash.is_none() {
        assert_eq!(printed, "", "{input}");
    }
}

#[test]
fn a_json_value_has_the_hash_of_cardano_cli() {
    for (input, hash) in recorded("value", 56) {
        check(&input, &["--script-data-value", &input], hash.as_deref());
    }
}

#[test]
fn files_have_the_hash_of_cardano_cli() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    for (input, hash) in recorded("file", 61) {
        std::fs::write(&path, &input).unwrap();
        let args = ["--script-data-file", path.to_str().unwrap()];
        check(&input, &args, hash.as_deref());
    }
    for (input, hash) in recorded("cbor", 54) {
        std::fs::write(&path, hex::decode(&input).unwrap()).unwrap();
        let args = ["--script-data-cbor-file", path.to_str().unwrap()];
        check(&input, &args, hash.as_deref());
    }
}

#[test]
fn the_data_is_given_in_exactly_one_way() {
    let value = ["--script-data-value", "1"];
    assert!(hash_script_data(&value).status.success());
    assert!(!hash_script_data(&[]).status.success());
    assert!(
        !hash_script_data(&[value, ["--script-data-file", "x"]].concat())
            .status
            .success()
    );
}
