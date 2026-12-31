//! What `SubmitService.EvalTx` is told of a transaction whose scripts do not all pass.

use dugite_ledger::plutus::{
    evaluate_plutus_scripts, evaluate_plutus_scripts_with_reports, SlotConfig,
};
use dugite_ledger::utxo::UtxoSet;
use dugite_serialization::{
    decode_transaction, decode_transaction_input, decode_transaction_output,
};

/// The transactions are those of `dugite-uplc/tests/test_network_plutus_v4.rs`, where cardano-cli's
/// answer to them is written down.
#[test]
fn a_script_that_fails_does_so_in_its_own_report() {
    let file = include_str!("../../dugite-uplc/tests/fixtures/test_network_plutus_v4.json");
    let file: serde_json::Value = serde_json::from_str(file).unwrap();
    let bytes = |value: &serde_json::Value| hex::decode(value.as_str().unwrap()).unwrap();
    let mut utxo = UtxoSet::new();
    for pair in file["utxo"].as_array().unwrap() {
        utxo.insert(
            decode_transaction_input(&bytes(&pair[0])).unwrap(),
            decode_transaction_output(7, &bytes(&pair[1])).unwrap(),
        );
    }
    let models = bytes(&file["cost_models_cbor"]);
    let limit = (10_000_000_000, 140_000_000);
    let slots = SlotConfig {
        zero_time: file["start"].as_u64().unwrap() * 1_000,
        ..SlotConfig::preview()
    };
    let mut failed = Vec::new();
    for case in file["evaluated"].as_array().unwrap() {
        let tx = decode_transaction(7, &bytes(&case["tx"])).unwrap();
        let verdict = evaluate_plutus_scripts(&tx, &utxo, Some(&models), limit, &slots, 12);
        assert!(verdict.is_err(), "the script of the sub-transaction fails");
        let reports =
            evaluate_plutus_scripts_with_reports(&tx, &utxo, Some(&models), limit, &slots, 12)
                .unwrap();
        for report in &reports {
            assert_eq!(report.error.is_some(), report.ex_units_cpu == 0);
        }
        failed.push(
            reports
                .iter()
                .map(|r| r.error.is_some())
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(failed, [vec![false, true], vec![false]]);
}
