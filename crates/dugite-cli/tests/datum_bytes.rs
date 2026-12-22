//! Datums and redeemers in a transaction, against the bytes that cardano-cli 11.7.0.0 wrote for the
//! same input. An output that is locked with a datum hash can be spent only with the same bytes.

mod build_raw;

use build_raw::{build_raw, outputs};
use serde_json::{json, Value};

const TX_OUT: &str = "addr_test1vrryy6kknt7fsjl2pqn9tuhsq53206cuds00m0qc5l85mpsxuklhe+1000000";

/// The datum as it stands in the output, for every input of `script_data.rs`.
#[test]
fn an_inline_datum_has_the_bytes_of_cardano_cli() {
    let all: Value =
        serde_json::from_str(include_str!("fixtures/script_data/cardano-cli-11.7.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut accepted = 0;
    for (kind, option) in [
        ("value", "--tx-out-inline-datum-value"),
        ("file", "--tx-out-inline-datum-file"),
    ] {
        for case in all[kind].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            std::fs::write(dir.path().join("datum"), input).unwrap();
            let argument = if kind == "file" { "datum" } else { input };
            let ours = build_raw(
                dir.path(),
                &["--tx-out", TX_OUT, option, argument, "--fee", "5"],
            );
            match case["inline_datum"].as_str() {
                None => assert!(ours.is_err(), "{input}"),
                Some(datum) => {
                    let datum = hex::decode(datum).unwrap();
                    let mut option = Vec::new();
                    let mut encoder = minicbor::Encoder::new(&mut option);
                    encoder.array(2).unwrap().u8(1).unwrap();
                    encoder.tag(minicbor::data::Tag::new(24)).unwrap();
                    encoder.bytes(&datum).unwrap();
                    let ours = outputs(&ours.unwrap());
                    assert!(ours.ends_with(&hex::encode(option)), "{input}: {ours}");
                    accepted += 1;
                }
            }
        }
    }
    assert_eq!(accepted, 69);
}

/// The whole transaction: the script data hash in the body and the datum and redeemer in the witness
/// set are over the same bytes, for lists of 0, 1 and 24 elements, nested and in fields and maps.
#[test]
fn a_transaction_with_lists_in_datum_and_redeemer_is_that_of_cardano_cli() {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/plutus_spend/cardano-cli-11.7.json")).unwrap();
    let params = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/tx-set-encoding/pp.json"
    );
    let dir = tempfile::tempdir().unwrap();
    let cases = recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 25);
    for case in cases {
        let script =
            json!({"type": case["script"], "description": "", "cborHex": "46450101002499"});
        let data = |part: &str| &recorded["data"][case[part].as_str().unwrap()];
        for (name, content) in [
            ("script", &script),
            ("datum", data("datum")),
            ("redeemer", data("redeemer")),
        ] {
            std::fs::write(dir.path().join(name), content.to_string()).unwrap();
        }
        let args = "--tx-in-script-file script --tx-in-datum-file datum --tx-in-redeemer-file \
                    redeemer --tx-in-execution-units 22,11 --fee 5";
        let mut args: Vec<&str> = args.split_whitespace().collect();
        args.extend(["--protocol-params-file", params, "--tx-out", TX_OUT]);
        build_raw(dir.path(), &args).unwrap();
        let ours: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("tx")).unwrap()).unwrap();
        let part = |field: &str| ours[field].as_str().unwrap();
        // cardano-cli writes [body, witness set, valid, no auxiliary data]
        let ours = format!(
            "84{}{}f5f6",
            part("cborHex"),
            part("plutusWitnessesCborHex")
        );
        assert_eq!(ours, case["tx"].as_str().unwrap(), "{case}");
    }
}

/// The datum and the redeemer that go with an input: lists without a length, and chunks of 64
/// bytes.
#[test]
fn the_datum_and_the_redeemer_of_an_input_have_the_bytes_of_cardano_cli() {
    let dir = tempfile::tempdir().unwrap();
    let data = |number: u8| {
        json!({"constructor": 1, "fields": [
            {"list": [{"int": number}]},
            {"map": [{"k": {"bytes": "ab".repeat(70)}, "v": {"list": []}}]},
        ]})
    };
    let cardano_cli = |number: u8| {
        format!(
            "d87a9f9f{number:02x}ffa15f5840{}46{}ff80ff",
            "ab".repeat(64),
            "ab".repeat(6)
        )
    };
    for (name, content) in [
        ("datum", data(7)),
        ("redeemer", data(9)),
        (
            "script",
            json!({"type": "PlutusScriptV2", "description": "", "cborHex": "46450101002499"}),
        ),
        ("params", json!({"costModels": {"PlutusV2": [1, 2, 3]}})),
    ] {
        std::fs::write(dir.path().join(name), content.to_string()).unwrap();
    }
    let args =
        "--tx-in-script-file script --tx-in-datum-file datum --tx-in-redeemer-file redeemer \
                --tx-in-execution-units 1,1 --protocol-params-file params --fee 5";
    let mut args: Vec<&str> = args.split_whitespace().collect();
    args.extend(["--tx-out", TX_OUT]);
    build_raw(dir.path(), &args).unwrap();
    let envelope = std::fs::read_to_string(dir.path().join("tx")).unwrap();
    for number in [7, 9] {
        assert!(
            envelope.contains(&cardano_cli(number)),
            "{number}: {envelope}"
        );
    }
}
