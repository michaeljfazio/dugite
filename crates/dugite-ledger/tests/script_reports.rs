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

/// What `evalTxExUnits` tells does not depend on what the redeemers declare, and the redeemers of
/// a sub-transaction matter to a guard only: here the one that there is has no script.
#[test]
fn a_report_ignores_the_declared_units_and_the_redeemers_of_a_sub_transaction() {
    let file = include_str!("../../dugite-uplc/tests/fixtures/test_network_plutus_v4.json");
    let file: serde_json::Value = serde_json::from_str(file).unwrap();
    let bytes = |value: &serde_json::Value| hex::decode(value.as_str().unwrap()).unwrap();
    let pairs: Vec<_> = file["utxo"].as_array().unwrap().iter().collect();
    let pairs: Vec<_> = pairs
        .iter()
        .map(|pair| (bytes(&pair[0]), bytes(&pair[1])))
        .collect();
    let models = bytes(&file["cost_models_cbor"]);
    let slots = dugite_uplc::phase_two::SlotConfig {
        network_start_unix_seconds: file["start"].as_u64().unwrap(),
        slot_zero_offset: 0,
        slot_length_ms: 1_000,
        safe_zone_horizon_slot: None,
    };
    let evaluate = |tx: &[u8]| {
        let evaluated = dugite_uplc::phase_two::evaluate_each_redeemer(
            Some(dugite_primitives::era::Era::Dijkstra),
            tx,
            &pairs,
            Some(&models),
            (10_000_000_000, 140_000_000),
            slots,
            12,
        );
        let evaluated = evaluated.expect("a report");
        evaluated
            .into_iter()
            .map(|r| r.result.map_err(|e| e.to_string()))
            .collect::<Vec<_>>()
    };
    let mut tx = decode_transaction(7, &bytes(&file["evaluated"][1]["tx"])).unwrap();
    let encode = dugite_serialization::encode_transaction;
    let expected = evaluate(&encode(&tx));
    assert!(expected.len() == 1 && expected[0].is_ok(), "{expected:?}");
    tx.witness_set.redeemers[0].ex_units.mem = 0;
    tx.witness_set.redeemers[0].ex_units.steps = 0;
    let mut tx = encode(&tx);
    assert_eq!(evaluate(&tx), expected);
    // The first redeemer in the bytes, `Mint 0`, is that of the sub-transaction.
    let key = [0x82, 0x01, 0x00, 0x82, 0x00];
    let at = tx.windows(5).position(|bytes| bytes == key).unwrap();
    tx[at + 2] = 5;
    assert_eq!(evaluate(&tx), expected);
}

/// All the scripts of one request share the limit of a transaction, also those that fail.
#[test]
fn a_request_of_many_runaway_scripts_costs_the_limit_once() {
    use dugite_primitives::transaction::{
        ExUnits, PlutusData, Redeemer, RedeemerTag, Transaction, TransactionInput,
    };
    use dugite_uplc::term::{Constant, Term};
    use std::rc::Rc;
    let v3 = |body: Term| {
        let version = dugite_uplc::Program::version_triple(1, 1, 0);
        let term = Term::Lam(Rc::new(body));
        dugite_uplc::Program { version, term }.to_cbor().unwrap()
    };
    let var = |i| Rc::new(Term::Var(i));
    let twice = Rc::new(Term::Lam(Rc::new(Term::App(var(1), var(1)))));
    let passes = v3(Term::Const(Constant::Unit));
    let runs_away = v3(Term::App(twice.clone(), twice));
    let hash = |script: &[u8]| dugite_primitives::hash::blake2b_224(&[&[3u8][..], script].concat());

    const REDEEMERS: u32 = 40;
    let mut tx = Transaction::empty_with_hash(dugite_primitives::hash::Hash32::ZERO);
    tx.era = dugite_primitives::era::Era::Conway;
    let mut pairs = Vec::new();
    for index in 0..REDEEMERS {
        let input = TransactionInput {
            transaction_id: dugite_primitives::hash::Hash32::ZERO,
            index,
        };
        let mut id = vec![0x82, 0x58, 0x20];
        id.extend([0; 32]);
        id.extend(if index < 24 {
            vec![index as u8]
        } else {
            vec![0x18, index as u8]
        });
        let script = if index == 0 { &passes } else { &runs_away };
        let mut output = vec![0xa2, 0x00, 0x58, 0x1d, 0x70];
        output.extend(hash(script).as_ref() as &[u8]);
        output.extend([0x01, 0x1a, 0, 0x4c, 0x4b, 0x40]);
        pairs.push((id, output));
        tx.body.inputs.push(input);
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index,
            data: PlutusData::Integer(0.into()),
            ex_units: ExUnits {
                mem: 14_000_000,
                steps: 10_000_000_000,
            },
        });
    }
    tx.witness_set.plutus_v3_scripts = vec![passes, runs_away];
    let limit = (1_000_000_000u64, 1_400_000u64);
    let evaluated = dugite_uplc::phase_two::evaluate_each_redeemer(
        Some(tx.era),
        &dugite_serialization::encode_transaction(&tx),
        &pairs,
        None,
        limit,
        dugite_uplc::phase_two::SlotConfig {
            network_start_unix_seconds: 0,
            slot_zero_offset: 0,
            slot_length_ms: 1_000,
            safe_zone_horizon_slot: None,
        },
        10,
    )
    .expect("a report");
    assert_eq!(evaluated.len(), REDEEMERS as usize);
    assert!(evaluated[0].result.is_ok(), "{:?}", evaluated[0].result);
    assert!(evaluated[1..].iter().all(|r| r.result.is_err()));
    let cpu: i64 = evaluated.iter().map(|r| r.spent.cpu).sum();
    let mem: i64 = evaluated.iter().map(|r| r.spent.mem).sum();
    // The machine charges 200 steps at a time, and the 200 that go over the limit are not counted.
    let over = |used: i64, limit: u64| used as f64 / limit as f64;
    assert!(
        over(mem, limit.1) > 0.98,
        "the first runaway script uses it up: {mem}"
    );
    assert!(
        over(mem, limit.1) < 1.05 && over(cpu, limit.0) < 1.05,
        "{cpu} {mem}"
    );
    // What that one left is less than those 200 steps, and the others have no more than it.
    let rest: i64 = evaluated[2..].iter().map(|r| r.spent.mem).sum();
    assert!(rest < 200 * 100, "{rest}");
}
