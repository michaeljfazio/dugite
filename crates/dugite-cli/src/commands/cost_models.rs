//! The `costModels` of a protocol parameters file, read as cardano-cli 11.7 reads them.

use super::min_fee::exact;
use super::tx_metadata::{parse_json, Json};
use anyhow::{bail, ensure, Context, Result};
use dugite_primitives::transaction::CostModels;
use num_bigint::BigInt;
use std::collections::BTreeMap;

/// The languages, and the names of the parameters that a model with names must have, in the order
/// of the list form. The names are those that cardano-cli 11.7.0.0 asks for, one after the other,
/// if a model has none. PlutusV4 has PlutusV3's.
const LANGUAGES: [(&str, &str); 4] = [
    ("PlutusV1", include_str!("cost_model_names/PlutusV1.txt")),
    ("PlutusV2", include_str!("cost_model_names/PlutusV2.txt")),
    ("PlutusV3", include_str!("cost_model_names/PlutusV3.txt")),
    ("PlutusV4", include_str!("cost_model_names/PlutusV3.txt")),
];

/// `parseCostModels` of cardano-ledger rev 8af7a3a915,
/// `libs/cardano-ledger-core/src/Cardano/Ledger/Plutus/CostModels.hs` L207-281.
///
/// A model is a list, of any length, or an object with a cost for each name. Other names are
/// ignored, but need a cost too. A language can be missing. An error in the model of any language
/// is one of the whole file, whichever language the transaction uses.
pub(super) fn from_parameters(text: &str) -> Result<CostModels> {
    let parameters = parse_json(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let Json::Object(parameters) = parameters else {
        bail!("the protocol parameters are not a JSON object");
    };
    let Some(Json::Object(languages)) = parameters.get("costModels") else {
        bail!("the protocol parameters have no object \"costModels\"");
    };
    let mut models: [Option<Vec<i64>>; 4] = Default::default();
    for (model, (language, names)) in models.iter_mut().zip(LANGUAGES) {
        *model = match languages.get(language) {
            None | Some(Json::Null) => None,
            Some(Json::Array(costs)) => Some(list(costs)),
            Some(Json::Object(costs)) => Some(named(costs, names)),
            Some(_) => bail!("the cost model of {language} is neither a list nor an object"),
        }
        .transpose()
        .with_context(|| format!("the cost model of {language}"))?;
    }
    // Models by the number of the language. That of a known language replaces the one with a name.
    match languages.get("Unknown") {
        None | Some(Json::Null) => {}
        Some(Json::Object(unknown)) => {
            for (number, costs) in unknown {
                let Json::Array(costs) = costs else {
                    bail!("the cost model of the language {number} is not a list");
                };
                let costs = list(costs)
                    .with_context(|| format!("the cost model of the language {number}"))?;
                let number: u8 = number
                    .parse()
                    .with_context(|| format!("\"{number}\" is not the number of a language"))?;
                if let Some(model) = models.get_mut(usize::from(number)) {
                    *model = Some(costs);
                }
            }
        }
        Some(_) => bail!("the cost models of \"Unknown\" are not an object"),
    }
    let [plutus_v1, plutus_v2, plutus_v3, plutus_v4] = models;
    Ok(CostModels {
        plutus_v1,
        plutus_v2,
        plutus_v3,
        plutus_v4,
        ..Default::default()
    })
}

fn list(costs: &[Json]) -> Result<Vec<i64>> {
    costs.iter().map(cost).collect()
}

fn named(costs: &BTreeMap<String, Json>, names: &str) -> Result<Vec<i64>> {
    let costs: BTreeMap<&str, i64> = costs
        .iter()
        .map(|(name, value)| Ok((name.as_str(), cost(value).with_context(|| name.clone())?)))
        .collect::<Result<_>>()?;
    names
        .lines()
        .map(|name| {
            let cost = costs.get(name).copied();
            cost.with_context(|| format!("the parameter \"{name}\" is missing"))
        })
        .collect()
}

/// A whole number of 64 bits with a sign, which can have an exponent or decimals: `1e3`, `1.0`.
fn cost(value: &Json) -> Result<i64> {
    let Json::Number(literal) = value else {
        bail!("a cost is not a number");
    };
    let wrong = || format!("{literal} is not a whole number of 64 bits");
    let (numerator, denominator): (BigInt, BigInt) = exact(literal).with_context(wrong)?;
    let whole = &numerator / &denominator;
    ensure!(&whole * &denominator == numerator, wrong());
    whole.try_into().with_context(wrong)
}
