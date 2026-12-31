//! The files of governance actions and votes, and what `governance action view` and `governance
//! vote view` show of them, against cardano-cli 12.0.0.0: `fixtures/governance`.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

fn recorded() -> Value {
    serde_json::from_str(include_str!("fixtures/governance/cardano-cli-12.json")).unwrap()
}

/// What the command printed, or its error.
fn run(dir: &Path, line: &[&str]) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(line)
        .current_dir(dir)
        .output()
        .unwrap();
    match output.status.success() {
        true => Ok(String::from_utf8(output.stdout).unwrap()),
        false => Err(String::from_utf8(output.stderr).unwrap()),
    }
}

#[test]
fn an_action_and_a_vote_are_written_as_by_cardano_cli() {
    let recorded = recorded();
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), text.as_str().unwrap()).unwrap();
    }
    let cases = recorded["create"].as_array().unwrap();
    assert_eq!(cases.len(), 34);
    for case in cases {
        let args = case["args"].as_str().unwrap();
        let mut line = vec![case["era"].as_str().unwrap(), "governance"];
        line.extend(args.split(' '));
        line.extend(["--out-file", "out"]);
        run(dir.path(), &line).unwrap_or_else(|error| panic!("{args}: {error}"));
        let ours = std::fs::read_to_string(dir.path().join("out")).unwrap();
        assert_eq!(ours, case["file"].as_str().unwrap(), "{args}");
    }
}

/// Byte for byte, but that DEL and U+0085 are escaped in our JSON, so that they do not reach the
/// terminal.
#[test]
fn an_action_and_a_vote_are_shown_as_by_cardano_cli() {
    let recorded = recorded();
    let dir = tempfile::tempdir().unwrap();
    let (mut shown, mut refused, mut wrong) = (0, 0, Vec::new());
    for case in recorded["view"].as_array().unwrap() {
        std::fs::write(dir.path().join("file"), case["file"].to_string()).unwrap();
        let name = case["name"].as_str().unwrap();
        let eras = match case["era"].as_str().unwrap() {
            "both" => vec!["conway", "dijkstra"],
            era => vec![era],
        };
        let what = case["view"].as_str().unwrap();
        let file = format!("--{what}-file");
        for era in eras {
            for (option, format) in [(None, "json"), (Some("--output-yaml"), "yaml")] {
                let mut line = vec![era, "governance", what, "view", &file, "file"];
                line.extend(option);
                let ours = run(dir.path(), &line);
                let theirs = case[format].as_str().map(|text| match format {
                    "json" => text
                        .replace('\u{7f}', "\\u007f")
                        .replace('\u{85}', "\\u0085"),
                    _ => text.to_owned(),
                });
                match (&ours, &theirs) {
                    (Err(_), None) => refused += 1,
                    (Ok(ours), Some(theirs)) if ours == theirs => shown += 1,
                    _ => wrong.push(format!("{name}\n{ours:?}\nnot\n{theirs:?}")),
                }
                if name == "info" {
                    line.extend(["--out-file", "out"]);
                    assert_eq!(run(dir.path(), &line).unwrap(), "");
                    let written = std::fs::read_to_string(dir.path().join("out")).unwrap();
                    assert_eq!(Ok(written), ours);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    assert_eq!((shown, refused), (326, 54));
}

/// A transaction takes the file that `governance action` writes. It used to refuse the type.
#[test]
fn a_transaction_takes_the_file_of_an_action() {
    let recorded = recorded();
    let dir = tempfile::tempdir().unwrap();
    let args = recorded["create"][0]["args"].as_str().unwrap();
    let mut line = vec!["governance"];
    line.extend(args.split(' '));
    line.extend(["--out-file", "action"]);
    run(dir.path(), &line).unwrap();
    let input = "a".repeat(64) + "#0";
    let line = ["transaction", "build-raw", "--tx-in", &input, "--fee", "5"];
    let line = [&line[..], &["--proposal-file", "action"]].concat();
    let line = [&line[..], &["--out-file", "tx"]].concat();
    run(dir.path(), &line).unwrap();
    let file = std::fs::read(dir.path().join("action")).unwrap();
    let action: Value = serde_json::from_slice(&file).unwrap();
    let tx = std::fs::read_to_string(dir.path().join("tx")).unwrap();
    assert!(tx.contains(action["cborHex"].as_str().unwrap()));
}
