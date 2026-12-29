//! The contexts of the scripts of a Dijkstra transaction, against what cardano-cli 12.0.1 gives
//! the same scripts.
//!
//! `fixtures/dijkstra_script_contexts.jsonl` has random transactions, with sub-transactions and
//! every field that Dijkstra adds. `cardano-cli dijkstra transaction calculate-plutus-script-cost
//! offline` prints the arguments of a script that fails, and the error where a context cannot be
//! made. It evaluates the top level only, so the context of a script in a sub-transaction is
//! compared with the one that a guard of the top level is shown.

use std::collections::BTreeSet;

use dugite_primitives::era::Era;
use dugite_primitives::transaction::RedeemerTag;
use dugite_uplc::phase_two::{script_contexts, ScriptContext, SlotConfig};
use dugite_uplc::Data;
use serde_json::Value;

fn hex(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().unwrap()).unwrap()
}

fn cases() -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/dijkstra_script_contexts.jsonl"
    );
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn contexts(case: &Value) -> Result<Vec<ScriptContext>, String> {
    let utxo = case["utxo"].as_array().unwrap();
    let utxo: Vec<_> = utxo.iter().map(|o| (hex(&o[0]), hex(&o[1]))).collect();
    // Preview's.
    let slots = SlotConfig {
        network_start_unix_seconds: 1_666_656_000,
        slot_zero_offset: 0,
        slot_length_ms: 1_000,
        safe_zone_horizon_slot: None,
    };
    script_contexts(Some(Era::Dijkstra), &hex(&case["tx"]), &utxo, slots, 12)
        .map_err(|e| e.to_string())
}

fn list(data: &Data) -> Vec<&Data> {
    match data {
        Data::List(items) => items.iter().collect(),
        other => panic!("not a list: {other:?}"),
    }
}

#[test]
fn a_context_is_that_of_cardano_node() {
    let mut seen = BTreeSet::new();
    for case in cases() {
        let Some(want) = case["context"].as_str() else {
            continue;
        };
        let name = format!("language {}, seed {}", case["language"], case["seed"]);
        let of_all = contexts(&case).unwrap_or_else(|e| panic!("{name}: {e}"));
        let (tag, index) = (case["tag"].as_str().unwrap(), case["index"].as_u64());
        let is_it = |c: &&ScriptContext| {
            c.sub_index.is_none()
                && format!("{:?}", c.tag) == tag
                && Some(u64::from(c.index)) == index
        };
        let got = of_all.iter().find(is_it).expect(&name);
        let got = got.context.to_cbor().unwrap();
        assert_eq!(hex::encode(got), want, "{name}, {tag}");
        seen.insert((case["language"].as_u64().unwrap(), tag.to_string()));
    }
    // Every purpose of each language. PlutusV1 and PlutusV2 cannot be run for the others.
    let of = |language: u64, tags: &[&str]| -> Vec<(u64, String)> {
        tags.iter().map(|tag| (language, tag.to_string())).collect()
    };
    let old = ["Spend", "Mint", "Cert", "Reward"];
    let v3 = [&old[..], &["Vote", "Propose"]].concat();
    let v4 = [&v3[..], &["Guarding"]].concat();
    let all = [of(1, &old), of(2, &old), of(3, &v3), of(4, &v4)].concat();
    assert_eq!(seen, BTreeSet::from_iter(all));
}

#[test]
fn a_context_that_cannot_be_made_is_an_error() {
    let mut seen = BTreeSet::new();
    for case in cases() {
        let Some(want) = case["error"].as_str() else {
            continue;
        };
        let name = format!("language {}, seed {}", case["language"], case["seed"]);
        let error = contexts(&case).expect_err(&name);
        // The error, or that of a sub-transaction and then its cause.
        for part in want.split(' ') {
            assert!(error.contains(part), "{name}: {error}, not {want}");
        }
        seen.insert(want.to_string());
    }
    assert!(seen.len() >= 10, "{seen:?}");
}

/// A script in a sub-transaction has the information about it that a guard of the top level gets,
/// and is told nothing of the others (`TxInfo.hs`, `toPlutusArgs` for PlutusV4).
#[test]
fn a_sub_transaction_has_the_same_information_for_its_own_scripts() {
    let mut compared = 0;
    let mut guards = 0;
    for case in cases() {
        if case["language"] != 4 {
            continue;
        }
        let Ok(of_all) = contexts(&case) else {
            continue;
        };
        let shown = of_all.iter().find_map(|c| {
            if c.sub_index.is_some() || c.tag != RedeemerTag::Guarding {
                return None;
            }
            let Data::Constr(_, purpose) = list(&c.context)[2] else {
                panic!("a script info is a constructor");
            };
            let Data::Constr(_, top) = purpose.iter().last().unwrap() else {
                panic!("a guard has a Maybe");
            };
            let top = top.get(0).expect("the top level sees the others");
            Some(list(list(top)[0]).into_iter().cloned().collect::<Vec<_>>())
        });
        for context in &of_all {
            let Some(sub) = context.sub_index else {
                continue;
            };
            let parts = list(&context.context);
            if let Some(shown) = &shown {
                assert_eq!(parts[0], &shown[sub], "seed {}", case["seed"]);
                compared += 1;
            }
            if context.tag == RedeemerTag::Guarding {
                let Data::Constr(_, purpose) = parts[2] else {
                    panic!("a script info is a constructor");
                };
                let nothing = Data::constr(1, vec![]);
                assert_eq!(purpose.iter().last(), Some(&nothing));
                guards += 1;
            }
        }
    }
    assert!(compared > 5 && guards > 0, "{compared}, {guards}");
}
