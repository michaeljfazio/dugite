//! The `stake-address` commands with each way to name a stake credential, a pool and a DRep, against
//! what cardano-cli 11.7.0.0 made of the same command lines.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The standard output, or `None` for an error.
fn stake_address(dir: &Path, args: &str) -> Option<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .current_dir(dir)
        .arg("stake-address")
        .args(args.split(' '))
        .env_remove("CARDANO_NODE_NETWORK_ID")
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    out.status.success().then_some(text)
}

fn json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// A folder with the key files and the script, and the cases.
fn recorded() -> (tempfile::TempDir, Vec<Value>) {
    let mut all: Value = serde_json::from_str(include_str!(
        "fixtures/stake_credentials/cardano-cli-11.7.json"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in all["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), content.as_str().unwrap()).unwrap();
    }
    let Value::Array(cases) = all["cases"].take() else {
        panic!("no cases");
    };
    (dir, cases)
}

#[test]
fn stake_address_takes_the_credentials_of_cardano_cli() {
    let (dir, cases) = recorded();
    let dir = dir.path();
    let (mut certificates, mut printed, mut refused) = (0, 0, 0);
    for case in &cases {
        let args = case["args"].as_str().unwrap();
        let file = dir.join("out");
        let _ = std::fs::remove_file(&file);
        let is_certificate = args.contains("-certificate ");
        let ours = if is_certificate {
            stake_address(dir, &format!("{args} --out-file out"))
        } else {
            stake_address(dir, args)
        };
        if let Some(cbor) = case["cborHex"].as_str() {
            assert!(ours.is_some(), "{args}");
            let ours = json(&file);
            assert_eq!(ours["cborHex"], cbor, "{args}");
            assert_eq!(ours["description"], case["description"], "{args}");
            certificates += 1;
        } else if let Some(stdout) = case["stdout"].as_str() {
            assert_eq!(ours.as_deref(), Some(stdout), "{args}");
            printed += 1;
        } else {
            assert_eq!(ours, None, "{args}");
            assert!(!file.exists(), "{args}");
            refused += 1;
        }
    }
    assert_eq!((certificates, printed, refused), (32, 10, 19));
}

/// Without a deposit dugite-cli writes the certificates of before Conway, `[0, credential]` and
/// `[1, credential]`. cardano-cli 11.7.0.0 has no command for them.
#[test]
fn without_a_deposit_the_certificates_are_the_older_ones() {
    let (dir, _) = recorded();
    let hash = "55".repeat(28);
    for (command, cbor) in [
        ("registration-certificate", "82008200581c"),
        ("deregistration-certificate", "82018200581c"),
    ] {
        let args = format!("{command} --stake-key-hash {hash} --out-file out");
        assert!(stake_address(dir.path(), &args).is_some(), "{command}");
        let ours = json(&dir.path().join("out"));
        assert_eq!(ours["cborHex"], format!("{cbor}{hash}"), "{command}");
        assert_eq!(ours["type"], "CertificateShelley", "{command}");
    }
}

/// With `--out-file` cardano-cli writes the hash without a line end.
#[test]
fn key_hash_writes_the_file_of_cardano_cli() {
    let (dir, _) = recorded();
    let args = "key-hash --stake-verification-key-file stake.vkey --out-file out";
    assert_eq!(stake_address(dir.path(), args).as_deref(), Some(""));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out")).unwrap(),
        "f3edd4f4310295c8f985db0d16fe0b6fbf9105018a6782f0160a0c4c"
    );
}
