//! Which input gets which script, datum, redeemer and execution units, against the transactions that
//! cardano-cli 11.7.0.0 wrote for the same command line.

mod build_raw;

use build_raw::{build_raw, outputs};
use serde_json::Value;
use std::path::Path;

const PARAMS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/golden/tx-set-encoding/pp.json"
);
const TX_OUT: &str = "addr_test1vzpwq95z3xyum8vqndgdd9mdnmafh3djcxnc6jemlgdmswcve6tkw+1000000";

/// What cardano-cli takes and dugite-cli refuses.
const REFUSED_BY_US: [&str; 5] = [
    // cardano-cli gives options without an input to the next --tx-in, as for outputs
    "before",
    "before-two",
    "before-and-after",
    // the transaction has two redeemers for one input, and no node takes it
    "same-input-two-scripts",
    // a PlutusV3 script without a datum is not supported
    "v3-no-datum",
];

/// cardano-cli counts an input that is given twice in the index of the redeemer, but the body has it
/// once, so no node takes the transaction.
const WRONG_INDEX: &str = "same-input-key-then-script";

fn recorded(dir: &Path) -> Value {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/tx_ins/cardano-cli-11.7.json")).unwrap();
    for (name, content) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.join(name), content.to_string()).unwrap();
    }
    recorded
}

/// The arguments of a case. `(steps,mem)` becomes dugite-cli's `mem,steps`.
fn args(case: &Value) -> Vec<String> {
    let translate = |arg: &Value| {
        let arg = arg.as_str().unwrap();
        match arg.strip_prefix('(').and_then(|arg| arg.strip_suffix(')')) {
            Some(units) => {
                let (steps, mem) = units.split_once(',').unwrap();
                format!("{mem},{steps}")
            }
            None => arg.to_string(),
        }
    };
    case["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(translate)
        .collect()
}

/// The transaction as cardano-cli writes it, or the error.
fn build(dir: &Path, args: &[&str]) -> Result<String, String> {
    build_raw(dir, args)?;
    let tx: Value = serde_json::from_slice(&std::fs::read(dir.join("tx")).unwrap()).unwrap();
    let body = tx["cborHex"].as_str().unwrap();
    let witnesses = tx["plutusWitnessesCborHex"].as_str().unwrap_or("a0");
    Ok(format!("84{body}{witnesses}f5f6"))
}

#[test]
fn a_script_locks_the_input_that_cardano_cli_gives_it_to() {
    let dir = tempfile::tempdir().unwrap();
    let recorded = recorded(dir.path());
    let cases = recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 28);
    let (mut same, mut refused, mut refused_by_us) = (0, 0, 0);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let args = args(case);
        let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
        let collateral = format!("{}#0", "00".repeat(32));
        if !args.contains(&"--tx-in-collateral") {
            args.extend(["--tx-in-collateral", &collateral]);
        }
        args.extend([
            "--tx-out",
            TX_OUT,
            "--fee",
            "5",
            "--protocol-params-file",
            PARAMS,
        ]);
        let ours = build(dir.path(), &args);
        if REFUSED_BY_US.contains(&name) {
            assert!(case["tx"].is_string(), "{name}");
            assert!(ours.is_err(), "{name}: {ours:?}");
            refused_by_us += 1;
        } else if name == WRONG_INDEX {
            // the redeemer's key is [0, index]: one for the index 1, one for the only input
            assert!(case["tx"].as_str().unwrap().contains("a182000182"));
            assert!(ours.unwrap().contains("a182000082"));
        } else if name == "several-per-option" {
            // `--tx-in A B` is dugite-cli's own: the options belong to B
            assert!(case["tx"].is_null());
            assert!(ours.unwrap().contains("a182000182"));
        } else {
            assert_eq!(
                ours.as_deref().ok(),
                case["tx"].as_str(),
                "{name}: {ours:?}"
            );
            if ours.is_ok() {
                same += 1;
            } else {
                refused += 1;
            }
        }
    }
    assert_eq!((same, refused, refused_by_us), (12, 9, REFUSED_BY_US.len()));
}

#[test]
fn a_transaction_without_an_output_is_that_of_cardano_cli() {
    let dir = tempfile::tempdir().unwrap();
    let recorded = recorded(dir.path());
    let args = args(&recorded["without_tx_out"]);
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    let collateral = format!("{}#0", "00".repeat(32));
    args.extend(["--tx-in-collateral", &collateral, "--fee", "5"]);
    let ours = build(dir.path(), &args).unwrap();
    assert_eq!(ours, recorded["without_tx_out"]["tx"].as_str().unwrap());
    let cbor = hex::decode(ours).unwrap();
    assert_eq!(outputs(&cbor), "80");
}
