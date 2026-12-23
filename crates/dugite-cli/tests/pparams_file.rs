//! The commands that read a protocol parameters file take what `query protocol-parameters`
//! writes. The files are the outputs that `query_n2c_commands.rs` compares with that query, one
//! for each shape of `PParams`; the parameters no command reads are the ratios and thresholds.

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

fn run(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .arg("transaction")
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn the_minimum_fee_follows_the_queried_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let body = dir.path().join("body");
    let text = r#"{"type": "Tx ConwayEra", "description": "", "cborHex": "a0"}"#;
    std::fs::write(&body, text).unwrap();
    let body = body.to_str().unwrap();
    for era in ["shelley", "alonzo", "babbage", "conway"] {
        let fee = |per_byte, fixed| {
            let changes = [
                ("txFeePerByte", 44, per_byte),
                ("txFeeFixed", 155_381, fixed),
            ];
            let params = params(dir.path(), era, &changes);
            let printed = run(&[
                "calculate-min-fee",
                "--tx-body-file",
                body,
                "--witness-count",
                "1",
                "--protocol-params-file",
                &params,
            ]);
            let number = printed.trim().strip_suffix(" Lovelace").unwrap();
            number.parse::<u64>().unwrap()
        };
        let size = fee(1, 0);
        assert!(size > 0, "{era}");
        assert_eq!(fee(0, 7), 7, "{era}");
        assert_eq!(fee(3, 11), 3 * size + 11, "{era}");
        assert_eq!(fee(44, 155_381), 44 * size + 155_381, "{era}");
    }
}

/// Shelley's parameters have no price per byte.
#[test]
fn the_minimum_of_an_output_follows_the_queried_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let tx_out = format!(
        "addr_test1vp2fg770ddmqxxduasjsas39l5wwvwa04nj8ud95fde7f7guscp6v+2000000+5 {}.6162",
        "ab".repeat(28)
    );
    for era in ["alonzo", "babbage", "conway"] {
        let minimum = |price| {
            let params = params(dir.path(), era, &[("utxoCostPerByte", 4310, price)]);
            let printed = run(&[
                "calculate-min-required-utxo",
                "--tx-out",
                &tx_out,
                "--protocol-params-file",
                &params,
            ]);
            let number = printed.trim().strip_prefix("Coin ").unwrap();
            number.parse::<u64>().unwrap()
        };
        let size = minimum(100_000) / 100_000;
        assert!(size > 160, "{era}");
        assert_eq!(minimum(100_000), size * 100_000, "{era}");
        assert_eq!(minimum(200_000), size * 200_000, "{era}");
    }
}
