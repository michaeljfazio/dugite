//! The commands that read a protocol parameters file take what `query protocol-parameters`
//! writes. The files are the outputs that `query_n2c_commands.rs` compares with that query, one
//! for each shape of `PParams`; the parameters no command reads are the ratios and thresholds.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The file of `era` with other numbers: the recorded ones are also the readers' defaults.
fn params(dir: &Path, era: &str, changes: &[(&str, u64, u64)]) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/fixtures/n2c_pparams_replies/{era}.json"));
    let mut text = std::fs::read_to_string(path).unwrap();
    for (name, from, to) in changes {
        let line = format!("\"{name}\": {from}");
        assert_eq!(text.matches(&line).count(), 1, "{era}: {line}");
        text = text.replace(&line, &format!("\"{name}\": {to}"));
    }
    let file = dir.join("params.json");
    std::fs::write(&file, text).unwrap();
    file.to_str().unwrap().to_string()
}

/// What was printed, or the error.
fn run(args: &[&str]) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .arg("transaction")
        .args(args)
        .output()
        .unwrap();
    match output.status.success() {
        true => Ok(String::from_utf8(output.stdout).unwrap()),
        false => Err(String::from_utf8(output.stderr).unwrap()),
    }
}

/// How many bytes a number takes in CBOR.
fn width(number: u64) -> u64 {
    match number {
        0..=0x17 => 1,
        0x18..=0xff => 2,
        0x100..=0xffff => 3,
        _ => 5,
    }
}

#[test]
fn the_minimum_fee_follows_the_queried_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let body = dir.path().join("body");
    // [{0: inputs, 1: outputs, 2: fee}, {}, true, null], with no input and no output
    let text =
        r#"{"type": "Tx ConwayEra", "description": "", "cborHex": "84a300d901028001800200a0f5f6"}"#;
    std::fs::write(&body, text).unwrap();
    let body = body.to_str().unwrap();
    let fee = |per_byte, fixed| {
        let changes = [
            ("txFeePerByte", 44, per_byte),
            ("txFeeFixed", 155_381, fixed),
        ];
        let params = params(dir.path(), "conway", &changes);
        let printed = run(&[
            "calculate-min-fee",
            "--tx-body-file",
            body,
            "--witness-count",
            "1",
            "--protocol-params-file",
            &params,
        ])
        .unwrap();
        let printed: Value = serde_json::from_str(&printed).unwrap();
        printed["fee"].as_u64().unwrap()
    };
    // Without the fee: the array's head, the body, the witness set with one key witness, and the
    // null. cardano-cli 11.7 gives these fees too: 120, 7, 374 and 160793.
    let size = 1 + 9 + (1 + 1 + 3 + 1 + 101) + 1;
    for (per_byte, fixed) in [(1, 0), (0, 7), (3, 11), (44, 155_381)] {
        let fee = fee(per_byte, fixed);
        let expected = per_byte * (size + width(fee)) + fixed;
        assert_eq!(fee, expected, "{per_byte} {fixed}");
    }
}

#[test]
fn the_minimum_of_an_output_follows_the_queried_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let minimum = |price| {
        let changes = [("utxoCostPerByte", 4310, price)];
        let params = params(dir.path(), "conway", &changes);
        let printed = run(&min_utxo(&params)).unwrap();
        let number = printed.trim().strip_prefix("Coin ").unwrap();
        number.parse::<u64>().unwrap()
    };
    let size = minimum(100_000) / 100_000;
    assert!(size > 160);
    assert_eq!(minimum(100_000), size * 100_000);
    assert_eq!(minimum(200_000), size * 200_000);
}

const TX_OUT: &str = "addr_test1vp2fg770ddmqxxduasjsas39l5wwvwa04nj8ud95fde7f7guscp6v+2000000\
                      +5 abababababababababababababababababababababababababababab.6162";

fn min_utxo(params: &str) -> [&str; 5] {
    let [out, file] = ["--tx-out", "--protocol-params-file"];
    ["calculate-min-required-utxo", out, TX_OUT, file, params]
}

/// cardano-cli 11.7 takes only a file of the current era: these three lack parameters.
#[test]
fn the_parameters_of_an_earlier_era_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    for era in ["shelley", "alonzo", "babbage"] {
        let error = run(&min_utxo(&params(dir.path(), era, &[]))).unwrap_err();
        assert!(error.contains("the protocol parameters have no"), "{error}");
    }
}
