//! The `costModels` of a protocol parameters file, against what cardano-cli 11.7.0.0 made of the
//! same file: `fixtures/cost_models/cardano-cli-11.7.json`.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

const NAMES: [&str; 3] = [
    include_str!("../src/commands/cost_model_names/PlutusV1.txt"),
    include_str!("../src/commands/cost_model_names/PlutusV2.txt"),
    include_str!("../src/commands/cost_model_names/PlutusV3.txt"),
];

/// Replaces `#2`, `@2` and `~2`, which `fixtures/README.md` describes.
fn expand(models: &str) -> String {
    let mut models = models.to_string();
    for (language, names) in (1..).zip(NAMES) {
        let costs = || (1..).zip(names.lines());
        let list: Vec<_> = costs().map(|(cost, _)| cost.to_string()).collect();
        let named: Vec<_> = costs()
            .map(|(cost, name): (u32, _)| format!("\"{name}\": {cost}"))
            .collect();
        models = models
            .replace(&format!("#{language}"), &list.join(","))
            .replace(&format!("@{language}"), &named.join(","))
            .replace(&format!("~{language}"), &named[1..].join(","));
    }
    models
}

/// The script integrity hash of a transaction with a script of `language`, or the error.
fn integrity_hash(dir: &Path, parameters: &str, language: u64) -> Result<String, String> {
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/tx-set-encoding");
    let file = dir.join("parameters");
    let out = dir.join("out");
    std::fs::write(&file, parameters).unwrap();
    let _ = std::fs::remove_file(&out);
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .current_dir(golden)
        .args(["transaction", "build-raw", "--fee", "200000"])
        .args(["--tx-in", &format!("{}#0", "05".repeat(32))])
        .args(["--tx-in-script-file", &format!("s{language}.plutus")])
        .args(["--tx-in-datum-file", "d1.json"])
        .args(["--tx-in-redeemer-file", "r1.json"])
        // cardano-cli's `(steps,mem)` (100,200), as dugite-cli's `mem,steps`.
        .args(["--tx-in-execution-units", "200,100"])
        .args(["--tx-in-collateral", &format!("{}#0", "09".repeat(32))])
        .arg("--protocol-params-file")
        .arg(&file)
        .arg("--out-file")
        .arg(&out)
        .output()
        .unwrap();
    if !output.status.success() {
        assert!(!out.exists());
        return Err(String::from_utf8(output.stderr).unwrap());
    }
    let written: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    let tx = hex::decode(written["cborHex"].as_str().unwrap()).unwrap();
    let mut d = minicbor::Decoder::new(&tx);
    d.array().unwrap();
    for _ in 0..d.map().unwrap().unwrap() {
        if d.u32().unwrap() == 11 {
            return Ok(hex::encode(d.bytes().unwrap()));
        }
        d.skip().unwrap();
    }
    panic!("no script integrity hash in {written}");
}

#[test]
fn cost_models_are_read_as_in_cardano_cli() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/cost_models/cardano-cli-11.7.json")).unwrap();
    assert_eq!(cases.len(), 86);
    let dir = tempfile::tempdir().unwrap();
    let parameters = include_str!("golden/tx-set-encoding/pp.json");
    let mut parameters: Value = serde_json::from_str(parameters).unwrap();
    parameters.as_object_mut().unwrap().remove("costModels");
    let without = parameters.to_string();
    let others = without.strip_suffix('}').unwrap();

    let mut wrong = Vec::new();
    for case in &cases {
        let language = case["language"].as_u64().unwrap();
        let parameters = match case["costModels"].as_str() {
            Some(models) => format!("{others}, \"costModels\": {}}}", expand(models)),
            None => without.clone(),
        };
        let ours = integrity_hash(dir.path(), &parameters, language);
        let same = match (&ours, case["hash"].as_str(), case["costModels"].as_str()) {
            // cardano-cli builds a transaction that no node accepts: its script can't run.
            (
                Err(error),
                Some(_),
                Some("{}" | r#"{"PlutusV3": null}"# | r#"{"PlutusV2": [7]}"#),
            ) => error.contains("have no PlutusV3 cost model"),
            // A zero with an exponent beyond a hundred.
            (Err(error), Some(_), Some(models)) if models.contains("0e400") => {
                error.contains("0e400 is not a whole number")
            }
            (Ok(ours), Some(theirs), _) => ours == theirs,
            (Err(_), None, _) => true,
            _ => false,
        };
        if !same {
            wrong.push(format!("{case}: {ours:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A cost that is missing is named, with its language and the file.
#[test]
fn a_missing_cost_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let parameters = format!("{{\"costModels\": {}}}", expand("{\"PlutusV2\": {~2}}"));
    let error = integrity_hash(dir.path(), &parameters, 2).unwrap_err();
    for part in [
        "parameters",
        "PlutusV2",
        "\"addInteger-cpu-arguments-intercept\" is missing",
    ] {
        assert!(error.contains(part), "{error}");
    }
}
