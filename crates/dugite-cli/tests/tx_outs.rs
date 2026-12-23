//! Which output gets which datum and script, against the outputs that cardano-cli 11.7.0.0 wrote
//! for the same command line: `fixtures/tx_outs/cardano-cli-11.7.json`. `outputs` is `null` where
//! it refused the command line.

mod build_raw;

use build_raw::{build_raw, outputs};
use serde_json::Value;
use std::path::Path;

/// cardano-cli lets a datum or script that no output is waiting for begin the group of the next
/// `--tx-out`. dugite-cli refuses it: it may as well have been meant for the output before it.
const REFUSED_BY_US: [&str; 5] = [
    "d before all",
    "r before all",
    "d before 1, r after",
    "two d, then out",
    "three", // two datums after the second of three outputs
];

fn recorded(dir: &Path) -> Vec<Value> {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/tx_outs/cardano-cli-11.7.json")).unwrap();
    for (name, content) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.join(name), content.to_string()).unwrap();
    }
    recorded["cases"].as_array().unwrap().clone()
}

#[test]
fn datums_and_scripts_are_where_cardano_cli_puts_them() {
    let dir = tempfile::tempdir().unwrap();
    let cases = recorded(dir.path());
    assert_eq!(cases.len(), 24);
    let mut refused_by_us = 0;
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        let mut args: Vec<&str> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        if !args.contains(&"--fee") {
            args.extend(["--fee", "5"]);
        }
        let ours = build_raw(dir.path(), &args).map(|cbor| outputs(&cbor));
        if REFUSED_BY_US.contains(&name) {
            assert!(case["outputs"].is_string(), "{name}");
            assert!(ours.is_err(), "{name}: {ours:?}");
            refused_by_us += 1;
        } else {
            assert_eq!(ours.as_deref().ok(), case["outputs"].as_str(), "{name}");
        }
    }
    assert_eq!(refused_by_us, REFUSED_BY_US.len());
}
