//! Every command that writes a signing key writes it for the owner only, also over a file that
//! others can read, and whatever the umask is.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const KEYS: &str = "--verification-key-file k.vkey --signing-key-file k.skey";
const COLD: &str = "--cold-verification-key-file k.vkey --cold-signing-key-file k.skey";

fn commands() -> Vec<String> {
    let mut lines: Vec<String> = [
        "address key-gen",
        "stake-address key-gen",
        "governance drep key-gen",
        "governance committee key-gen-hot",
        "genesis key-gen",
        "key generate-payment-key",
        "key generate-stake-key",
        "stake-pool vrf-key-gen",
        "stake-pool kes-key-gen",
        "node key-gen-VRF",
        "node key-gen-KES",
        "node key-gen-VRF --key-output-bech32",
        "node key-gen-KES --key-output-bech32",
        "node key-gen-BLS",
        "dijkstra node key-gen-BLS --key-output-bech32",
    ]
    .iter()
    .map(|c| format!("{c} {KEYS}"))
    .collect();
    let node_cold = format!("node key-gen {COLD} --operational-certificate-issue-counter-file c");
    lines.extend([
        format!("governance committee key-gen-cold {COLD}"),
        format!("stake-pool key-gen {COLD} --operational-certificate-counter-file c"),
        format!("{node_cold} --key-output-bech32"),
        node_cold,
        "byron key convert-byron-key --byron-signing-key-file byron --out-file k.skey".into(),
        "key convert-byron-key --byron-payment-key-type --byron-signing-key-file byron \
         --out-file k.skey"
            .into(),
    ]);
    lines
}

/// `migrate-delegate-key-from` is not in the list above: as cardano-cli, it refuses to write over a
/// file.
#[test]
fn a_migrated_byron_key_is_written_for_the_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    put_byron_key(dir.path());
    let line = "byron key migrate-delegate-key-from --from byron --to k.skey";
    run(dir.path(), line);
    assert_eq!(mode(&dir.path().join("k.skey")), 0o600);
}

/// `--signing-key-file-in-place` writes into the file that is there, and a new file is the owner's.
#[test]
fn a_key_written_in_place_keeps_the_file() {
    for kind in ["KES", "VRF", "BLS"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.skey");
        let line = format!(
            "node key-gen-{kind} --verification-key-file k.vkey --signing-key-file-in-place k.skey"
        );
        run(dir.path(), &line);
        assert_eq!(mode(&path), 0o600, "{kind}");
        let link = dir.path().join("link");
        std::fs::write(&path, "x".repeat(10_000)).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o640)).unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        run(dir.path(), &line);
        assert_eq!(mode(&path), 0o640, "{kind}");
        let text = std::fs::read_to_string(&link).unwrap();
        let key: serde_json::Value = serde_json::from_str(&text).expect("the whole key, no more");
        assert!(key["type"].as_str().unwrap().contains("SigningKey"));
    }
}

/// Run a command in `dir` with umask 000: the mode must not depend on the caller's umask.
fn run(dir: &Path, line: &str) {
    let out = Command::new("sh")
        .args(["-c", "umask 000; exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(line.split_whitespace())
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{line}: {out:?}");
}

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o777
}

/// A Byron signing key to convert (a valid extended scalar: bits as in ed25519-bip32).
fn put_byron_key(dir: &Path) {
    let mut key = [0u8; 96];
    (key[0], key[31]) = (0xf8, 0x40);
    let envelope = serde_json::json!({
        "type": "ByronSigningKey", "description": "",
        "cborHex": format!("5860{}", hex::encode(key)),
    });
    std::fs::write(dir.join("byron"), envelope.to_string()).unwrap();
}

#[test]
fn every_signing_key_is_written_for_the_owner_only() {
    for line in commands() {
        let dir = tempfile::tempdir().unwrap();
        put_byron_key(dir.path());
        let key = dir.path().join("k.skey");
        run(dir.path(), &line);
        assert_eq!(mode(&key), 0o600, "new file: {line}");

        std::fs::write(&key, "old").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o666)).unwrap();
        run(dir.path(), &line);
        assert_eq!(mode(&key), 0o600, "over a file others can read: {line}");
        assert_ne!(std::fs::read(&key).unwrap(), b"old", "{line}");

        for path in files(dir.path()) {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert!(!name.contains(".tmp"), "{line} left {name}");
        }
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[test]
fn the_keys_of_create_staked_are_written_for_the_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    run(
        dir.path(),
        "genesis create-staked --genesis-dir g --testnet-magic 42 --gen-genesis-keys 1 \
         --gen-utxo-keys 1 --gen-stake-delegs 1",
    );
    let secrets: Vec<_> = files(dir.path())
        .into_iter()
        .filter(|p| std::fs::read_to_string(p).unwrap().contains("SigningKey"))
        .collect();
    // genesis, delegate, delegate VRF, utxo, staking
    assert_eq!(secrets.len(), 5, "{secrets:?}");
    for path in secrets {
        assert_eq!(mode(&path), 0o600, "{}", path.display());
    }
}

/// `chmod 400` on a cold key: cardano-cli 11.7 refuses to write over it, and so do we.
#[test]
fn a_read_only_cold_key_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("k.skey");
    std::fs::write(&key, "the only cold key").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o400)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(
            format!("node key-gen {COLD} --operational-certificate-issue-counter-file c")
                .split(' '),
        )
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(std::fs::read_to_string(&key).unwrap(), "the only cold key");
    assert!(!dir.path().join("k.vkey").exists(), "no half of a pair");
}
