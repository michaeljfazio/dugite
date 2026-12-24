//! Which output gets which datum and script, against the outputs that cardano-cli 11.7.0.0 wrote
//! for the same command line: `fixtures/tx_outs/cardano-cli-11.7.json`. `outputs` is `null` where
//! it refused the command line.

mod build_raw;

use build_raw::{build_raw, outputs};
use serde_json::Value;
use std::path::Path;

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
    let (mut same, mut refused) = (0, 0);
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
        assert_eq!(
            ours.as_deref().ok(),
            case["outputs"].as_str(),
            "{name}: {ours:?}"
        );
        match ours {
            Ok(_) => same += 1,
            Err(_) => refused += 1,
        }
    }
    assert_eq!((same, refused), (19, 5));
}
