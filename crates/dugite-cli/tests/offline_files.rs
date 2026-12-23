//! Files and answers of the offline commands, against those of cardano-cli 11.7.0.0:
//! `fixtures/offline_files/cardano-cli-11.7.json`.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

fn recorded() -> Value {
    serde_json::from_str(include_str!("fixtures/offline_files/cardano-cli-11.7.json")).unwrap()
}

/// A folder with a key of every type, in a file named after the type.
fn keys() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/key_types/cardano-cli-11.7.json")).unwrap();
    for (kind, cbor_hex) in recorded["keys"].as_object().unwrap() {
        let key = serde_json::json!({"type": kind, "description": "", "cborHex": cbor_hex});
        std::fs::write(dir.path().join(kind), key.to_string()).unwrap();
    }
    dir
}

/// What the command printed, or `None` if it refused.
fn run(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args)
        .env_remove("CARDANO_NODE_NETWORK_ID")
        .current_dir(dir)
        .output()
        .unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap())
}

/// The file OUT that the command wrote.
fn written(dir: &Path, line: &str) -> String {
    let args: Vec<&str> = line.split(' ').collect();
    assert!(run(dir, &args).is_some(), "{line}");
    std::fs::read_to_string(dir.join("OUT")).unwrap()
}

fn cbor(envelope: &str) -> Vec<u8> {
    let envelope: Value = serde_json::from_str(envelope).unwrap();
    hex::decode(envelope["cborHex"].as_str().unwrap()).unwrap()
}

#[test]
fn a_drep_certificate_is_the_file_of_cardano_cli() {
    let (dir, recorded) = (keys(), recorded());
    let key = "--drep-verification-key-file DRepVerificationKey_ed25519 --out-file OUT";
    let hash = "22".repeat(32);
    let anchor = format!("--drep-metadata-url https://a.b/c --drep-metadata-hash {hash}");
    let own_names = format!("--anchor-url https://a.b/c --anchor-data-hash {hash}");
    let deposit = "--key-reg-deposit-amt 500000000";
    for (name, line) in [
        (
            "drep_registration",
            format!("registration-certificate {key} {deposit}"),
        ),
        (
            "drep_registration_anchor",
            format!("registration-certificate {key} {deposit} {anchor}"),
        ),
        (
            "drep_registration_anchor",
            format!("registration-certificate {key} {deposit} {own_names}"),
        ),
        ("drep_update", format!("update-certificate {key}")),
        (
            "drep_update_anchor",
            format!("update-certificate {key} {anchor}"),
        ),
        (
            "drep_update_anchor",
            format!("update-certificate {key} {own_names}"),
        ),
    ] {
        let ours = written(dir.path(), &format!("governance drep {line}"));
        assert_eq!(ours, recorded[name].as_str().unwrap(), "{line}");
    }
}

#[test]
fn a_genesis_delegation_is_the_file_of_cardano_cli() {
    let dir = keys();
    let kinds = [
        "GenesisVerificationKey_ed25519",
        "GenesisDelegateVerificationKey_ed25519",
        "VrfVerificationKey_PraosVRF",
    ];
    let line = |[genesis, delegate, vrf]: [&str; 3]| {
        format!(
            "genesis genesis-delegation --genesis-verification-key-file {genesis} \
             --genesis-delegate-verification-key-file {delegate} \
             --vrf-verification-key-file {vrf} --out-file OUT"
        )
    };
    let ours = written(dir.path(), &line(kinds));
    assert_eq!(ours, recorded()["genesis_delegation"].as_str().unwrap());

    // cardano-cli takes no key of another type for any of the three.
    for place in 0..3 {
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let kind = entry.unwrap().file_name().into_string().unwrap();
            if kind == "OUT" || kind == kinds[place] {
                continue;
            }
            let mut wrong = kinds;
            wrong[place] = &kind;
            let line = line(wrong);
            let args: Vec<&str> = line.split(' ').collect();
            assert_eq!(run(dir.path(), &args), None, "{line}");
        }
    }
}

/// The signing keys that dugite-cli makes have cardano-cli's form.
#[test]
fn vrf_and_kes_keys_have_the_form_of_cardano_cli() {
    let (dir, recorded) = (tempfile::tempdir().unwrap(), recorded());
    for kind in ["vrf", "kes"] {
        let theirs = &recorded[kind];
        let signing = theirs["signing"].as_str().unwrap();
        let upper = kind.to_uppercase();
        for make in [
            format!("node key-gen-{upper}"),
            format!("stake-pool {kind}-key-gen"),
        ] {
            let args = format!("{make} --verification-key-file v --signing-key-file s");
            let args: Vec<&str> = args.split(' ').collect();
            assert!(run(dir.path(), &args).is_some(), "{make}");
            let made = std::fs::read_to_string(dir.path().join("s")).unwrap();
            assert_eq!(cbor(&made).len(), cbor(signing).len(), "{make}");
            // The head of the byte string; the random key follows it.
            let head = if kind == "vrf" { 2 } else { 3 };
            assert_eq!(cbor(&made)[..head], cbor(signing)[..head], "{make}");
            let public = std::fs::read_to_string(dir.path().join("v")).unwrap();
            if kind == "vrf" {
                assert_eq!(cbor(&made)[34..], cbor(&public)[2..], "{make}");
            }
        }
    }
}

#[test]
fn build_raw_needs_the_fee() {
    let dir = tempfile::tempdir().unwrap();
    let tx_in = format!("{}#0", "33".repeat(32));
    let args = [
        "transaction",
        "build-raw",
        "--tx-in",
        &tx_in,
        "--out-file",
        "OUT",
    ];
    assert_eq!(run(dir.path(), &args), None);
    assert!(!dir.path().join("OUT").exists());
    let with_fee = [&args[..], &["--fee", "0"]].concat();
    assert!(run(dir.path(), &with_fee).is_some());
}
