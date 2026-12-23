//! Script files, against what cardano-cli 11.7.0.0 made of the same files: scripts with none, one,
//! two and three byte strings around the program, native scripts, and files that are no script.

mod build_raw;

use build_raw::{build_raw, outputs};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

const TX_OUT: &str = "addr_test1vzpwq95z3xyum8vqndgdd9mdnmafh3djcxnc6jemlgdmswcve6tkw+1000000";

/// Types that cardano-cli takes in `hash script` only, or for a later era. dugite-cli refuses them.
const NOT_SUPPORTED: [&str; 3] = [
    "type-PlutusScriptV4",
    "env-SimpleScriptV1",
    "env-SimpleScriptV2",
];

fn recorded() -> serde_json::Map<String, Value> {
    let all: Value =
        serde_json::from_str(include_str!("fixtures/script_files/cardano-cli-11.7.json")).unwrap();
    let mut scripts = all["scripts"].as_object().unwrap().clone();
    scripts.retain(|name, _| !NOT_SUPPORTED.contains(&name.as_str()));
    // cardano-cli gives this one two hashes, so dugite-cli refuses it.
    scripts.remove("env-SimpleScript-long-header").unwrap();
    assert_eq!(scripts.len(), 195);
    scripts
}

/// The standard output, or `None` for an error.
fn run(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    out.status.success().then(|| text.trim().to_string())
}

/// Compare `ours` with the field `field` of every recorded file.
fn compare(field: &str, accepted: usize, ours: impl Fn(&Path) -> Option<String>) {
    let mut count = 0;
    for (name, case) in recorded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("script"), case["file"].as_str().unwrap()).unwrap();
        assert_eq!(ours(dir.path()).as_deref(), case[field].as_str(), "{name}");
        count += usize::from(!case[field].is_null());
    }
    assert_eq!(count, accepted, "{field}");
}

#[test]
fn a_script_hash_and_a_policy_id_are_those_of_cardano_cli() {
    for command in [["hash", "script"], ["transaction", "policyid"]] {
        compare("hash", 80, |dir| {
            run(dir, &[command[0], command[1], "--script-file", "script"])
        });
    }
}

#[test]
fn a_script_credential_is_that_of_cardano_cli() {
    compare("credential", 139, |dir| {
        let pool = "11".repeat(28);
        let args = format!(
            "stake-address registration-and-delegation-certificate --stake-script-file script \
             --stake-pool-id {pool} --key-reg-deposit-amt 1 --out-file cert"
        );
        let out = run(dir, &args.split_whitespace().collect::<Vec<_>>());
        assert_eq!(out.is_some(), dir.join("cert").exists());
        out?;
        let cert: Value =
            serde_json::from_slice(&std::fs::read(dir.join("cert")).unwrap()).unwrap();
        let cbor = cert["cborHex"].as_str().unwrap();
        // [11, [1, hash], pool, 1]
        let hash = cbor.strip_prefix("840b8201581c").unwrap();
        let hash = hash.strip_suffix(&format!("581c{pool}01")).unwrap();
        Some(hash.to_string())
    });
}

#[test]
fn a_reference_script_is_that_of_cardano_cli() {
    compare("reference", 139, |dir| {
        let option = "--tx-out-reference-script-file";
        let args = ["--tx-out", TX_OUT, option, "script", "--fee", "5"];
        let outputs = outputs(&build_raw(dir, &args).ok()?);
        Some(outputs[outputs.find("d818").unwrap()..].to_string())
    });
}

/// The whole transaction, with the script as witness of the input.
#[test]
fn a_script_witness_is_that_of_cardano_cli() {
    let params = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/tx-set-encoding/pp.json"
    );
    compare("witness", 38, |dir| {
        std::fs::write(dir.join("data"), r#"{"int":42}"#).unwrap();
        let args = "--tx-in-script-file script --tx-in-datum-file data --tx-in-redeemer-file data \
                    --tx-in-execution-units 1,2 --fee 5";
        let mut args: Vec<&str> = args.split_whitespace().collect();
        args.extend(["--tx-out", TX_OUT, "--protocol-params-file", params]);
        let collateral = format!("{}#1", "00".repeat(32));
        args.extend(["--tx-in-collateral", &collateral]);
        build_raw(dir, &args).ok()?;
        let tx: Value = serde_json::from_slice(&std::fs::read(dir.join("tx")).unwrap()).unwrap();
        let part = |field: &str| tx[field].as_str().unwrap();
        let (body, witnesses) = (part("cborHex"), part("plutusWitnessesCborHex"));
        Some(format!("84{body}{witnesses}f5f6"))
    });
}
