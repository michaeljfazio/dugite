//! No control character of a file, or of an error that quotes one, reaches the terminal.
//! `query_n2c_commands.rs` has the texts that a node sends.

use std::path::Path;
use std::process::{Command, Output};

/// An escape sequence with ESC, and one with U+009B.
const TEXT: &str = "a\u{1b}[2J\u{9b}31m\u{7}b";

/// As it is printed in plain text.
const ESCAPED: &str = r"a\u{1b}[2J\u{9b}31m\u{7}b";

fn cli(args: &[&str], file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args)
        .arg(file)
        .output()
        .unwrap()
}

/// What was printed, if it is safe.
fn safe(printed: &[u8]) -> String {
    let printed = String::from_utf8(printed.to_vec()).unwrap();
    let unsafe_ = |c: char| c.is_control() && c != '\n';
    assert!(!printed.contains(unsafe_), "{printed:?}");
    printed
}

fn cbor_text(text: &str) -> Vec<u8> {
    minicbor::to_vec(text).unwrap()
}

#[test]
fn text_view_escapes_the_texts_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("envelope");
    // The second line looks like one of the command.
    let text = format!("{TEXT}\nHash: 00");
    let cbor = hex::encode(cbor_text(&text));
    let envelope = serde_json::json!({"type": text, "description": text, "cborHex": cbor});
    std::fs::write(&file, envelope.to_string()).unwrap();
    let output = cli(&["text-view", "decode-cbor", "--file"], &file);
    assert!(output.status.success(), "{output:?}");
    let printed = safe(&output.stdout);
    let escaped = format!(r"{ESCAPED}\u{{a}}Hash: 00");
    assert_eq!(printed.matches(&escaped).count(), 3, "{printed}");
    let hashes = printed.lines().filter(|line| line.starts_with("Hash: "));
    assert_eq!(hashes.count(), 1, "{printed}");
}

#[test]
fn an_action_and_a_vote_are_shown_as_safe_json() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("action");
    // [deposit, return address, InfoAction, [url, hash]]
    let anchor = [&[0x82][..], &cbor_text(TEXT), &[0x58, 32], &[7; 32]].concat();
    let action = [
        &[0x84, 1, 0x58, 29, 0xe0][..],
        &[1; 28],
        &[0x81, 6],
        &anchor,
    ]
    .concat();
    let envelope = serde_json::json!({"type": "Governance proposal", "description": "", "cborHex": hex::encode(action)});
    std::fs::write(&file, envelope.to_string()).unwrap();
    let view = ["governance", "action", "view", "--action-file"];
    let output = cli(&view, &file);
    assert!(output.status.success(), "{output:?}");
    let shown: serde_json::Value = serde_json::from_str(&safe(&output.stdout)).unwrap();
    assert_eq!(shown["anchor"]["url"], TEXT);

    // {voter: {action: [yes, anchor]}}
    let vote = [
        &[0xa1, 0x82, 2, 0x58, 28][..],
        &[1; 28],
        &[0xa1, 0x82, 0x58, 32],
        &[2; 32],
        &[0, 0x82, 1],
        &anchor,
    ]
    .concat();
    let envelope = serde_json::json!({"type": "Governance voting procedures", "description": "", "cborHex": hex::encode(vote)});
    std::fs::write(&file, envelope.to_string()).unwrap();
    let output = cli(&["governance", "vote", "view", "--vote-file"], &file);
    assert!(output.status.success(), "{output:?}");
    let printed = safe(&output.stdout);
    serde_json::from_str::<serde_json::Value>(&printed).unwrap();
    assert!(printed.contains(r"\u001b[2J\u009b31m"), "{printed}");
}

#[test]
fn an_error_escapes_what_it_quotes_and_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    // The name of the file is in the error.
    let file = dir.path().join(TEXT);
    std::fs::write(&file, r#"{"type": "x"}"#).unwrap();
    let output = cli(&["text-view", "decode-cbor", "--file"], &file);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = safe(&output.stderr);
    assert!(error.starts_with("Error: Missing cborHex in "), "{error}");
    assert!(error.contains(ESCAPED), "{error}");
}

#[test]
fn verifying_a_node_config_escapes_its_texts() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    let config = serde_json::json!({
        "ShelleyGenesisFile": TEXT, "ShelleyGenesisHash": TEXT,
        "AlonzoGenesisFile": "genesis", "AlonzoGenesisHash": TEXT,
    });
    std::fs::write(&file, config.to_string()).unwrap();
    std::fs::write(dir.path().join("genesis"), "{}").unwrap();
    let args = [
        "debug",
        "check-node-configuration",
        "--node-configuration-file",
    ];
    let output = cli(&args, &file);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    safe(&output.stderr);
    let printed = safe(&output.stdout);
    assert!(printed.contains("could not read"), "{printed}");
    assert!(printed.contains("hash mismatch"), "{printed}");
}

/// The escapes are for what is printed. Metadata goes into the transaction, and an anchor into its
/// hash, with the characters as they are.
#[test]
fn what_is_hashed_or_signed_keeps_its_characters() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("metadata.json");
    for json in [
        serde_json::json!({ "674": TEXT }).to_string(),
        r#"{"674": "a\u001b[2J\u009b31m\u0007b"}"#.to_string(),
    ] {
        std::fs::write(&file, &json).unwrap();
        let body = dir.path().join("tx.raw");
        let tx_in = format!("{}#0", "11".repeat(32));
        let args = ["transaction", "build-raw", "--tx-in", &tx_in, "--fee", "1"];
        let args = [&args[..], &["--out-file", body.to_str().unwrap()]].concat();
        let args = [&args[..], &["--metadata-json-file"]].concat();
        let output = cli(&args, &file);
        assert!(output.status.success(), "{output:?}");
        let body: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&body).unwrap()).unwrap();
        // The tag 259, and {0: {674: TEXT}}
        let head = hex::decode("d90103a100a11902a2").unwrap();
        let metadata = [head, cbor_text(TEXT)].concat();
        let cbor = hex::decode(body["cborHex"].as_str().unwrap()).unwrap();
        assert!(cbor.ends_with(&metadata), "{body}");
        let hash = dugite_primitives::hash::blake2b_256(&metadata);
        let named = cbor.windows(32).any(|bytes| bytes == hash.as_bytes());
        assert!(named, "{body}");

        for option in ["--file-text", "--file-binary"] {
            let output = cli(&["hash", "anchor-data", option], &file);
            assert!(output.status.success(), "{output:?}");
            let hash = dugite_primitives::hash::blake2b_256(json.as_bytes());
            assert_eq!(safe(&output.stdout).trim(), hash.to_hex(), "{option}");
        }
    }
}
