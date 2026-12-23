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

/// `transaction submit` took `node.sock` in the current folder without `--socket-path`, and
/// `build` did not calculate the fee.
#[test]
fn the_socket_comes_from_an_option_or_the_variable() {
    let dir = tempfile::tempdir().unwrap();
    let tx = r#"{"type": "Tx ConwayEra", "description": "", "cborHex": "84a0a0f5f6"}"#;
    std::fs::write(dir.path().join("tx"), tx).unwrap();
    let input = format!("{}#0", "33".repeat(32));
    let address = "addr_test1vzpwq95z3xyum8vqndgdd9mdnmafh3djcxnc6jemlgdmswcve6tkw";
    let tx_out = format!("{address}+1000000");
    let run = |command: &str, options: &[&str], variable: Option<&str>| {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_dugite-cli"));
        cli.args(["transaction", command, "--testnet-magic", "1"]);
        match command {
            "submit" => cli.args(["--tx-file", "tx"]),
            _ => cli
                .args(["--tx-in", &input, "--tx-out", &tx_out])
                .args(["--out-file", "body"]),
        };
        cli.args(options).current_dir(dir.path());
        cli.env_remove("CARDANO_NODE_SOCKET_PATH");
        if let Some(value) = variable {
            cli.env("CARDANO_NODE_SOCKET_PATH", value);
        }
        let output = cli.output().unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        (output.status.success(), error)
    };
    let change = ["--change-address", address];
    for (command, options) in [("submit", &[][..]), ("build", &change[..])] {
        let (_, error) = run(command, options, Some("no-node"));
        assert!(error.contains(NOT_CONNECTED), "{command}: {error}");
        let (_, error) = run(command, options, None);
        assert!(error.contains("CARDANO_NODE_SOCKET_PATH"), "{error}");
        assert!(!error.contains(NOT_CONNECTED), "{command}: {error}");
    }
    // With a fee nothing is asked of the node, and `build-raw` never asks it.
    let (built, error) = run("build", &["--fee", "5"], Some("no-node"));
    assert!(built, "{error}");
    let (_, error) = run("build-raw", &[], Some("no-node"));
    assert!(error.contains("--fee is required"), "{error}");
}

/// The queries took `node.sock` in the current folder. cardano-cli 11.7.0.0 says
/// `Missing:  --socket-path SOCKET_PATH`. One query for each way to the node: at the chosen tip, at
/// the immutable tip, and without a choice.
#[test]
fn a_query_takes_the_socket_from_an_option_or_the_variable() {
    let dir = tempfile::tempdir().unwrap();
    let queries: [&[&str]; 5] = [
        &["tip"],
        &["tip", "--immutable-tip"],
        &["pool-state", "--all-stake-pools"],
        &["protocol-parameters"],
        &["tx-mempool", "info"],
    ];
    for query in queries {
        let run = |options: &[&str], variable: Option<&str>| {
            let mut cli = Command::new(env!("CARGO_BIN_EXE_dugite-cli"));
            cli.arg("query").args(query).args(options);
            cli.current_dir(dir.path());
            cli.env_remove("CARDANO_NODE_NETWORK_ID");
            cli.env_remove("CARDANO_NODE_SOCKET_PATH");
            if let Some(value) = variable {
                cli.env("CARDANO_NODE_SOCKET_PATH", value);
            }
            let output = cli.output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{query:?}");
            String::from_utf8(output.stderr).unwrap()
        };
        let network = ["--testnet-magic", "1"];
        let error = run(&network, None);
        assert!(
            error.contains("Missing: --socket-path"),
            "{query:?}: {error}"
        );
        let error = run(&network, Some("of-the-variable"));
        assert!(
            error.contains(NOT_CONNECTED) && error.contains("of-the-variable"),
            "{query:?}: {error}"
        );
        let both = [&network[..], &["--socket-path", "of-the-option"]].concat();
        let error = run(&both, Some("of-the-variable"));
        assert!(
            error.contains(NOT_CONNECTED) && error.contains("of-the-option"),
            "{query:?}: {error}"
        );
        // Without a network and a socket the network is named, as before.
        let error = run(&[], None);
        assert!(error.contains(MISSING), "{query:?}: {error}");
    }
}

/// Something listens at the path of the variable, and nothing connects to it.
#[test]
fn the_socket_option_overrides_the_variable() {
    let dir = tempfile::tempdir().unwrap();
    let tx = r#"{"type": "Tx ConwayEra", "description": "", "cborHex": "84a0a0f5f6"}"#;
    std::fs::write(dir.path().join("tx"), tx).unwrap();
    let node = std::os::unix::net::UnixListener::bind(dir.path().join("node")).unwrap();
    node.set_nonblocking(true).unwrap();
    let submit = |option: &str, variable: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(["transaction", "submit", "--tx-file", "tx"])
            .args(["--testnet-magic", "1", "--socket-path", option])
            .env("CARDANO_NODE_SOCKET_PATH", variable)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
    };
    submit("no-node", "node");
    assert!(node.accept().is_err(), "the variable was used");
}
