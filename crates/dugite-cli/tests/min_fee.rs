//! `transaction calculate-min-fee` against the fees of cardano-cli 11.7.0.0:
//! `fixtures/min_fee/cardano-cli-11.7.json`. The transactions are cardano-cli's: a plain one with a
//! small and a large fee in it, one with a Plutus script, one with metadata, and a signed one. The
//! others have the plain one's body and a witness set made by hand: several redeemers, and lists with
//! and without a tag, of open and of fixed length, of up to 24 elements.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// A folder with the parameters in `pp` and the transactions under their names.
fn files() -> (tempfile::TempDir, Value) {
    let text = include_str!("fixtures/min_fee/cardano-cli-11.7.json");
    let recorded: Value = serde_json::from_str(text).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pp"), recorded["parameters"].to_string()).unwrap();
    for (name, transaction) in recorded["transactions"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), transaction.to_string()).unwrap();
    }
    (dir, recorded)
}

/// What was printed, or the error.
fn min_fee(dir: &Path, args: &str) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(["transaction", "calculate-min-fee"])
        .args(["--protocol-params-file", "pp"])
        .args(args.split(' '))
        .current_dir(dir)
        .output()
        .unwrap();
    match output.status.success() {
        true => Ok(String::from_utf8(output.stdout).unwrap()),
        false => Err(String::from_utf8(output.stderr).unwrap()),
    }
}

#[test]
fn the_fee_is_that_of_cardano_cli() {
    let (dir, recorded) = files();
    let fees = recorded["fees"].as_array().unwrap();
    assert_eq!(fees.len(), 189);
    let mut wrong = Vec::new();
    for row in fees {
        let (name, fee) = (row[0].as_str().unwrap(), row[4].as_u64().unwrap());
        let args = format!(
            "--tx-body-file {name} --witness-count {} --byron-witness-count {} \
             --reference-script-size {}",
            row[1], row[2], row[3]
        );
        let ours = min_fee(dir.path(), &args);
        if ours != Ok(format!("{{\n    \"fee\": {fee}\n}}\n")) {
            wrong.push(format!("{args}: {ours:?}, not {fee}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_fee_is_printed_as_in_cardano_cli() {
    let (dir, _) = files();
    let args = "--tx-body-file b1 --witness-count 1";
    for (option, printed, written) in [
        ("--output-text", "164005 Lovelace\n", "164005 Lovelace"),
        ("--output-yaml", "fee: 164005\n\n", "fee: 164005\n"),
        (
            "--output-json",
            "{\n    \"fee\": 164005\n}\n",
            "{\n    \"fee\": 164005\n}",
        ),
    ] {
        let args = format!("{args} {option}");
        assert_eq!(min_fee(dir.path(), &args), Ok(printed.to_owned()));
        assert!(min_fee(dir.path(), &format!("{args} --out-file OUT")).is_ok());
        let file = std::fs::read_to_string(dir.path().join("OUT")).unwrap();
        assert_eq!(file, written);
    }
}

#[test]
fn no_parameter_has_a_default() {
    let (dir, recorded) = files();
    let args = "--tx-body-file b1 --witness-count 1";
    for name in [
        "txFeePerByte",
        "txFeeFixed",
        "utxoCostPerByte",
        "executionUnitPrices",
        "minFeeRefScriptCostPerByte",
    ] {
        let mut parameters = recorded["parameters"].clone();
        assert!(parameters.as_object_mut().unwrap().remove(name).is_some());
        std::fs::write(dir.path().join("pp"), parameters.to_string()).unwrap();
        let error = min_fee(dir.path(), args).unwrap_err();
        assert!(error.contains(name), "{error}");
    }
}

/// cardano-cli wants Dijkstra's parameters for a Dijkstra transaction and refuses the older eras.
#[test]
fn only_a_conway_transaction_has_a_fee() {
    let (dir, recorded) = files();
    let mut transaction = recorded["transactions"]["b1"].clone();
    let mut fee = |file_type: Value| {
        transaction["type"] = file_type;
        std::fs::write(dir.path().join("t"), transaction.to_string()).unwrap();
        min_fee(dir.path(), "--tx-body-file t --witness-count 1")
    };
    for right in ["Tx", "Unwitnessed Tx", "Witnessed Tx"] {
        let printed = fee(format!("{right} ConwayEra").into());
        assert_eq!(printed.unwrap(), "{\n    \"fee\": 164005\n}\n");
    }
    for wrong in [
        "Tx DijkstraEra",
        "Unwitnessed Tx DijkstraEra",
        "Tx BabbageEra",
    ] {
        let error = fee(wrong.into()).unwrap_err();
        assert!(error.contains(wrong), "{error}");
    }
    assert!(fee(Value::Null).unwrap_err().contains("type"));
}

/// cardano-cli 11.7.0.0 takes the form without the validity flag, with the same fee.
#[test]
fn a_transaction_of_three_parts_costs_the_same() {
    let (dir, recorded) = files();
    let mut transaction = recorded["transactions"]["b1"].clone();
    let cbor = transaction["cborHex"].as_str().unwrap();
    let parts = cbor.strip_prefix("84").unwrap();
    let parts = parts.strip_suffix("f5f6").unwrap();
    transaction["cborHex"] = format!("83{parts}f6").into();
    std::fs::write(dir.path().join("t"), transaction.to_string()).unwrap();
    let fee = min_fee(dir.path(), "--tx-body-file t --witness-count 1");
    assert_eq!(fee.unwrap(), "{\n    \"fee\": 164005\n}\n");
}

/// A redeemer that cannot be read is an error: it must not cost nothing.
#[test]
fn a_redeemer_that_is_not_read_is_an_error() {
    let (dir, recorded) = files();
    let transaction = &recorded["transactions"]["redeemers_list"];
    let cbor = transaction["cborHex"].as_str().unwrap();
    let units = "821a000f42401a3b9aca00";
    assert_eq!(cbor.matches(units).count(), 2);
    for wrong in [
        "811a000f4240",
        "831a000f42401a3b9aca0000",
        "82f61a3b9aca00",
        "9f01ff",
    ] {
        let mut transaction = transaction.clone();
        transaction["cborHex"] = cbor.replacen(units, wrong, 1).into();
        std::fs::write(dir.path().join("t"), transaction.to_string()).unwrap();
        let printed = min_fee(dir.path(), "--tx-body-file t --witness-count 1");
        assert!(printed.is_err(), "{wrong}: {printed:?}");
    }
}
