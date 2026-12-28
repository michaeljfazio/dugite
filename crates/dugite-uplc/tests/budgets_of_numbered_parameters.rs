//! What every builtin costs with cost models in which each parameter has a value of its own: a
//! parameter that is read from the wrong place, or by the wrong formula, gives another budget.
//!
//! `fixtures/budgets_of_numbered_parameters.tsv` has, by line: the language, the protocol version,
//! the CPU and the memory that `cardano-cli` charged (`transaction calculate-plutus-script-cost
//! offline`; 11.2.4 below version 12, 12.0.1 at it), and the script. It is a selection of about
//! 24,000 scripts that were compared.

#![cfg(feature = "parser")]

use dugite_uplc::cost_models::CostModels;
use dugite_uplc::eval_redeemer::eval_script_bytes_gated;
use dugite_uplc::machine::ExBudget;
use dugite_uplc::redeemer_resolve::ScriptLanguage::{PlutusV1, PlutusV2, PlutusV3, PlutusV4};
use dugite_uplc::{Data, Term};
use std::collections::BTreeMap;
use std::rc::Rc;

/// The models of the parameters given to `cardano-cli`: 10007, 10020, ... in the order of the list,
/// and 5 more for PlutusV4, whose list is as long as that of PlutusV3.
fn models(pv: u32) -> CostModels {
    let numbered = |count: i64, first: i64| Some((0..count).map(|i| first + 13 * i).collect());
    let [v1, v2, v3] = match pv {
        7 => [166, 175, 251],
        9 => [166, 175, 251],
        10 => [166, 185, 297],
        11 => [332, 332, 350],
        12 => [351, 351, 369],
        other => panic!("no parameters for version {other}"),
    };
    CostModels {
        plutus_v1: numbered(v1, 10_007),
        plutus_v2: numbered(v2, 10_007),
        plutus_v3: numbered(v3, 10_007),
        plutus_v4: numbered(369, 10_012).filter(|_| pv >= 12),
    }
}

#[test]
fn every_builtin_costs_what_cardano_node_charges() {
    let mut count = BTreeMap::new();
    let mut wrong = Vec::new();
    for line in include_str!("fixtures/budgets_of_numbered_parameters.tsv").lines() {
        let fields: Vec<&str> = line.splitn(5, '\t').collect();
        let number = |i: usize| fields[i].parse::<i64>().unwrap();
        let (language, arguments) = match number(0) {
            1 => (PlutusV1, 2),
            2 => (PlutusV2, 2),
            3 => (PlutusV3, 1),
            4 => (PlutusV4, 1),
            other => panic!("language {other}"),
        };
        let pv = number(1) as u32;
        let mut script = dugite_uplc::syn::parse_program(fields[4]).unwrap();
        for _ in 0..arguments {
            // The scripts do not look at their arguments.
            let argument = Term::Const(dugite_uplc::Constant::Data(Rc::new(Data::I(0.into()))));
            script.term = Term::App(Rc::new(script.term), Rc::new(argument));
        }
        let most = ExBudget {
            cpu: i64::MAX / 2,
            mem: i64::MAX / 2,
        };
        let script = script.to_cbor().unwrap();
        let run = eval_script_bytes_gated(&script, language, pv, &models(pv), most);
        let got = run.map(|outcome| (outcome.consumed.cpu, outcome.consumed.mem));
        if !matches!(&got, Ok(got) if *got == (number(2), number(3))) {
            wrong.push(format!("{line}\n  dugite: {got:?}"));
        }
        *count.entry((number(0), pv)).or_insert(0) += 1;
    }
    assert!(
        wrong.is_empty(),
        "{} differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    assert_eq!(
        count,
        BTreeMap::from([
            ((1, 10), 3),
            ((1, 11), 155),
            ((1, 12), 171),
            ((1, 7), 27),
            ((1, 9), 24),
            ((2, 10), 5),
            ((2, 11), 156),
            ((2, 12), 178),
            ((2, 7), 28),
            ((2, 9), 25),
            ((3, 10), 137),
            ((3, 11), 167),
            ((3, 12), 180),
            ((3, 9), 26),
            ((4, 12), 180),
        ])
    );
}
