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
    write(dir, &args, option, text)
}

/// Run `args` with `option` and `text`.
fn write(dir: &Path, args: &[&str], option: &str, text: &str) -> Option<String> {
    let out = dir.join("out");
    let _ = std::fs::remove_file(&out);
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args)
        .args([option, text, "--out-file", "out"])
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

/// The hashes of anchors, the constitution and its script, and the transaction ids of governance
/// actions: `fixtures/hash_strings/anchors-cardano-cli-11.7.json`. All take exact hex and nothing
/// else, and the certificate, vote or proposal is that of cardano-cli.
#[test]
fn a_governance_hash_is_taken_where_cardano_cli_takes_it() {
    let recorded: Value = serde_json::from_str(include_str!(
        "fixtures/hash_strings/anchors-cardano-cli-11.7.json"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let vkey = STAKE_VKEY.replace("StakeVerificationKeyShelley", "DRepVerificationKey");
    std::fs::write(dir.path().join("drep"), vkey).unwrap();
    std::fs::write(dir.path().join("update"), r#"{"stakeAddressDeposit": 5}"#).unwrap();
    let drep = dugite_primitives::hash::blake2b_224(&[0x42; 32]).to_hex();
    let credential = "5a".repeat(28);
    let hash = "5a".repeat(32);

    let action = "--deposit 1 --anchor-url https://a.b --return-addr \
                  stake_test1uq3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsw4fsh7";
    let constitution = "governance action create-constitution --constitution-url https://c.d";
    let vote = "governance vote create --vote yes --governance-action-index 0 \
                --drep-verification-key-file drep";
    let mut verdicts = (0, 0);
    for (name, cases) in recorded["options"].as_object().unwrap() {
        // The option under test, the command, and options that have to be there.
        let (option, command, others) = match name.as_str() {
            "anchor-data-hash" => (
                "--anchor-data-hash",
                format!("governance action create-info {action}"),
                vec![],
            ),
            "constitution-hash" => (
                "--constitution-hash",
                format!("{constitution} {action}"),
                vec!["--anchor-data-hash"],
            ),
            "constitution-script-hash" => (
                "--constitution-script-hash",
                format!("{constitution} {action}"),
                vec!["--anchor-data-hash", "--constitution-hash"],
            ),
            "update-constitution-script-hash" => (
                "--constitution-script-hash",
                format!(
                    "governance action create-protocol-parameters-update \
                     --protocol-parameters-update update {action}"
                ),
                vec!["--anchor-data-hash"],
            ),
            "prev-governance-action-tx-id" => (
                "--prev-governance-action-tx-id",
                format!("{constitution} --prev-governance-action-index 0 {action}"),
                vec!["--anchor-data-hash", "--constitution-hash"],
            ),
            "vote-anchor-data-hash" => (
                "--anchor-data-hash",
                format!("{vote} --anchor-url https://a.b"),
                vec!["--governance-action-tx-id"],
            ),
            "governance-action-tx-id" => ("--governance-action-tx-id", vote.to_string(), vec![]),
            "drep-metadata-hash" => (
                "--anchor-data-hash",
                "governance drep registration-certificate --key-reg-deposit-amt 1 \
                 --drep-verification-key-file drep --anchor-url https://a.b"
                    .to_string(),
                vec![],
            ),
            "drep-update-metadata-hash" => (
                "--anchor-data-hash",
                "governance drep update-certificate --drep-verification-key-file drep \
                 --anchor-url https://a.b"
                    .to_string(),
                vec![],
            ),
            "resignation-metadata-hash" => (
                "--resignation-metadata-hash",
                format!(
                    "governance committee create-cold-key-resignation-certificate \
                     --cold-verification-key-hash {credential} \
                     --resignation-metadata-url https://a.b"
                ),
                vec![],
            ),
            name => panic!("{name}"),
        };
        let mut args: Vec<&str> = command.split_whitespace().collect();
        for other in &others {
            args.extend([other, hash.as_str()]);
        }
        for (form, case) in cases.as_object().unwrap() {
            let text = case["text"].as_str().unwrap();
            let ours = write(dir.path(), &args, option, text);
            // dugite-cli takes the key of a DRep, not its hash.
            let theirs = case["cbor"]
                .as_str()
                .map(|cbor| match args.contains(&"drep") {
                    true => cbor.replace(&format!("581c{credential}"), &format!("581c{drep}")),
                    false => cbor.to_string(),
                });
            assert_eq!(ours, theirs, "{name} {form}");
            match ours {
                Some(_) => verdicts.0 += 1,
                None => verdicts.1 += 1,
            }
        }
    }
    assert_eq!(verdicts, (20, 120));
}

/// cardano-cli says which of the two is missing; dugite-cli used to leave out the other one.
#[test]
fn half_an_anchor_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let vkey = STAKE_VKEY.replace("StakeVerificationKeyShelley", "DRepVerificationKey");
    std::fs::write(dir.path().join("drep"), vkey).unwrap();
    let hash = "5a".repeat(32);
    let credential = "5a".repeat(28);
    let vote = format!(
        "governance vote create --vote yes --governance-action-index 0 \
                         --drep-verification-key-file drep --governance-action-tx-id {hash}"
    );
    let resign = format!(
        "governance committee create-cold-key-resignation-certificate \
         --cold-verification-key-hash {credential}"
    );
    let no_confidence = format!(
        "governance action create-no-confidence --deposit 1 --anchor-url https://a.b \
         --anchor-data-hash {hash} --return-addr \
         stake_test1uq3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsw4fsh7"
    );
    let drep = "governance drep registration-certificate --key-reg-deposit-amt 1 \
                --drep-verification-key-file drep";
    let update = "governance drep update-certificate --drep-verification-key-file drep";
    let anchor = ["--anchor-url", "--anchor-data-hash"];
    let resignation = ["--resignation-metadata-url", "--resignation-metadata-hash"];
    let previous = [
        "--prev-governance-action-index",
        "--prev-governance-action-tx-id",
    ];
    for (command, options) in [
        (drep, anchor),
        (update, anchor),
        (vote.as_str(), anchor),
        (resign.as_str(), resignation),
        (no_confidence.as_str(), previous),
    ] {
        let args: Vec<&str> = command.split_whitespace().collect();
        for (option, value) in options.into_iter().zip(["0", &hash]) {
            assert_eq!(write(dir.path(), &args, option, value), None, "{command}");
        }
        assert!(write(
            dir.path(),
            &[&args[..], &[options[0], "0"]].concat(),
            options[1],
            &hash
        )
        .is_some());
    }
}
