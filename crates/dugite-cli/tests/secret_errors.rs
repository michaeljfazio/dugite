//! An error about a key file never repeats what is in it: people put errors into logs and tickets.

use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

/// Stands for a signing key. No key: the bytes are the text "not a real key, only a dummy of it".
const DUMMY: &str = "6e6f742061207265616c206b65792c206f6e6c7920612064756d6d79206f6620";

/// Commands that read a secret file and are not in the list of `key_types.rs`. `KEY` is the file.
const MORE: &[&str] = &[
    "node issue-op-cert --kes-verification-key-file KesVerificationKey_ed25519_kes_2^6 \
     --cold-signing-key-file StakePoolSigningKey_ed25519 \
     --operational-certificate-issue-counter-file KEY --kes-period 1 --out-file OUT",
    "byron key signing-key-address --mainnet --secret KEY",
    "byron key signing-key-public --secret KEY",
    "byron key migrate-delegate-key-from --from KEY --to OUT",
    "byron key convert-byron-key --byron-signing-key-file KEY --out-file OUT",
    "key convert-byron-key --byron-payment-key-type --byron-signing-key-file KEY --out-file OUT",
    "key verification-key-hash --verification-key-file KEY",
    "query leadership-schedule --socket-path none --testnet-magic 1 --genesis none \
     --stake-pool-id 11111111111111111111111111111111111111111111111111111111 \
     --vrf-signing-key-file KEY --current",
];

/// Files that somebody can make out of a signing key by mistake, each with an envelope type that
/// the command takes, so that the reader gets to the key.
fn broken(kind: &str) -> Vec<(&'static str, String)> {
    let envelope = |cbor_hex: Value| json!({"type": kind, "description": "", "cborHex": cbor_hex});
    vec![
        ("a JSON string", json!(format!("5820{DUMMY}")).to_string()),
        ("a list", json!([DUMMY]).to_string()),
        ("cborHex is a list", envelope(json!([DUMMY])).to_string()),
        (
            "cborHex is an object",
            envelope(json!({ DUMMY: DUMMY })).to_string(),
        ),
        (
            "the type is missing",
            json!({"description": DUMMY, "cborHex": DUMMY}).to_string(),
        ),
        (
            "not hex",
            envelope(json!(format!("5820{DUMMY}~~"))).to_string(),
        ),
        ("no CBOR header", envelope(json!(DUMMY)).to_string()),
        (
            "one byte too many",
            envelope(json!(format!("5820{DUMMY}00"))).to_string(),
        ),
        (
            "cut off",
            format!("{{\"type\":\"{kind}\",\"cborHex\":\"5820{DUMMY}"),
        ),
        ("text", format!("key: {DUMMY}")),
        ("bech32", format!("ed25519e_sk1{DUMMY}")),
    ]
}

fn check(dir: &Path, args: &str, kind: &str) -> usize {
    let broken = broken(kind);
    for (name, text) in &broken {
        std::fs::write(dir.join("KEY"), text).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(args.split_whitespace())
            .current_dir(dir)
            .output()
            .unwrap();
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8(said).unwrap();
        assert!(!output.status.success(), "{args}, {name}: {said}");
        for part in [&DUMMY[..8], &DUMMY[28..36], &DUMMY[56..]] {
            assert!(!said.contains(part), "{args}, {name}: {said}");
        }
        assert!(!said.contains('~'), "{args}, {name}: {said}");
        // the reader got to the file, and past its type
        assert!(said.contains("KEY"), "{args}, {name}: {said}");
        assert!(!said.contains("type error"), "{args}, {name}: {said}");
        assert_eq!(
            *name == "not hex",
            said.contains("not hex"),
            "{args}: {said}"
        );
        assert!(!dir.join("OUT").exists(), "{args}, {name}");
    }
    broken.len()
}

#[test]
fn no_error_repeats_a_key_file() {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/key_types/cardano-cli-11.7.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, kind: &str, cbor_hex: &str| {
        let text = json!({"type": kind, "description": "", "cborHex": cbor_hex});
        std::fs::write(dir.path().join(name), text.to_string()).unwrap();
    };
    for (kind, cbor_hex) in recorded["keys"].as_object().unwrap() {
        write(kind, kind, cbor_hex.as_str().unwrap());
    }
    // cardano-cli signed it, see `key_types.rs`.
    let tx = "84a300d901028182582033333333333333333333333333333333333333333333333333333333333333330001800201a0f5f6";
    write("TX", "Tx ConwayEra", tx);
    // `SUB` of `key_types.rs`: `sub-transaction witness` reads it before the key, as cardano-cli.
    let sub = "83a200d90102818258203333333333333333333333333333333333333333333333333333333333333333000180a0f6";
    write("SUB", "Unwitnessed SubTx DijkstraEra", sub);
    let cold = &recorded["keys"]["StakePoolVerificationKey_ed25519"];
    let counter = format!("8207{}", cold.as_str().unwrap());
    write("CTR", "NodeOperationalCertificateIssueCounter", &counter);

    let mut runs = 0;
    for command in recorded["commands"].as_array().unwrap() {
        // cardano-cli's list; dugite-cli refuses extended and Byron keys in some commands
        let kinds: Vec<_> = command["accepted"].as_object().unwrap().keys().collect();
        let plain = |kind: &&&String| !kind.contains("xtended") && !kind.contains("Byron");
        let kind = kinds.iter().find(plain).unwrap_or(&kinds[0]);
        runs += check(dir.path(), command["args"].as_str().unwrap(), kind);
    }
    for args in MORE {
        let kind = match args {
            _ if args.contains("issue-op-cert") => "NodeOperationalCertificateIssueCounter",
            _ if args.contains("yron") => "PaymentSigningKeyByron_ed25519_bip32",
            _ if args.contains("leadership") => "VrfSigningKey_PraosVRF",
            _ => "PaymentVerificationKeyShelley_ed25519",
        };
        runs += check(dir.path(), args, kind);
    }
    assert_eq!(runs, (47 + 8) * 11);
}
