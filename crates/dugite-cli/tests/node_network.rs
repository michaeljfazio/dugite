//! The commands that talk to a node need its network: `--mainnet`, `--testnet-magic` or
//! `CARDANO_NODE_NETWORK_ID`, as in cardano-cli 11.7.0.0. Without any they took mainnet.

use std::path::Path;
use std::process::Command;

/// Run `dugite-cli <args>` with that value of the variable; the exit code and stderr.
fn run(dir: &Path, args: &[&str], variable: Option<&str>) -> (Option<i32>, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dugite-cli"));
    command.current_dir(dir).args(args);
    command.env_remove("CARDANO_NODE_NETWORK_ID");
    if let Some(value) = variable {
        command.env("CARDANO_NODE_NETWORK_ID", value);
    }
    let output = command.output().unwrap();
    assert!(output.stdout.is_empty(), "{args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stderr)
}

const NO_NODE: [&str; 2] = ["--socket-path", "no-node"];
const MISSING: &str = "Missing: (--mainnet | --testnet-magic NATURAL)";
const NOT_CONNECTED: &str = "Cannot connect to node socket";

#[test]
fn a_command_without_a_network_is_refused_before_it_connects() {
    let dir = tempfile::tempdir().unwrap();
    // `[body, witnesses, valid, metadata]`, all empty
    let tx = r#"{"type": "Tx ConwayEra", "description": "", "cborHex": "84a0a0f5f6"}"#;
    std::fs::write(dir.path().join("tx"), tx).unwrap();
    let input = format!("{}#0", "33".repeat(32));
    let address = "addr_test1vzpwq95z3xyum8vqndgdd9mdnmafh3djcxnc6jemlgdmswcve6tkw";
    let tx_out = format!("{address}+1000000");
    let commands: [&[&str]; 5] = [
        &["query", "tip"],
        &["query", "protocol-parameters"],
        &["query", "tx-mempool", "info"],
        &["transaction", "submit", "--tx-file", "tx"],
        &[
            "transaction",
            "build",
            "--tx-in",
            &input,
            "--tx-out",
            &tx_out,
            "--change-address",
            address,
            "--out-file",
            "body",
        ],
    ];
    for command in commands {
        let args = [command, &NO_NODE[..]].concat();
        let (code, stderr) = run(dir.path(), &args, None);
        assert_eq!(code, Some(1), "{command:?}: {stderr}");
        assert!(stderr.contains(MISSING), "{command:?}: {stderr}");
        let (code, stderr) = run(dir.path(), &args, Some("1"));
        assert_eq!(code, Some(1), "{command:?}: {stderr}");
        assert!(stderr.contains(NOT_CONNECTED), "{command:?}: {stderr}");
    }
}

#[test]
fn the_network_comes_from_an_option_or_the_variable() {
    let not_an_id = "It should be either 'mainnet' or a number.";
    let cases: [(&[&str], Option<&str>, &str); 9] = [
        (&["--mainnet"], None, NOT_CONNECTED),
        (&["--testnet-magic", "1"], None, NOT_CONNECTED),
        (&[], Some("mainnet"), NOT_CONNECTED),
        (&[], Some("1"), NOT_CONNECTED),
        (&[], Some(" 1"), NOT_CONNECTED),
        (&[], Some("Mainnet"), not_an_id),
        (&[], Some(""), not_an_id),
        // the option wins
        (&["--testnet-magic", "1"], Some("x"), NOT_CONNECTED),
        (
            &["--mainnet", "--testnet-magic", "1"],
            None,
            "cannot be used with",
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (options, variable, expected) in cases {
        let args = [&["query", "tip"][..], &NO_NODE, options].concat();
        let (code, stderr) = run(dir.path(), &args, variable);
        assert_ne!(code, Some(0), "{options:?} {variable:?}");
        assert!(
            stderr.contains(expected),
            "{options:?} {variable:?}: {stderr}"
        );
    }
}
