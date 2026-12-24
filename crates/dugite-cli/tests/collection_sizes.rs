//! Collections of 23 entries and more, against the files that cardano-cli 11.7.0.0 wrote:
//! `fixtures/collection_sizes/cardano-cli-11.7.json`, made by `gen.py` there. The ledger's
//! encoders give a collection of up to 23 entries its length, and a longer one an end instead.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

#[test]
fn a_collection_of_any_size_is_written_as_cardano_cli_writes_it() {
    let recorded: Value = serde_json::from_str(include_str!(
        "fixtures/collection_sizes/cardano-cli-11.7.json"
    ))
    .unwrap();
    let version = recorded["cardano_cli"].as_str().unwrap();
    assert!(version.starts_with("cardano-cli 11.7.0.0 "), "{version}");
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), content.to_string()).unwrap();
    }
    let cases = recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 75);
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|case| {
            let mut ours = cbor_hex_of(dir.path(), case);
            let mut theirs = case["cborHex"].as_str().unwrap().to_string();
            // cardano-cli puts a minting script into the witnesses.
            if case["body_only"] == true {
                ours = ours.map(|tx| body(&tx));
                theirs = body(&theirs);
            }
            (ours.as_ref() != Ok(&theirs))
                .then(|| format!("{}: {ours:?}\n  not {theirs}", case["name"]))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The body of a transaction, its first element.
fn body(tx: &str) -> String {
    let tx = hex::decode(tx).unwrap();
    let mut decoder = minicbor::Decoder::new(&tx);
    assert_eq!(decoder.array().unwrap(), Some(4));
    let start = decoder.position();
    decoder.skip().unwrap();
    hex::encode(&tx[start..decoder.position()])
}

/// The `cborHex` that dugite-cli writes for a case, or why it refused.
fn cbor_hex_of(dir: &Path, case: &Value) -> Result<String, String> {
    let args = case["args"].as_array().unwrap();
    let out_file = dir.join("out");
    let _ = std::fs::remove_file(&out_file);
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args.iter().map(|arg| arg.as_str().unwrap()))
        .args(["--out-file", "out"])
        .current_dir(dir)
        .output()
        .unwrap();
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into());
    }
    let file: Value = serde_json::from_slice(&std::fs::read(&out_file).unwrap()).unwrap();
    Ok(file["cborHex"].as_str().unwrap().into())
}
