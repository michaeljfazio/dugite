//! Command lines of `transaction build-raw` that dugite-cli takes as they are for cardano-cli
//! 11.7.0.0, against the transactions that it wrote: `fixtures/tx_args/cardano-cli-11.7.json`.
//! `tx` is `null` where it refused the command line, and dugite-cli refuses the same.

mod build_raw;

use build_raw::{build_raw, outputs};
use serde_json::Value;

const PARAMS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/golden/tx-set-encoding/pp.json"
);

#[test]
fn the_same_command_line_gives_the_same_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/tx_args/cardano-cli-11.7.json")).unwrap();
    for (name, content) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), content.to_string()).unwrap();
    }
    let cases = recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 95);
    let (mut refused, mut wrong) = (0, Vec::new());
    for case in cases {
        let mut args: Vec<&str> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        args.extend(["--protocol-params-file", PARAMS]);
        let ours = build_raw(dir.path(), &args).map(|body| {
            assert!(!outputs(&body).is_empty());
            let tx = std::fs::read(dir.path().join("tx")).unwrap();
            let tx: Value = serde_json::from_slice(&tx).unwrap();
            let witnesses = tx["plutusWitnessesCborHex"].as_str().unwrap_or("a0");
            format!("84{}{witnesses}f5f6", hex::encode(body))
        });
        refused += usize::from(ours.is_err());
        if ours.as_deref().ok() != case["tx"].as_str() {
            wrong.push(format!("{}: {ours:?}\n  not {}", case["name"], case["tx"]));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(refused, 39);

    // cardano-cli's `--mint` has another form, and a minting script in the witnesses.
    let mints = recorded["mint"].as_array().unwrap();
    assert_eq!(mints.len(), 5);
    for case in mints {
        let args: Vec<&str> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        let body = build_raw(dir.path(), &args).unwrap();
        assert_eq!(hex::encode(body), case["body"], "mint {}", case["name"]);
    }
}

/// The types that cardano-cli 11.7.0.0 gives the files of a witness and of a signed transaction.
#[test]
fn a_witness_and_an_assembled_transaction_have_the_types_of_cardano_cli() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {error}");
    };
    let kind = |file: &str| -> String {
        let file = std::fs::read(dir.path().join(file)).unwrap();
        let envelope: Value = serde_json::from_slice(&file).unwrap();
        envelope["type"].as_str().unwrap().into()
    };
    build_raw(dir.path(), &["--fee", "5"]).unwrap();
    run(&[
        "address",
        "key-gen",
        "--verification-key-file",
        "vkey",
        "--signing-key-file",
        "skey",
    ]);
    run(&[
        "transaction",
        "witness",
        "--tx-body-file",
        "tx",
        "--signing-key-file",
        "skey",
        "--out-file",
        "witness",
    ]);
    assert_eq!(kind("witness"), "TxWitness ConwayEra");
    run(&[
        "transaction",
        "assemble",
        "--tx-body-file",
        "tx",
        "--witness-file",
        "witness",
        "--out-file",
        "signed",
    ]);
    assert_eq!(kind("signed"), "Tx ConwayEra");
}

/// The option used to write the transaction and then fail, or to write an empty list of costs
/// with exit code 0. Until dugite-cli computes the costs, it refuses the option and writes
/// neither file, with and without a node.
#[test]
fn script_costs_are_refused_before_any_file_is_written() {
    let input = format!("{}#0", "33".repeat(32));
    let output = "addr_test1vzpwq95z3xyum8vqndgdd9mdnmafh3djcxnc6jemlgdmswcve6tkw+1000000";
    let common = ["--tx-in", &input, "--tx-out", output, "--fee", "200000"];
    let common = [&common[..], &["--out-file", "tx"]].concat();
    for command in ["build", "build-raw"] {
        for more in [&[][..], &["--socket-path", "node.socket"]] {
            let dir = tempfile::tempdir().unwrap();
            let run = |costs: &[&str]| {
                std::process::Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
                    .args(["transaction", command])
                    .args(&common)
                    .args(more)
                    .args(costs)
                    .current_dir(dir.path())
                    .output()
                    .unwrap()
            };
            let refused = run(&["--calculate-plutus-script-cost", "costs"]);
            let stderr = String::from_utf8_lossy(&refused.stderr);
            assert_eq!(
                refused.status.code(),
                Some(1),
                "{command} {more:?}: {stderr}"
            );
            assert!(
                stderr.contains("--calculate-plutus-script-cost"),
                "{stderr}"
            );
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
            // The same command line without the option is taken.
            let taken = run(&[]);
            let stderr = String::from_utf8_lossy(&taken.stderr);
            assert!(taken.status.success(), "{command} {more:?}: {stderr}");
            assert!(dir.path().join("tx").exists());
        }
    }
}
