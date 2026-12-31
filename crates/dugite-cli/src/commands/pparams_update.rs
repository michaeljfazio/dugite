//! The changes of a protocol parameters update action, from JSON with the names of
//! `query protocol-parameters`.

use super::cost_models;
use super::min_fee::exact;
use super::transaction::write_var_len_list;
use super::tx_metadata::{aeson_encode, parse_json_and_repeated, Json};
use anyhow::{bail, ensure, Context, Result};
use num_bigint::BigInt;
use std::collections::BTreeMap;

/// What the value of a parameter can be.
#[derive(Clone, Copy)]
enum Kind {
    /// A whole number of at most so many bits
    Whole(u32),
    /// A fraction from 0 to 1
    Unit,
    /// A fraction of at least 0
    Fraction,
    /// `{"memory": .., "steps": ..}`
    Units,
    /// `{"priceMemory": .., "priceSteps": ..}`
    Prices,
    CostModels,
    /// An object with a fraction from 0 to 1 for each of these names, in the ledger's order
    Thresholds(&'static [&'static str]),
}

use Kind::*;

/// The parameters of Conway: the number in an update, the name, and other names that dugite-cli
/// takes. The numbers are those of `ppuTag` in cardano-ledger rev
/// 8af7a3a915 (`{Shelley,Alonzo,Babbage,Conway}/PParams.hs`).
const CONWAY: &[(u32, &str, &[&str], Kind)] = &[
    (0, "txFeePerByte", &["minFeeA"], Whole(64)),
    (1, "txFeeFixed", &["minFeeB"], Whole(64)),
    (2, "maxBlockBodySize", &[], Whole(32)),
    (3, "maxTxSize", &[], Whole(32)),
    (4, "maxBlockHeaderSize", &[], Whole(16)),
    (5, "stakeAddressDeposit", &["keyDeposit"], Whole(64)),
    (6, "stakePoolDeposit", &["poolDeposit"], Whole(64)),
    (7, "poolRetireMaxEpoch", &["eMax"], Whole(32)),
    (8, "stakePoolTargetNum", &["nOpt"], Whole(16)),
    (9, "poolPledgeInfluence", &[], Fraction),
    (10, "monetaryExpansion", &[], Unit),
    (11, "treasuryCut", &[], Unit),
    (16, "minPoolCost", &[], Whole(64)),
    (17, "utxoCostPerByte", &["adaPerUtxoByte"], Whole(64)),
    (18, "costModels", &[], CostModels),
    (19, "executionUnitPrices", &[], Prices),
    (20, "maxTxExecutionUnits", &[], Units),
    (21, "maxBlockExecutionUnits", &[], Units),
    (22, "maxValueSize", &[], Whole(32)),
    (23, "collateralPercentage", &[], Whole(16)),
    (24, "maxCollateralInputs", &[], Whole(16)),
    (
        25,
        "poolVotingThresholds",
        &[],
        Thresholds(&[
            "motionNoConfidence",
            "committeeNormal",
            "committeeNoConfidence",
            "hardForkInitiation",
            "ppSecurityGroup",
        ]),
    ),
    (
        26,
        "dRepVotingThresholds",
        &[],
        Thresholds(&[
            "motionNoConfidence",
            "committeeNormal",
            "committeeNoConfidence",
            "updateToConstitution",
            "hardForkInitiation",
            "ppNetworkGroup",
            "ppEconomicGroup",
            "ppTechnicalGroup",
            "ppGovGroup",
            "treasuryWithdrawal",
        ]),
    ),
    (27, "committeeMinSize", &[], Whole(16)),
    (28, "committeeMaxTermLength", &[], Whole(32)),
    (29, "govActionLifetime", &[], Whole(32)),
    (30, "govActionDeposit", &[], Whole(64)),
    (31, "dRepDeposit", &["drepDeposit"], Whole(64)),
    (32, "dRepActivity", &[], Whole(32)),
    (33, "minFeeRefScriptCostPerByte", &[], Fraction),
];

/// The `PParamsUpdate` of a JSON object. A name that no parameter has is an error, since the action
/// would not do what the file says. For the same reason `null` and a name that is there
/// twice are errors. Without a change the update is empty, as cardano-cli writes it.
pub(super) fn encode(text: &str) -> Result<Vec<u8>> {
    let (json, repeated) = parse_json_and_repeated(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(name) = repeated {
        bail!("\"{name}\" is there twice");
    }
    let Json::Object(changes) = json else {
        bail!("the protocol parameters update is not a JSON object");
    };
    let mut fields: BTreeMap<u32, (&str, Vec<u8>)> = BTreeMap::new();
    for (name, value) in &changes {
        let (number, _, _, kind) = CONWAY
            .iter()
            .find(|(_, own, others, _)| own == name || others.contains(&name.as_str()))
            .with_context(|| format!("there is no protocol parameter \"{name}\" to update"))?;
        let mut encoded = Vec::new();
        encode_value(&mut minicbor::Encoder::new(&mut encoded), value, *kind)
            .with_context(|| format!("the protocol parameter \"{name}\""))?;
        if let Some((other, _)) = fields.insert(*number, (name, encoded)) {
            bail!("\"{other}\" and \"{name}\" are the same protocol parameter");
        }
    }
    let mut cbor = Vec::new();
    let mut encoder = minicbor::Encoder::new(&mut cbor);
    encoder.map(fields.len() as u64)?;
    for (number, (_, value)) in &fields {
        encoder.u32(*number)?;
        encoder.writer_mut().extend_from_slice(value);
    }
    Ok(cbor)
}

type Encoder<'a> = minicbor::Encoder<&'a mut Vec<u8>>;

fn encode_value(encoder: &mut Encoder<'_>, value: &Json, kind: Kind) -> Result<()> {
    match kind {
        Whole(bits) => {
            encoder.u64(whole(value, bits)?)?;
        }
        Unit | Fraction => {
            let (numerator, denominator) = fraction(value)?;
            if matches!(kind, Unit) {
                ensure!(numerator <= denominator, "it is at most 1");
            }
            encoder.tag(minicbor::data::Tag::new(30))?;
            encoder.array(2)?.u64(numerator)?.u64(denominator)?;
        }
        Units => {
            encoder.array(2)?;
            for value in parts(value, &["memory", "steps"])? {
                encoder.u64(whole(value, 63)?)?;
            }
        }
        Prices => {
            encoder.array(2)?;
            for value in parts(value, &["priceMemory", "priceSteps"])? {
                encode_value(encoder, value, Fraction)?;
            }
        }
        Thresholds(names) => {
            encoder.array(names.len() as u64)?;
            for value in parts(value, names)? {
                encode_value(encoder, value, Unit)?;
            }
        }
        CostModels => {
            let languages = ["PlutusV1", "PlutusV2", "PlutusV3", "PlutusV4"];
            if let Json::Object(models) = value {
                let mut names = models.keys();
                if let Some(other) = names.find(|name| !languages.contains(&name.as_str())) {
                    bail!("it has no \"{other}\"");
                }
            }
            let file = format!("{{\"costModels\":{}}}", aeson_encode(value));
            let models = cost_models::from_parameters(&file)?;
            let models = [
                models.plutus_v1,
                models.plutus_v2,
                models.plutus_v3,
                models.plutus_v4,
            ];
            encoder.map(models.iter().flatten().count() as u64)?;
            for (language, model) in models.iter().enumerate() {
                if let Some(model) = model {
                    encoder.u64(language as u64)?;
                    let costs: Vec<Vec<u8>> = model
                        .iter()
                        .map(minicbor::to_vec)
                        .collect::<Result<_, _>>()?;
                    write_var_len_list(encoder.writer_mut(), &costs);
                }
            }
        }
    }
    Ok(())
}

/// The values of an object that has these names and no other.
fn parts<'a>(value: &'a Json, names: &[&str]) -> Result<Vec<&'a Json>> {
    let Json::Object(fields) = value else {
        bail!("it is not an object with {}", names.join(", "));
    };
    if let Some(other) = fields.keys().find(|name| !names.contains(&name.as_str())) {
        bail!("it has no \"{other}\"");
    }
    let field = |name: &&str| {
        fields
            .get(*name)
            .with_context(|| format!("\"{name}\" is missing"))
    };
    names.iter().map(field).collect()
}

fn whole(value: &Json, bits: u32) -> Result<u64> {
    let (numerator, denominator) = fraction(value)?;
    ensure!(denominator == 1, "it is not a whole number");
    ensure!(
        bits >= 64 || numerator >> bits == 0,
        "{numerator} is too large"
    );
    Ok(numerator)
}

/// In lowest terms, as the ledger's `BoundedRational` is.
fn fraction(value: &Json) -> Result<(u64, u64)> {
    let Json::Number(literal) = value else {
        bail!("it is not a number");
    };
    let (numerator, denominator) = exact(literal).with_context(|| format!("it is {literal}"))?;
    ensure!(numerator >= BigInt::from(0), "it is negative");
    let (mut divisor, mut rest) = (denominator.clone(), numerator.clone());
    while rest != BigInt::from(0) {
        (divisor, rest) = (rest.clone(), divisor % rest);
    }
    let part = |part: BigInt| {
        u64::try_from(part / &divisor).with_context(|| format!("{literal} is out of range"))
    };
    Ok((part(numerator)?, part(denominator)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error names the parameter.
    #[test]
    fn a_change_that_would_be_lost_is_an_error() {
        for (text, name, reason) in [
            ("7", "update", "not a JSON object"),
            (r#"{"maxTxsize": 1}"#, "maxTxsize", "no protocol parameter"),
            (
                r#"{"protocolVersion": 1}"#,
                "protocolVersion",
                "no protocol parameter",
            ),
            (
                r#"{"minFeeA": 1, "txFeePerByte": 1}"#,
                "minFeeA",
                "\"txFeePerByte\" are the same",
            ),
            (
                r#"{"drepDeposit": 1, "dRepDeposit": 1}"#,
                "dRepDeposit",
                "\"drepDeposit\" are the same",
            ),
            (r#"{"maxTxSize": 1, "maxTxSize": 2}"#, "maxTxSize", "twice"),
            (r#"{"maxTxSize": null}"#, "maxTxSize", "not a number"),
            (r#"{"costModels": null}"#, "costModels", "no object"),
            (
                r#"{"executionUnitPrices": null}"#,
                "executionUnitPrices",
                "not an object",
            ),
            (r#"{"maxTxSize": 1.5}"#, "maxTxSize", "not a whole number"),
            (r#"{"maxTxSize": 4294967296}"#, "maxTxSize", "too large"),
            (
                r#"{"stakePoolTargetNum": 65536}"#,
                "stakePoolTargetNum",
                "too large",
            ),
            (
                r#"{"govActionDeposit": 18446744073709551616}"#,
                "govActionDeposit",
                "out of range",
            ),
            (r#"{"maxTxSize": -1}"#, "maxTxSize", "negative"),
            (r#"{"maxTxSize": "1"}"#, "maxTxSize", "not a number"),
            (r#"{"treasuryCut": 1.5}"#, "treasuryCut", "at most 1"),
            (
                r#"{"poolPledgeInfluence": "1/2"}"#,
                "poolPledgeInfluence",
                "not a number",
            ),
            (
                r#"{"maxTxExecutionUnits": {"memory": 1}}"#,
                "maxTxExecutionUnits",
                "\"steps\" is missing",
            ),
            (
                r#"{"maxTxExecutionUnits": {"memory": 1, "steps": 1, "cpu": 1}}"#,
                "maxTxExecutionUnits",
                "no \"cpu\"",
            ),
            (
                r#"{"costModels": {"PlutusV5": [1]}}"#,
                "costModels",
                "no \"PlutusV5\"",
            ),
        ] {
            let error = format!("{:#}", encode(text).unwrap_err());
            assert!(
                error.contains(name) && error.contains(reason),
                "{text}: {error}"
            );
        }
    }

    #[test]
    fn other_names_and_no_change() {
        assert_eq!(encode("{}").unwrap(), [0xa0]);
        for (_, name, others, _) in CONWAY {
            for other in *others {
                let update = |name: &str| encode(&format!("{{\"{name}\": 7}}")).unwrap();
                assert_eq!(update(other), update(name));
            }
        }
        // More digits than a float has
        let exact = encode(r#"{"monetaryExpansion": 0.1234567890123456789}"#).unwrap();
        let ratio = [
            &[0xa1, 0x0a, 0xd8, 0x1e, 0x82, 0x1b][..],
            &1_234_567_890_123_456_789_u64.to_be_bytes(),
            &[0x1b],
            &10_000_000_000_000_000_000_u64.to_be_bytes(),
        ];
        assert_eq!(exact, ratio.concat());
    }
}
