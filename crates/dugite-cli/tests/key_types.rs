//! Every option that reads a key file, with a key of every type, against what cardano-cli 11.7.0.0
//! did with the same files: `fixtures/key_types/cardano-cli-11.7.json`.
//!
//! In the arguments `KEY` is the file under test, `OUT` the output file, `CTR` an issue counter of
//! the cold key, `TX` a transaction body; a key type stands for the file with a key of that type.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The body that cardano-cli signed.
const TX_BODY: &str =
    "a300d901028182582033333333333333333333333333333333333333333333333333333333333333330001800201";

/// Keys that cardano-cli can sign with, or derive the public key of, and dugite-cli cannot; and
/// Byron keys, of which cardano-cli makes a Byron address.
fn unsupported(command: &str, kind: &str) -> bool {
    let signs = [
        "key verification-key",
        "issue-op-cert cold",
        "transaction sign",
        "transaction witness",
    ];
    let byron_address = command.starts_with("address ") && kind.contains("Byron");
    let signature = signs.contains(&command)
        && ["Extended", "Byron", "Kes", "Vrf"]
            .iter()
            .any(|part| kind.contains(part));
    // `key verification-key` takes the KES and VRF keys.
    let derived =
        command == "key verification-key" && ["Kes", "Vrf"].iter().any(|k| kind.starts_with(k));
    byron_address || (signature && !derived)
}

/// The output is a different one for a reason that has nothing to do with the key.
fn output_differs(command: &str) -> bool {
    [
        "pool registration", // the owners are a tagged set in cardano-cli's
        "transaction sign",  // the witnesses are a tagged set in cardano-cli's
    ]
    .iter()
    .any(|prefix| command.starts_with(prefix))
}

fn envelope(kind: &str, cbor_hex: &str) -> String {
    serde_json::json!({"type": kind, "description": "", "cborHex": cbor_hex}).to_string()
}

/// What the command printed, or the CBOR that it wrote. `None` if it refused the key.
fn run(dir: &Path, args: &str, kind: &str) -> Option<String> {
    let out = dir.join("OUT");
    let _ = std::fs::remove_file(&out);
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(
            args.split(' ')
                .map(|word| if word == "KEY" { kind } else { word }),
        )
        .current_dir(dir)
        .output()
        .unwrap();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("TextEnvelope type error"),
            "{args} with {kind}: refused for another reason: {stderr}"
        );
        assert!(!out.exists(), "{args} with {kind} wrote a file");
        return None;
    }
    Some(match std::fs::read_to_string(&out) {
        // `genesis initial-txin` writes no envelope.
        Ok(text) if text.ends_with("#0") => text,
        Ok(text) => serde_json::from_str::<Value>(&text).unwrap()["cborHex"]
            .as_str()
            .unwrap()
            .to_owned(),
        Err(_) => String::from_utf8(output.stdout).unwrap().trim().to_owned(),
    })
}

#[test]
fn every_option_takes_the_key_types_of_cardano_cli_and_no_other() {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/key_types/cardano-cli-11.7.json")).unwrap();
    let keys = recorded["keys"].as_object().unwrap();
    let commands = recorded["commands"].as_array().unwrap();
    assert_eq!((keys.len(), commands.len()), (44, 42));

    let dir = tempfile::tempdir().unwrap();
    for (kind, cbor_hex) in keys {
        let text = envelope(kind, cbor_hex.as_str().unwrap());
        std::fs::write(dir.path().join(kind), text).unwrap();
    }
    let cold = keys["StakePoolVerificationKey_ed25519"].as_str().unwrap();
    std::fs::write(
        dir.path().join("CTR"),
        envelope(
            "NodeOperationalCertificateIssueCounter",
            &format!("8207{cold}"),
        ),
    )
    .unwrap();
    std::fs::write(dir.path().join("TX"), envelope("TxUnsignedConway", TX_BODY)).unwrap();

    let wrong: Vec<String> = std::thread::scope(|scope| {
        let threads: Vec<_> = commands
            .iter()
            .map(|command| scope.spawn(|| compare(dir.path(), keys, command)))
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect()
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn compare(dir: &Path, keys: &serde_json::Map<String, Value>, command: &Value) -> Vec<String> {
    let name = command["command"].as_str().unwrap();
    let args = command["args"].as_str().unwrap();
    let accepted = command["accepted"].as_object().unwrap();
    assert!(!accepted.is_empty(), "{name}: cardano-cli took no key");
    // A run writes OUT and raises the number in CTR, and the commands run at the same time.
    let own_dir = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, own_dir.path().join(path.file_name().unwrap())).unwrap();
    }
    let counter = std::fs::read(dir.join("CTR")).unwrap();
    let mut wrong = Vec::new();
    for kind in keys.keys() {
        std::fs::write(own_dir.path().join("CTR"), &counter).unwrap();
        let ours = run(own_dir.path(), args, kind);
        let theirs = accepted
            .get(kind)
            .filter(|_| !unsupported(name, kind))
            .map(|output| output.as_str().unwrap().to_owned());
        let same = if output_differs(name) {
            ours.is_some() == theirs.is_some()
        } else {
            ours == theirs
        };
        if !same {
            wrong.push(format!("{name} with {kind}: {ours:?}, not {theirs:?}"));
        }
    }
    wrong
}

fn cli(dir: &Path, args: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args.split_whitespace())
        .current_dir(dir)
        .output()
        .unwrap()
}

/// The deposit goes back to a stake address; a payment address is as well-formed, and the ledger
/// has no use for it.
#[test]
fn a_deposit_is_returned_to_a_stake_address_only() {
    let addresses = [
        (
            "stake_test1urryy6kknt7fsjl2pqn9tuhsq53206cuds00m0qc5l85mpsx5g8qn",
            true,
        ),
        (
            "addr_test1vrryy6kknt7fsjl2pqn9tuhsq53206cuds00m0qc5l85mpsxuklhe",
            false,
        ),
        (
            "c6426ad69afc984bea082655f2f00522a7eb1c6c1efdbc18a7cf4d86",
            false,
        ),
    ];
    for (address, good) in addresses {
        let dir = tempfile::tempdir().unwrap();
        let output = cli(
            dir.path(),
            &format!(
                "governance action create-info --anchor-url https://a.b/c --anchor-data-hash {} \
                 --deposit 1 --return-addr {address} --out-file OUT",
                "22".repeat(32)
            ),
        );
        assert_eq!(output.status.success(), good, "{address}: {output:?}");
        assert_eq!(dir.path().join("OUT").exists(), good, "{address}");
    }
}

/// The keys that dugite-cli writes have the types that it reads.
#[test]
fn the_stake_keys_of_create_staked_can_be_used() {
    let dir = tempfile::tempdir().unwrap();
    let made = cli(
        dir.path(),
        "genesis create-staked --genesis-dir g --testnet-magic 42 --gen-genesis-keys 1 \
         --gen-utxo-keys 1 --gen-stake-delegs 1",
    );
    assert!(made.status.success(), "{made:?}");
    let mut used = 0;
    for folder in std::fs::read_dir(dir.path().join("g")).unwrap() {
        let folder = folder.unwrap().path();
        if !folder.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(folder).unwrap() {
            let path = file.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            if text.contains("StakeVerificationKey") {
                let args = format!(
                    "stake-address key-hash --stake-verification-key-file {}",
                    path.display()
                );
                let hashed = cli(dir.path(), &args);
                assert!(hashed.status.success(), "{hashed:?}");
                used += 1;
            }
        }
    }
    assert_eq!(used, 1);
}
