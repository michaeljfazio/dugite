//! Every option that reads a key file, with a key of every type, against what cardano-cli 11.7.0.0
//! did with the same files: `fixtures/key_types/cardano-cli-11.7.json`.
//!
//! In the arguments `KEY` is the file under test, `OUT` the output file, `CTR` an issue counter of
//! the cold key, `TX` a transaction that nobody has signed, `SUB` such a sub-transaction; a key type stands for the file with a key of that type.
//!
//! `texts` are keys without an envelope: in bech32, named by their prefix, and in hex.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The transaction that cardano-cli signed.
const TX: &str =
    "84a300d901028182582033333333333333333333333333333333333333333333333333333333333333330001800201a0f5f6";

/// The sub-transaction of `cardano-cli dijkstra sub-transaction build-raw` with one input.
const SUB: &str =
    "83a200d90102818258203333333333333333333333333333333333333333333333333333333333333333000180a0f6";

/// Commands that sign, or derive the public key of a signing key.
const SIGNS: [&str; 6] = [
    "key verification-key",
    "issue-op-cert cold",
    "transaction sign",
    "transaction witness",
    "sub-transaction sign",
    "sub-transaction witness",
];

/// Keys that cardano-cli can sign with, or derive the public key of, and dugite-cli cannot; and
/// Byron keys, of which cardano-cli makes a Byron address.
fn unsupported(command: &str, kind: &str) -> bool {
    let byron_address = command.starts_with("address ") && kind.contains("Byron");
    let signature = SIGNS.contains(&command)
        && ["Extended", "Byron", "Kes", "Vrf"]
            .iter()
            .any(|part| kind.contains(part));
    // `key verification-key` takes the KES and VRF keys.
    let derived =
        command == "key verification-key" && ["Kes", "Vrf"].iter().any(|k| kind.starts_with(k));
    byron_address || (signature && !derived)
}

/// The same for a file with the key as text: an extended signing key, which cardano-cli takes.
fn unsupported_text(command: &str, name: &str) -> bool {
    SIGNS.contains(&command) && ["addr_xsk", "stake_xsk", "pool_xsk"].contains(&name)
}

/// The output is a different one for a reason that has nothing to do with the key.
fn output_differs(command: &str) -> bool {
    // The owners are a tagged set in cardano-cli's.
    command.starts_with("pool registration")
}

fn envelope(kind: &str, cbor_hex: &str) -> String {
    serde_json::json!({"type": kind, "description": "", "cborHex": cbor_hex}).to_string()
}

/// What the command printed, or the CBOR that it wrote. `None` if it refused the key, for the
/// `reason`, which is part of the message.
fn run(
    dir: &Path,
    args: &str,
    kind: &str,
    certificate: Option<&str>,
    reason: &str,
) -> Option<String> {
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
            stderr.contains(reason),
            "{args} with {kind}: refused, but not for \"{reason}\": {stderr}"
        );
        assert_no_key(dir, kind, &stderr);
        assert!(!out.exists(), "{args} with {kind} wrote a file");
        return None;
    }
    Some(match std::fs::read_to_string(&out) {
        // `genesis initial-txin` writes no envelope.
        Ok(text) if text.ends_with("#0") => text,
        Ok(text) => {
            let envelope: Value = serde_json::from_str(&text).unwrap();
            let cbor_hex = envelope["cborHex"].as_str().unwrap();
            if let Some(description) = certificate {
                let theirs = format!(
                    "{{\n    \"type\": \"Certificate\",\n    \"description\": \"{description}\",\n    \
                     \"cborHex\": \"{cbor_hex}\"\n}}\n"
                );
                assert_eq!(text, theirs, "{args}");
            }
            cbor_hex.to_owned()
        }
        Err(_) => String::from_utf8(output.stdout).unwrap().trim().to_owned(),
    })
}

/// No 12 characters of the key are in the message. The prefix may be.
fn assert_no_key(dir: &Path, name: &str, message: &str) {
    let text = std::fs::read_to_string(dir.join(name)).unwrap();
    let key = match serde_json::from_str::<Value>(&text) {
        Ok(envelope) if envelope.is_object() => envelope["cborHex"].as_str().unwrap().to_owned(),
        _ if name.starts_with("hex-") => text,
        // bech32: the last 1 ends the prefix
        _ => text.rsplit('1').next().unwrap().to_owned(),
    };
    assert!(key.len() > 50, "{name}");
    for start in 0..=key.len() - 12 {
        assert!(
            !message.contains(&key[start..start + 12]),
            "{name}: the message has a part of the key"
        );
    }
}

#[test]
fn every_option_takes_the_key_types_of_cardano_cli_and_no_other() {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/key_types/cardano-cli-11.7.json")).unwrap();
    let keys = recorded["keys"].as_object().unwrap();
    let commands = recorded["commands"].as_array().unwrap();
    let texts = recorded["texts"].as_object().unwrap();
    assert_eq!((keys.len(), texts.len(), commands.len()), (44, 30, 47));

    let dir = tempfile::tempdir().unwrap();
    for (kind, cbor_hex) in keys {
        let text = envelope(kind, cbor_hex.as_str().unwrap());
        std::fs::write(dir.path().join(kind), text).unwrap();
    }
    for (name, text) in texts {
        std::fs::write(dir.path().join(name), text.as_str().unwrap()).unwrap();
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
    std::fs::write(dir.path().join("TX"), envelope("Tx ConwayEra", TX)).unwrap();
    let sub = envelope("Unwitnessed SubTx DijkstraEra", SUB);
    std::fs::write(dir.path().join("SUB"), sub).unwrap();

    let wrong: Vec<String> = std::thread::scope(|scope| {
        let threads: Vec<_> = commands
            .iter()
            .map(|command| scope.spawn(|| compare(dir.path(), keys, texts, command)))
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect()
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

type Map = serde_json::Map<String, Value>;

fn compare(dir: &Path, keys: &Map, texts: &Map, command: &Value) -> Vec<String> {
    let name = command["command"].as_str().unwrap();
    let args = command["args"].as_str().unwrap();
    let accepted = command["accepted"].as_object().unwrap();
    let accepted_texts = command["accepted_texts"].as_object().unwrap();
    assert!(!accepted.is_empty(), "{name}: cardano-cli took no key");
    // A run writes OUT and raises the number in CTR, and the commands run at the same time.
    let own_dir = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, own_dir.path().join(path.file_name().unwrap())).unwrap();
    }
    let counter = std::fs::read(dir.join("CTR")).unwrap();
    let mut wrong = Vec::new();
    for kind in keys.keys().chain(texts.keys()) {
        std::fs::write(own_dir.path().join("CTR"), &counter).unwrap();
        let reason = if name.starts_with("sub-transaction")
            && kind == "PaymentSigningKeyByron_ed25519_bip32"
        {
            "Byron (bootstrap) witnesses are not supported"
        } else if keys.contains_key(kind) {
            "TextEnvelope type error"
        } else if accepted_texts.is_empty() {
            "not a key envelope"
        } else {
            "the file has no key as text that this option takes"
        };
        let certificate = command["certificate"].as_str();
        let ours = run(own_dir.path(), args, kind, certificate, reason);
        let theirs = accepted
            .get(kind)
            .or_else(|| accepted_texts.get(kind))
            .map(|output| output.as_str().unwrap().to_owned());
        // What dugite-cli refuses and cardano-cli takes
        let theirs = if texts.contains_key(kind) && unsupported_text(name, kind) {
            assert!(theirs.is_some() || name == "issue-op-cert cold", "{name}");
            None
        } else {
            theirs.filter(|_| !unsupported(name, kind))
        };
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
