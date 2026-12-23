//! Pool ids and key hashes given as a string, against what cardano-cli 11.7.0.0 took:
//! `fixtures/hash_strings/cardano-cli-11.7.json`.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

const STAKE_VKEY: &str = r#"{"type": "StakeVerificationKeyShelley_ed25519", "description": "",
"cborHex": "58204242424242424242424242424242424242424242424242424242424242424242"}"#;

/// The CBOR that the command wrote for `text`, or `None` if it refused it.
fn run(dir: &Path, option: &str, text: &str) -> Option<String> {
    let zeros = "00".repeat(32);
    let tx_in = format!("{zeros}#0");
    let expiring = format!("{text},5");
    let mut text = text;
    let mut args: Vec<&str> = match option {
        "--stake-pool-id" => {
            "stake-address stake-delegation-certificate --stake-verification-key-file vkey"
        }
        "--drep-key-hash" => {
            "stake-address stake-and-vote-delegation-certificate --stake-verification-key-file \
             vkey --stake-pool-id 11111111111111111111111111111111111111111111111111111111"
        }
        "--required-signer-hash" => {
            "transaction build-raw --fee 5 --tx-out \
             addr_test1vzpwq95z3xyum8vqndgdd9mdnmafh3djcxnc6jemlgdmswcve6tkw+1000000 --tx-in"
        }
        _ => {
            "governance action update-committee --anchor-url https://a.b/c --deposit 1 --threshold \
             1/2 --return-addr stake_test1urryy6kknt7fsjl2pqn9tuhsq53206cuds00m0qc5l85mpsx5g8qn \
             --anchor-data-hash"
        }
    }
    .split_whitespace()
    .collect();
    match option {
        "--required-signer-hash" => args.push(&tx_in),
        "--add-cc-cold-verification-key-hash" => {
            args.push(&zeros);
            text = &expiring;
        }
        "--remove-cc-cold-verification-key-hash" => args.push(&zeros),
        _ => {}
    }
    args.extend([option, text, "--out-file", "out"]);
    let out = dir.join("out");
    let _ = std::fs::remove_file(&out);
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(&args)
        .current_dir(dir)
        .output()
        .unwrap();
    if !output.status.success() {
        let error = String::from_utf8(output.stderr).unwrap();
        // Refused for the hash, and not for another part of the command line.
        assert!(error.contains(option), "{option} {text}: {error}");
        assert!(!out.exists(), "{option} {text}");
        return None;
    }
    let envelope: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    Some(envelope["cborHex"].as_str().unwrap().to_owned())
}

#[test]
fn a_hash_string_is_taken_where_cardano_cli_takes_it() {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/hash_strings/cardano-cli-11.7.json")).unwrap();
    let hash = format!("581c{}", recorded["hash"].as_str().unwrap());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("vkey"), STAKE_VKEY).unwrap();
    let mut wrong = Vec::new();
    let (mut accepted, mut refused) = (0, 0);
    for (option, texts) in recorded["options"].as_object().unwrap() {
        for text in texts["accepted"].as_array().unwrap() {
            let ours = run(dir.path(), option, text.as_str().unwrap());
            if !ours.is_some_and(|cbor| cbor.contains(&hash)) {
                wrong.push(format!("{option} refuses {text}"));
            }
            accepted += 1;
        }
        for text in texts["refused"].as_array().unwrap() {
            if let Some(ours) = run(dir.path(), option, text.as_str().unwrap()) {
                wrong.push(format!("{option} takes {text}: {ours}"));
            }
            refused += 1;
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!((accepted, refused), (14, 76));
}
