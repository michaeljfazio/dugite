//! `debug transaction view` against cardano-cli 12.0.0.0:
//! `fixtures/tx_view/cardano-cli-12.json` has a transaction for each part that one can have, in
//! Conway and in Dijkstra.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

fn view(dir: &Path, option: &str, format: &str) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(["debug", "transaction", "view", format, option, "tx"])
        .current_dir(dir)
        .output()
        .unwrap();
    match output.status.success() {
        true => Ok(String::from_utf8(output.stdout).unwrap()),
        false => Err(String::from_utf8(output.stderr).unwrap()),
    }
}

#[test]
fn every_part_of_a_transaction_is_shown_as_in_cardano_cli() {
    let text = include_str!("fixtures/tx_view/cardano-cli-12.json");
    let recorded: Value = serde_json::from_str(text).unwrap();
    let cases = recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 60);
    let mut wrong = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = serde_json::json!({
            "type": case["type"], "description": "", "cborHex": case["cborHex"],
        });
        std::fs::write(dir.path().join("tx"), file.to_string()).unwrap();
        for (format, expected) in [("--output-json", "json"), ("--output-yaml", "yaml")] {
            let expected = case[expected].as_str().unwrap();
            match view(dir.path(), "--tx-file", format) {
                Ok(shown) if shown == expected => {}
                Ok(shown) => {
                    let mut lines = shown.lines().zip(expected.lines());
                    let line = lines.find(|(ours, theirs)| ours != theirs);
                    wrong.push(format!("{name} {format}: {line:?}"));
                }
                Err(error) => wrong.push(format!("{name} {format}: {error}")),
            }
        }
        // A `--tx-body-file` is shown without its signatures.
        let mut unsigned: Value = serde_json::from_str(case["json"].as_str().unwrap()).unwrap();
        unsigned.as_object_mut().unwrap().remove("witnesses");
        match view(dir.path(), "--tx-body-file", "--output-json") {
            Ok(shown) if serde_json::from_str::<Value>(&shown).unwrap() == unsigned => {}
            other => wrong.push(format!("{name} unsigned: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
