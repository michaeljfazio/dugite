//! `governance action create-protocol-parameters-update` against the actions that cardano-cli
//! 11.7.0.0 wrote for the same changes: `fixtures/param_update/cardano-cli-11.7.json` has one for
//! each of its options, and one with all of them.

use serde_json::Value;
use std::process::Command;

#[test]
fn an_update_changes_the_parameters_that_cardano_cli_changes() {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/param_update/cardano-cli-11.7.json")).unwrap();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let cases = recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 34);
    let mut wrong = Vec::new();
    for case in cases {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("changes"), text(&case["changes"])).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(["governance", "action", "create-protocol-parameters-update"])
            .args(["--anchor-url", "http://a", "--anchor-data-hash"])
            .args(["ab".repeat(32), "--deposit".into()])
            .args([recorded["deposit"].to_string(), "--return-addr".into()])
            .args([text(&recorded["returnAddress"])])
            .args(["--protocol-parameters-update", "changes"])
            .args(["--out-file", "out"])
            .args(case["more"].as_str().unwrap_or("").split_whitespace())
            .current_dir(dir.path())
            .output()
            .unwrap();
        let written = match std::fs::read_to_string(dir.path().join("out")) {
            Ok(file) => text(&serde_json::from_str::<Value>(&file).unwrap()["cborHex"]),
            Err(_) => String::from_utf8(output.stderr).unwrap(),
        };
        if written != text(&case["cborHex"]) {
            wrong.push(format!(
                "{}\n  wrote {written}\n  not   {}",
                text(&case["options"]),
                text(&case["cborHex"])
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} are wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
