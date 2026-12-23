//! The key files of `byron key` and `key convert-byron-key` against those that cardano-cli 11.7.0.0
//! wrote and read: `fixtures/byron_keys/cardano-cli-11.7.json`.

use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

/// The recording, with its files in a new folder.
fn recorded() -> (tempfile::TempDir, Value) {
    let text = include_str!("fixtures/byron_keys/cardano-cli-11.7.json");
    let recorded: Value = serde_json::from_str(text).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), bytes(content)).unwrap();
    }
    (dir, recorded)
}

fn bytes(hex: &Value) -> Vec<u8> {
    hex::decode(hex.as_str().unwrap()).unwrap()
}

/// What the command prints, or its error.
fn run(dir: &Path, line: &str) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(line.split_whitespace())
        .current_dir(dir)
        .env_remove("CARDANO_NODE_NETWORK_ID")
        .output()
        .unwrap();
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).unwrap())
    } else {
        Err(String::from_utf8(output.stderr).unwrap())
    }
}

fn write(dir: &Path, name: &str, kind: &str, cbor_hex: &str) {
    let envelope = json!({"type": kind, "description": "", "cborHex": cbor_hex});
    std::fs::write(dir.join(name), envelope.to_string()).unwrap();
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

#[test]
fn the_files_of_cardano_cli_are_read() {
    let (dir, recorded) = recorded();
    let dir = dir.path();
    for secret in ["key", "legacy --byron-legacy-formats"] {
        let public = run(
            dir,
            &format!("byron key signing-key-public --secret {secret}"),
        );
        assert_eq!(public.unwrap().trim(), recorded["public"], "{secret}");
        for case in recorded["addresses"].as_array().unwrap() {
            let network: Vec<_> = case[0].as_array().unwrap().iter().collect();
            let network: Vec<_> = network.iter().map(|arg| arg.as_str().unwrap()).collect();
            let line = format!("byron key signing-key-address --secret {secret}");
            let address = run(dir, &format!("{line} {}", network.join(" ")));
            assert_eq!(address.unwrap().trim(), case[1], "{secret} {network:?}");
        }
    }
}

/// Which binary files are a key, in the format of the Byron era and in the legacy one.
#[test]
fn a_binary_file_is_a_key_when_it_is_one_for_cardano_cli() {
    let (dir, recorded) = recorded();
    for form in recorded["forms"].as_array().unwrap() {
        std::fs::write(dir.path().join("KEY"), bytes(&form["file"])).unwrap();
        for (option, public) in [
            ("--byron-formats", &form["public"]),
            ("--byron-legacy-formats", &form["public_legacy"]),
        ] {
            let line = format!("byron key signing-key-public {option} --secret KEY");
            let got = run(dir.path(), &line);
            let what = format!("{} {option}: {got:?}", form["name"]);
            match public.as_str() {
                Some(public) => assert_eq!(got.unwrap().trim(), public, "{what}"),
                None => assert!(got.unwrap_err().contains("KEY"), "{what}"),
            }
        }
    }
}

#[test]
fn converted_keys_are_those_of_cardano_cli() {
    let (dir, recorded) = recorded();
    let dir = dir.path();
    for case in recorded["converted"].as_array().unwrap() {
        let args = case["args"].as_array().unwrap().iter();
        let args: Vec<_> = args.map(|arg| arg.as_str().unwrap()).collect();
        let line = format!("key convert-byron-key {} --out-file out", args.join(" "));
        run(dir, &line).unwrap();
        assert_eq!(read(dir, "out"), case["file"], "{line}");
    }

    // `byron key` has the same two commands with other options.
    let payment = &recorded["converted"][0];
    assert_eq!(payment["args"][0], "--byron-payment-key-type");
    let convert = "byron key convert-byron-key --byron-signing-key-file";
    run(dir, &format!("{convert} key --out-file out")).unwrap();
    assert_eq!(read(dir, "out"), payment["file"]);
    // The converted file is read too.
    run(dir, &format!("{convert} out --out-file again")).unwrap();
    assert_eq!(read(dir, "again"), payment["file"]);

    let public = recorded["public"].as_str().unwrap();
    write(
        dir,
        "genesis",
        "ByronGenesisVerificationKey",
        &format!("5840{public}"),
    );
    let convert = "byron key convert-byron-genesis-vkey --byron-genesis-vkey-file genesis";
    run(dir, &format!("{convert} --vkey-file-out out")).unwrap();
    assert_eq!(read(dir, "out"), recorded["genesis_vkey"]);
    let base64 = read(dir, "vkey");
    let convert = "key convert-byron-genesis-vkey --byron-genesis-verification-key";
    run(dir, &format!("{convert} {base64} --out-file out")).unwrap();
    assert_eq!(read(dir, "out"), recorded["genesis_vkey"]);
}

/// The files that dugite-cli 2.8 and earlier wrote.
#[test]
fn files_of_earlier_versions_are_read_or_refused_with_what_to_do() {
    let (dir, recorded) = recorded();
    let dir = dir.path();
    let key = recorded["files"]["key"].as_str().unwrap()[4..].to_owned();
    // Without the public key
    let older = format!("5860{}{}", &key[..128], &key[192..]);

    write(dir, "migrated", "ByronSigningKey", &older);
    let public = run(dir, "byron key signing-key-public --secret migrated");
    assert_eq!(public.unwrap().trim(), recorded["public"]);
    let line = "key convert-byron-key --byron-payment-key-type \
                --byron-signing-key-file migrated --out-file out";
    run(dir, line).unwrap();
    assert_eq!(read(dir, "out"), recorded["converted"][0]["file"]);

    let kind = "PaymentExtendedSigningKeyShelley_ed25519_bip32";
    write(dir, "converted", kind, &older);
    let line = "byron key signing-key-public --secret converted";
    let error = run(dir, line).unwrap_err();
    assert!(error.contains("convert the Byron key again"), "{error}");
    // The other way that the error names
    write(dir, "converted", "ByronSigningKey", &older);
    assert_eq!(run(dir, line).unwrap().trim(), recorded["public"]);

    let public = recorded["public"].as_str().unwrap();
    let kind = "GenesisUTxOVerificationKey_ed25519";
    write(dir, "genesis", kind, &format!("5820{}", &public[..64]));
    let line = "genesis genesis-delegation --genesis-verification-key-file genesis \
                --genesis-delegate-verification-key-file genesis \
                --vrf-verification-key-file genesis --out-file certificate";
    let error = run(dir, line).unwrap_err();
    let what_to_do = "convert the Byron key again with `key convert-byron-genesis-vkey`";
    assert!(error.contains(what_to_do), "{error}");
}

#[test]
fn a_migrated_key_is_the_file_of_cardano_cli() {
    let (dir, recorded) = recorded();
    let dir = dir.path();
    let migrate = "byron key migrate-delegate-key-from --to new --from";
    // cardano-cli migrates only a legacy key.
    let error = run(dir, &format!("{migrate} key")).unwrap_err();
    assert!(error.contains("give --byron-formats"), "{error}");
    assert!(!dir.join("new").exists());
    run(dir, &format!("{migrate} legacy")).unwrap();
    let migrated = bytes(&recorded["migrated"]);
    assert_eq!(std::fs::read(dir.join("new")).unwrap(), migrated);
    // It never writes over a file either.
    let error = run(dir, &format!("{migrate} legacy")).unwrap_err();
    assert!(error.contains("must not exist already: new"), "{error}");
}
