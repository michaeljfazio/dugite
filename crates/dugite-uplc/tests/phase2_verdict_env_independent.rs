//! A Phase-2 verdict does not depend on the environment.
//!
//! cardano-node runs every script in `ExRestrictingBudget <declared exUnits>` mode, so a script
//! that would consume more than its declared budget is halted and the transaction's scripts
//! FAIL: `PlutusLedgerApi.Common.Eval.evaluateScriptRestricting`, reached through
//! `Cardano.Ledger.Plutus.Evaluate.evaluatePlutusRunnable`, whose `Fails` is what makes UTXOS
//! raise `ValidationTagMismatch` for an `is_valid = true` transaction
//! (`Alonzo/Rules/Utxos.hs` L175-183 and L210-215, cardano-ledger rev 95b369053fd3).
//!
//! `DUGITE_PHASE2_UNCAPPED` used to lift that cap to the transaction-level budget when it was
//! merely SET in the process environment (read in `eval_phase_two_raw_for_era`), turning the
//! failure into a pass. This test builds a transaction whose redeemer declares one CPU step
//! less than its script consumes and checks that the verdict is the same with the variable
//! unset and set. It is one test function because the environment is process-global.

use dugite_uplc::phase_two::{eval_phase_two_raw, PhaseTwoError, SlotConfig};
use std::path::PathBuf;

fn hexd(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// `tx0.json` (a real preprod Babbage transaction, `is_valid = true`) consumes EXACTLY its declared
/// 512_453_022 CPU steps (see `phase2_onchain_budget.rs`). One declared step less makes it exceed.
const DECLARED_CPU: u32 = 512_453_022;

struct Fixture {
    tx_cbor: Vec<u8>,
    utxos: Vec<(Vec<u8>, Vec<u8>)>,
    cost_models: Vec<u8>,
    max_ex: (u64, u64),
    slot_config: SlotConfig,
    major_pv: u32,
}

fn fixture() -> Fixture {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/phase2_onchain/tx0.json");
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    Fixture {
        tx_cbor: hexd(doc["tx_cbor"].as_str().unwrap()),
        utxos: doc["utxo_pairs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    hexd(p["input"].as_str().unwrap()),
                    hexd(p["output"].as_str().unwrap()),
                )
            })
            .collect(),
        cost_models: hexd(doc["cost_models_cbor"].as_str().unwrap()),
        max_ex: (
            doc["max_ex_cpu"].as_u64().unwrap(),
            doc["max_ex_mem"].as_u64().unwrap(),
        ),
        slot_config: SlotConfig {
            network_start_unix_seconds: doc["sc_network_start_unix_seconds"].as_u64().unwrap(),
            slot_zero_offset: doc["sc_slot_zero_offset"].as_u64().unwrap(),
            slot_length_ms: doc["sc_slot_length_ms"].as_u64().unwrap() as u32,
            safe_zone_horizon_slot: doc["sc_safe_zone_horizon_slot"].as_u64(),
        },
        major_pv: doc["protocol_major"].as_u64().unwrap_or(8) as u32,
    }
}

/// The declared CPU, `1a <be32>`, patched down by one in the transaction bytes.
fn under_declared(tx: &[u8]) -> Vec<u8> {
    let mut needle = vec![0x1a];
    needle.extend(DECLARED_CPU.to_be_bytes());
    let at: Vec<usize> = tx
        .windows(needle.len())
        .enumerate()
        .filter(|(_, w)| *w == needle.as_slice())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        at.len(),
        1,
        "the declared CPU appears once in the transaction"
    );
    let mut out = tx.to_vec();
    out[at[0] + 1..at[0] + 5].copy_from_slice(&(DECLARED_CPU - 1).to_be_bytes());
    out
}

fn evaluate(f: &Fixture, tx: &[u8]) -> Result<usize, String> {
    eval_phase_two_raw(
        tx,
        &f.utxos,
        Some(&f.cost_models),
        f.max_ex,
        f.slot_config,
        f.major_pv,
        false,
        &mut (),
    )
    .map(|r| r.len())
    .map_err(|e| match e {
        PhaseTwoError::ScriptEvaluationFailed(_)
        | PhaseTwoError::ScriptEvaluationFailedWithLogs { .. } => "script failure".to_string(),
        other => format!("other: {other}"),
    })
}

#[test]
fn the_phase_two_verdict_is_the_same_with_the_variable_set_or_unset() {
    let f = fixture();
    let exact = f.tx_cbor.clone();
    let short = under_declared(&f.tx_cbor);

    // Control: with its real declaration the transaction validates.
    std::env::remove_var("DUGITE_PHASE2_UNCAPPED");
    assert_eq!(
        evaluate(&f, &exact),
        Ok(1),
        "control: declared budget is enough"
    );

    // One step under the declaration: the script is halted, the verdict is a script failure.
    let unset = evaluate(&f, &short);
    assert_eq!(
        unset,
        Err("script failure".to_string()),
        "unset: over budget fails"
    );

    // The same bytes with the old switch in the environment: the SAME verdict.
    std::env::set_var("DUGITE_PHASE2_UNCAPPED", "1");
    let set = evaluate(&f, &short);
    let set_exact = evaluate(&f, &exact);
    std::env::remove_var("DUGITE_PHASE2_UNCAPPED");
    assert_eq!(
        set, unset,
        "the verdict must not depend on DUGITE_PHASE2_UNCAPPED"
    );
    assert_eq!(set_exact, Ok(1), "and a valid transaction stays valid");
}
