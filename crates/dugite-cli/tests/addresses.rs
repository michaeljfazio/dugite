//! Addresses given to the options, against what cardano-cli 11.7.0.0 took and wrote: every type of
//! address, wrong lengths, networks, prefixes and checksums, and Byron addresses.

mod build_raw;

use build_raw::{build_raw, outputs};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

const PARAMS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/golden/tx-set-encoding/pp.json"
);
const TX_OUT: &str = "addr_test1vzpwq95z3xyum8vqndgdd9mdnmafh3djcxnc6jemlgdmswcve6tkw+1000000";

/// Whether the command takes each address where cardano-cli did, which is `accepted` times.
/// `take` gets the recorded entry too.
fn compare(field: &str, accepted: usize, take: impl Fn(&Path, &str, &Value) -> bool) {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/addresses/cardano-cli-11.7.json")).unwrap();
    let addresses = recorded["addresses"].as_object().unwrap();
    assert_eq!(addresses.len(), 101);
    let mut count = 0;
    for (name, address) in addresses {
        let expected = match &address[field] {
            Value::Bool(taken) => *taken,
            text => text.is_string(),
        };
        let dir = tempfile::tempdir().unwrap();
        let text = address["text"].as_str().unwrap();
        assert_eq!(take(dir.path(), text, address), expected, "{field} {name}");
        count += usize::from(expected);
    }
    assert_eq!(count, accepted, "{field}");
}

/// False if the command refused the address. An error of another kind is `Err`.
fn run(dir: &Path, args: &[&str]) -> Result<bool, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    if output.status.success() {
        return Ok(true);
    }
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0, "{args:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    if error.contains("invalid address") {
        Ok(false)
    } else {
        Err(error)
    }
}

/// A command that needs a node takes the address if it fails on the socket.
fn run_without_node(dir: &Path, args: &[&str]) -> bool {
    let socket = ["--testnet-magic", "1", "--socket-path", "none"];
    match run(dir, &[args, &socket].concat()) {
        Ok(false) => false,
        // of the right kind, but on mainnet
        Err(error) if error.contains("is a mainnet stake address") => false,
        Err(error) if error.contains("connect") => true,
        other => panic!("{args:?}: {other:?}"),
    }
}

#[test]
fn an_output_takes_the_addresses_of_cardano_cli() {
    compare("tx-out", 35, |dir, text, recorded| {
        let tx_out = format!("{text}+1000000");
        match build_raw(dir, &["--tx-out", &tx_out, "--fee", "5"]) {
            Ok(cbor) => {
                assert_eq!(outputs(&cbor), recorded["output"].as_str().unwrap());
                true
            }
            Err(error) => {
                assert!(error.contains("invalid address"), "{error}");
                false
            }
        }
    });
}

#[test]
fn a_change_address_is_checked_before_anything_else() {
    compare("change", 34, |dir, text, _| {
        let args = ["--tx-out", TX_OUT, "--fee", "5", "--change-address", text];
        // A right address is refused as well: with --fee there is no change to calculate.
        let error = build_raw(dir, &args).unwrap_err();
        let is_wrong = error.contains("invalid address");
        assert!(is_wrong || error.contains("--change-address"), "{error}");
        !is_wrong
    });
    let input = format!("{}#0", "00".repeat(32));
    let args = [
        "transaction",
        "build",
        "--tx-in",
        &input,
        "--out-file",
        "tx",
    ];
    compare("change", 34, |dir, text, _| {
        run_without_node(dir, &[&args[..], &["--change-address", text]].concat())
    });
}

#[test]
fn a_withdrawal_takes_the_stake_addresses_of_cardano_cli() {
    compare("withdrawal", 5, |dir, text, recorded| {
        let withdrawal = format!("{text}+5");
        let args = [
            "--tx-out",
            TX_OUT,
            "--fee",
            "5",
            "--withdrawal",
            &withdrawal,
        ];
        match build_raw(dir, &args) {
            Ok(cbor) => {
                let base16 = recorded["base16"].as_str().unwrap();
                assert!(hex::encode(cbor).ends_with(&format!("05a1581d{base16}05")));
                true
            }
            Err(error) => {
                assert!(error.contains("invalid address"), "{error}");
                false
            }
        }
    });
}

#[test]
fn a_stake_address_option_takes_those_of_cardano_cli() {
    let zeros = "00".repeat(32);
    compare("return", 5, |dir, text, _| {
        let args = "governance action create-info --anchor-url https://a.b --deposit 1 --out-file \
                    out --anchor-data-hash";
        let mut args: Vec<&str> = args.split_whitespace().collect();
        args.extend([&zeros, "--return-addr", text]);
        run(dir, &args).unwrap()
    });
    compare("stake-reg", 5, |dir, text, _| {
        let args = "stake-address registration-and-delegation-certificate --out-file out \
                    --key-reg-deposit-amt 1 --stake-pool-id";
        let mut args: Vec<&str> = args.split_whitespace().collect();
        args.extend([&zeros[..56], "--stake-address", text]);
        run(dir, &args).unwrap()
    });
    compare("query-stake", 3, |dir, text, _| {
        run_without_node(dir, &["query", "stake-address-info", "--address", text])
    });
}

#[test]
fn the_other_commands_take_the_addresses_of_cardano_cli() {
    compare("base16", 39, |dir, text, _| {
        run(dir, &["address", "info", "--address", text]).unwrap()
    });
    compare("query-utxo", 34, |dir, text, _| {
        run_without_node(dir, &["query", "utxo", "--address", text])
    });
    compare("min-utxo", 19, |dir, text, _| {
        let tx_out = format!("{text}+1000000");
        let command = ["transaction", "calculate-min-required-utxo"];
        let args = ["--protocol-params-file", PARAMS, "--tx-out", &tx_out];
        run(
            dir,
            &[command, [args[0], args[1]], [args[2], args[3]]].concat(),
        )
        .unwrap()
    });
}
