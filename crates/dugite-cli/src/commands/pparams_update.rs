//! The changes of a protocol parameters update action: from cardano-cli's option for each parameter,
//! or from JSON with the names of `query protocol-parameters`.

use super::cost_models;
use super::min_fee::exact;
use super::transaction::write_var_len_list;
use super::tx_file::TxEra;
use super::tx_metadata::{aeson_encode, parse_json_and_repeated, Json};
use anyhow::{bail, ensure, Context, Result};
use clap::builder::ArgAction;
use clap::{Arg, ArgMatches, Args, Command, FromArgMatches};
use num_bigint::BigInt;
use std::collections::BTreeMap;

/// What the value of a parameter can be.
#[derive(Debug, Clone, Copy)]
enum Kind {
    /// A whole number of at most so many bits
    Whole(u32),
    /// The same, but not 0
    Positive(u32),
    /// A fraction from 0 to 1
    Unit,
    /// A fraction of at least 0
    Fraction,
    /// A fraction greater than 0
    PositiveFraction,
    /// `{"memory": .., "steps": ..}`
    Units,
    /// `{"priceMemory": .., "priceSteps": ..}`
    Prices,
    CostModels,
    /// An object with a fraction from 0 to 1 for each of these names, in the ledger's order
    Thresholds(&'static [&'static str]),
}

use Kind::*;

/// The number in an update, the name, the options of cardano-cli in the order of the encoding, and
/// other names that dugite-cli takes in a file.
type Parameter = (
    u32,
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    Kind,
);

/// The parameters of Conway. The numbers are those of `ppuTag` in cardano-ledger rev
/// 8af7a3a915 (`{Shelley,Alonzo,Babbage,Conway}/PParams.hs`).
const CONWAY: &[Parameter] = &[
    (
        0,
        "txFeePerByte",
        &["min-fee-linear"],
        &["minFeeA"],
        Whole(64),
    ),
    (
        1,
        "txFeeFixed",
        &["min-fee-constant"],
        &["minFeeB"],
        Whole(64),
    ),
    (
        2,
        "maxBlockBodySize",
        &["max-block-body-size"],
        &[],
        Whole(32),
    ),
    (3, "maxTxSize", &["max-tx-size"], &[], Whole(32)),
    (
        4,
        "maxBlockHeaderSize",
        &["max-block-header-size"],
        &[],
        Whole(16),
    ),
    (
        5,
        "stakeAddressDeposit",
        &["key-reg-deposit-amt"],
        &["keyDeposit"],
        Whole(64),
    ),
    (
        6,
        "stakePoolDeposit",
        &["pool-reg-deposit"],
        &["poolDeposit"],
        Whole(64),
    ),
    (
        7,
        "poolRetireMaxEpoch",
        &["pool-retirement-epoch-interval"],
        &["eMax"],
        Whole(32),
    ),
    (
        8,
        "stakePoolTargetNum",
        &["number-of-pools"],
        &["nOpt"],
        Whole(16),
    ),
    (9, "poolPledgeInfluence", &["pool-influence"], &[], Fraction),
    (10, "monetaryExpansion", &["monetary-expansion"], &[], Unit),
    (11, "treasuryCut", &["treasury-expansion"], &[], Unit),
    (16, "minPoolCost", &["min-pool-cost"], &[], Whole(64)),
    (
        17,
        "utxoCostPerByte",
        &["utxo-cost-per-byte"],
        &["adaPerUtxoByte"],
        Whole(64),
    ),
    (18, "costModels", &["cost-model-file"], &[], CostModels),
    (
        19,
        "executionUnitPrices",
        &["price-execution-memory", "price-execution-steps"],
        &[],
        Prices,
    ),
    (
        20,
        "maxTxExecutionUnits",
        &["max-tx-execution-units"],
        &[],
        Units,
    ),
    (
        21,
        "maxBlockExecutionUnits",
        &["max-block-execution-units"],
        &[],
        Units,
    ),
    (22, "maxValueSize", &["max-value-size"], &[], Whole(32)),
    (
        23,
        "collateralPercentage",
        &["collateral-percent"],
        &[],
        Whole(16),
    ),
    (
        24,
        "maxCollateralInputs",
        &["max-collateral-inputs"],
        &[],
        Whole(16),
    ),
    (
        25,
        "poolVotingThresholds",
        &[
            "pool-voting-threshold-motion-no-confidence",
            "pool-voting-threshold-committee-normal",
            "pool-voting-threshold-committee-no-confidence",
            "pool-voting-threshold-hard-fork-initiation",
            "pool-voting-threshold-pp-security-group",
        ],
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
        &[
            "drep-voting-threshold-motion-no-confidence",
            "drep-voting-threshold-committee-normal",
            "drep-voting-threshold-committee-no-confidence",
            "drep-voting-threshold-update-to-constitution",
            "drep-voting-threshold-hard-fork-initiation",
            "drep-voting-threshold-pp-network-group",
            "drep-voting-threshold-pp-economic-group",
            "drep-voting-threshold-pp-technical-group",
            "drep-voting-threshold-pp-governance-group",
            "drep-voting-threshold-treasury-withdrawal",
        ],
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
    (
        27,
        "committeeMinSize",
        &["min-committee-size"],
        &[],
        Whole(16),
    ),
    (
        28,
        "committeeMaxTermLength",
        &["committee-term-length"],
        &[],
        Whole(32),
    ),
    (
        29,
        "govActionLifetime",
        &["governance-action-lifetime"],
        &[],
        Whole(32),
    ),
    (
        30,
        "govActionDeposit",
        &["new-governance-action-deposit"],
        &[],
        Whole(64),
    ),
    (
        31,
        "dRepDeposit",
        &["drep-deposit"],
        &["drepDeposit"],
        Whole(64),
    ),
    (32, "dRepActivity", &["drep-activity"], &[], Whole(32)),
    (
        33,
        "minFeeRefScriptCostPerByte",
        &["ref-script-cost-per-byte"],
        &[],
        Fraction,
    ),
];

/// What Dijkstra adds (`Dijkstra/PParams.hs` L799-1130).
const DIJKSTRA: &[Parameter] = &[
    (
        34,
        "maxRefScriptSizePerBlock",
        &["max-ref-script-size-per-block"],
        &[],
        Whole(32),
    ),
    (
        35,
        "maxRefScriptSizePerTx",
        &["max-ref-script-size-per-tx"],
        &[],
        Whole(32),
    ),
    (
        36,
        "refScriptCostStride",
        &["ref-script-cost-stride"],
        &[],
        Positive(32),
    ),
    (
        37,
        "refScriptCostMultiplier",
        &["ref-script-cost-multiplier"],
        &[],
        PositiveFraction,
    ),
    (
        MAX_PLEDGE_LEVERAGE,
        "maxPledgeLeverage",
        &["max-pledge-leverage"],
        &[],
        Fraction,
    ),
    (39, "minPoolMargin", &["min-pool-margin"], &[], Unit),
    (
        40,
        "leiosAnnouncementPeriodLength",
        &["leios-announcement-period-length"],
        &[],
        Whole(32),
    ),
    (
        41,
        "leiosVotePeriodLength",
        &["leios-vote-period-length"],
        &[],
        Whole(32),
    ),
    (
        42,
        "leiosDiffusionPeriodLength",
        &["leios-diffusion-period-length"],
        &[],
        Whole(32),
    ),
    (
        43,
        "leiosCommitteeSize",
        &["leios-committee-size"],
        &[],
        Whole(16),
    ),
    (
        44,
        "leiosQuorumStakeThreshold",
        &["leios-quorum-stake-threshold"],
        &[],
        Unit,
    ),
    (
        45,
        "maxEndorserBlockReferencesSize",
        &["max-endorser-block-references-size"],
        &[],
        Whole(32),
    ),
    (
        46,
        "maxEndorserBlockTxsSize",
        &["max-endorser-block-txs-size"],
        &[],
        Whole(32),
    ),
    (
        47,
        "maxEndorserBlockExecutionUnits",
        &["max-endorser-block-execution-units"],
        &[],
        Units,
    ),
    (
        48,
        "maxRefScriptSizePerEndorserBlock",
        &["max-ref-script-size-per-endorser-block"],
        &[],
        Whole(32),
    ),
    (
        49,
        "perasMinCandidateBlockAge",
        &["peras-min-candidate-block-age"],
        &[],
        Whole(32),
    ),
    (
        50,
        "perasHealingFactor",
        &["peras-healing-factor"],
        &[],
        PositiveFraction,
    ),
    (51, "perasCertBoost", &["peras-cert-boost"], &[], Whole(16)),
    (
        52,
        "perasTargetCommitteeSize",
        &["peras-target-committee-size"],
        &[],
        Whole(16),
    ),
    (
        PERAS_BOOTSTRAP_ROUND,
        "perasBootstrapRound",
        &["peras-bootstrap-round"],
        &[],
        Whole(32),
    ),
    (
        54,
        "perasQuorumThresholdSafetyMargin",
        &["peras-quorum-threshold-safety-margin"],
        &[],
        Unit,
    ),
    (
        55,
        "refInputsCostPerMultiAssetByte",
        &["ref-inputs-cost-per-multi-asset-byte"],
        &[],
        Whole(64),
    ),
    (
        56,
        "refInputsCostPerDatumByte",
        &["ref-inputs-cost-per-datum-byte"],
        &[],
        Whole(64),
    ),
];

/// `null` takes these two away. For any other parameter it is an error.
const MAX_PLEDGE_LEVERAGE: u32 = 38;
const PERAS_BOOTSTRAP_ROUND: u32 = 53;

/// The `PParamsUpdate` of a JSON object. A name that no parameter of `era` has is an error, since the action
/// would not do what the file says. For the same reason `null` and a name that is there
/// twice are errors. Without a change the update is empty, as cardano-cli writes it.
pub(super) fn encode(text: &str, era: TxEra) -> Result<Vec<u8>> {
    let Json::Object(changes) = unrepeated(text)? else {
        bail!("the protocol parameters update is not a JSON object");
    };
    encode_changes(changes, era)
}

fn unrepeated(text: &str) -> Result<Json> {
    let (json, repeated) = parse_json_and_repeated(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(name) = repeated {
        bail!("\"{name}\" is there twice");
    }
    Ok(json)
}

fn encode_changes(changes: BTreeMap<String, Json>, era: TxEra) -> Result<Vec<u8>> {
    let mut fields: BTreeMap<u32, (&str, Vec<u8>)> = BTreeMap::new();
    for (name, value) in &changes {
        let named = |table: &'static [Parameter]| {
            table
                .iter()
                .find(|(_, own, _, others, _)| own == name || others.contains(&name.as_str()))
        };
        let (number, _, _, _, kind) = match (named(CONWAY), named(DIJKSTRA), era) {
            (Some(parameter), _, _) | (None, Some(parameter), TxEra::Dijkstra) => parameter,
            (None, Some(_), TxEra::Conway) => {
                bail!("the protocol parameter \"{name}\" exists only from the Dijkstra era on")
            }
            (None, None, _) => bail!("there is no protocol parameter \"{name}\" to update"),
        };
        let mut encoded = Vec::new();
        let removable = matches!(*number, MAX_PLEDGE_LEVERAGE | PERAS_BOOTSTRAP_ROUND);
        if removable && *value == Json::Null {
            encoded.push(0xf6);
        } else {
            encode_value(&mut minicbor::Encoder::new(&mut encoded), value, *kind)
                .with_context(|| format!("the protocol parameter \"{name}\""))?;
        }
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
        Positive(bits) => {
            let value = whole(value, bits)?;
            ensure!(value > 0, "0 is not allowed");
            encoder.u64(value)?;
        }
        Unit | Fraction | PositiveFraction => {
            let (numerator, denominator) = fraction(value)?;
            match kind {
                Unit => ensure!(numerator <= denominator, "it is at most 1"),
                PositiveFraction => ensure!(numerator > 0, "0 is not allowed"),
                _ => {}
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

/// In lowest terms, as the ledger's `BoundedRational` is. The number of an option can be `1/3`, that
/// of a JSON text cannot.
fn fraction(value: &Json) -> Result<(u64, u64)> {
    let Json::Number(literal) = value else {
        bail!("it is not a number");
    };
    let parts = match literal.split_once('/') {
        Some((numerator, denominator)) => numerator.parse().ok().zip(denominator.parse().ok()),
        None => exact(literal),
    };
    let (numerator, denominator) = parts
        .filter(|(_, denominator)| *denominator != BigInt::from(0))
        .with_context(|| format!("it is {literal}"))?;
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

/// The parameters that the options of the command line change, each with its option's texts.
#[derive(Debug)]
pub(super) struct ParameterOptions(Vec<(&'static Parameter, Vec<Option<String>>)>);

/// The options that take a parameter away.
const REMOVALS: [(u32, &str, &str); 2] = [
    (
        MAX_PLEDGE_LEVERAGE,
        "no-max-pledge-leverage",
        "max-pledge-leverage",
    ),
    (
        PERAS_BOOTSTRAP_ROUND,
        "no-peras-bootstrap-round",
        "peras-bootstrap-round",
    ),
];

fn both_eras() -> impl Iterator<Item = &'static Parameter> {
    CONWAY.iter().chain(DIJKSTRA)
}

impl ParameterOptions {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The `PParamsUpdate`. Without an option it is empty, as cardano-cli writes it.
    pub fn encode(&self, era: TxEra) -> Result<Vec<u8>> {
        let changes = self.0.iter().map(|(parameter, texts)| {
            let (_, name, options, _, kind) = parameter;
            let value = option_value(*kind, options, texts)
                .with_context(|| format!("--{}", options.join(", --")))?;
            Ok(((*name).to_owned(), value))
        });
        encode_changes(changes.collect::<Result<_>>()?, era)
    }
}

/// The value as a file would have it. Without texts it is the `null` of a removal.
fn option_value(kind: Kind, options: &[&str], texts: &[Option<String>]) -> Result<Json> {
    if texts.is_empty() {
        return Ok(Json::Null);
    }
    let texts: Vec<&str> = texts
        .iter()
        .zip(options)
        .map(|(text, option)| {
            text.as_deref()
                .with_context(|| format!("these options go together, and --{option} is missing"))
        })
        .collect::<Result<_>>()?;
    let object = |names: &[&str], values: Vec<Json>| {
        let names = names.iter().map(|name| (*name).to_owned());
        Json::Object(names.zip(values).collect())
    };
    let numbers =
        || -> Result<Vec<Json>> { texts.iter().map(|text| rational_text(text)).collect() };
    Ok(match kind {
        Whole(_) | Positive(_) => whole_text(texts[0])?,
        Unit | Fraction | PositiveFraction => rational_text(texts[0])?,
        Units => {
            let (steps, memory) = texts[0]
                .trim()
                .strip_prefix('(')
                .and_then(|text| text.strip_suffix(')')?.split_once(','))
                .context("it is not (STEPS, MEMORY)")?;
            let values = vec![whole_text(memory.trim())?, whole_text(steps.trim())?];
            object(&["memory", "steps"], values)
        }
        Prices => object(&["priceMemory", "priceSteps"], numbers()?),
        Thresholds(names) => object(names, numbers()?),
        CostModels => {
            let text = std::fs::read_to_string(texts[0]).with_context(|| texts[0].to_owned())?;
            let models = unrepeated(&text).with_context(|| texts[0].to_owned())?;
            let is_empty = matches!(&models, Json::Object(models) if models.is_empty());
            ensure!(!is_empty, "{} has no cost model", texts[0]);
            models
        }
    })
}

fn are_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn whole_text(text: &str) -> Result<Json> {
    ensure!(are_digits(text), "\"{text}\" is not a whole number");
    Ok(Json::Number(text.to_owned()))
}

/// `0.25`, `25e-2` or `1/4` (`readRational` of cardano-cli).
fn rational_text(text: &str) -> Result<Json> {
    let is_number = match text.split_once('/') {
        Some((numerator, denominator)) => are_digits(numerator) && are_digits(denominator),
        None => {
            let unsigned = |text: &str| text.strip_prefix(['-', '+']).unwrap_or(text).to_owned();
            let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
            let mantissa = unsigned(mantissa);
            let (whole, decimals) = mantissa.split_once('.').unwrap_or((&mantissa, "0"));
            let decimals_are_digits = decimals.is_empty() || are_digits(decimals);
            are_digits(whole) && decimals_are_digits && are_digits(&unsigned(exponent))
        }
    };
    ensure!(is_number, "\"{text}\" is not a number such as 0.25 or 1/4");
    Ok(Json::Number(text.to_owned()))
}

impl Args for ParameterOptions {
    fn augment_args(command: Command) -> Command {
        let options = both_eras().flat_map(|(number, name, options, _, kind)| {
            let value = match kind {
                Whole(_) | Positive(_) => "NATURAL",
                Units => "(STEPS, MEMORY)",
                CostModels => "FILE",
                _ => "RATIONAL",
            };
            let era = if *number >= DIJKSTRA[0].0 {
                ", from the Dijkstra era on"
            } else {
                ""
            };
            let help = format!("New value of {name}{era}");
            options.iter().map(move |option| {
                Arg::new(*option)
                    .long(*option)
                    .value_name(value)
                    .help(help.clone())
            })
        });
        let removals = REMOVALS.iter().map(|(_, option, value)| {
            Arg::new(*option)
                .long(*option)
                .action(ArgAction::SetTrue)
                .conflicts_with(*value)
                .help(format!("Take the value of --{value} away"))
        });
        command
            .next_help_heading("The changes")
            .args(options)
            .args(removals)
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for ParameterOptions {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        let mut changes = Vec::new();
        for parameter in both_eras() {
            let (number, _, options, _, _) = parameter;
            let texts: Vec<Option<String>> = options
                .iter()
                .map(|option| matches.remove_one(option))
                .collect();
            let is_removed = REMOVALS
                .iter()
                .any(|(removed, option, _)| removed == number && matches.get_flag(option));
            if is_removed {
                changes.push((parameter, Vec::new()));
            } else if texts.iter().any(Option::is_some) {
                changes.push((parameter, texts));
            }
        }
        Ok(Self(changes))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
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
            let error = format!("{:#}", encode(text, TxEra::Conway).unwrap_err());
            assert!(
                error.contains(name) && error.contains(reason),
                "{text}: {error}"
            );
        }
    }

    #[test]
    fn other_names_and_no_change() {
        assert_eq!(encode("{}", TxEra::Conway).unwrap(), [0xa0]);
        for (_, name, _, others, _) in CONWAY {
            for other in *others {
                let update =
                    |name: &str| encode(&format!("{{\"{name}\": 7}}"), TxEra::Conway).unwrap();
                assert_eq!(update(other), update(name));
            }
        }
        // More digits than a float has
        let exact = encode(
            r#"{"monetaryExpansion": 0.1234567890123456789}"#,
            TxEra::Conway,
        )
        .unwrap();
        let ratio = [
            &[0xa1, 0x0a, 0xd8, 0x1e, 0x82, 0x1b][..],
            &1_234_567_890_123_456_789_u64.to_be_bytes(),
            &[0x1b],
            &10_000_000_000_000_000_000_u64.to_be_bytes(),
        ];
        assert_eq!(exact, ratio.concat());
    }

    /// What cardano-cli 12.0.0.0 wrote for these, with an option for each. Those of Conway have
    /// their own recording, `param_update.rs`.
    #[test]
    fn dijkstra_has_more_parameters() {
        let bytes_of = |text: &str, era| encode(text, era).map(hex::encode);
        let dijkstra = r#"{
            "maxRefScriptSizePerBlock": 26, "maxRefScriptSizePerTx": 27,
            "refScriptCostStride": 28, "refScriptCostMultiplier": 1.3, "minPoolMargin": 0.07,
            "leiosAnnouncementPeriodLength": 30, "leiosVotePeriodLength": 31,
            "leiosDiffusionPeriodLength": 32, "leiosCommitteeSize": 33,
            "leiosQuorumStakeThreshold": 0.75, "maxEndorserBlockReferencesSize": 34,
            "maxEndorserBlockTxsSize": 35,
            "maxEndorserBlockExecutionUnits": {"steps": 36, "memory": 37},
            "maxRefScriptSizePerEndorserBlock": 38, "perasMinCandidateBlockAge": 39,
            "perasHealingFactor": 0.4, "perasCertBoost": 41, "perasTargetCommitteeSize": 42,
            "perasQuorumThresholdSafetyMargin": 0.43, "refInputsCostPerMultiAssetByte": 44,
            "refInputsCostPerDatumByte": 45, "maxPledgeLeverage": 2.5, "perasBootstrapRound": 43
        }"#;
        let bytes = "b71822181a1823181b1824181c1825d81e820d0a1826d81e8205021827d81e820718641828181e1829181f182a1820182b1821182cd81e820304182d1822182e1823182f821825182418301826183118271832d81e820205183318291834182a1835182b1836d81e82182b18641837182c1838182d";
        assert_eq!(bytes_of(dijkstra, TxEra::Dijkstra).unwrap(), bytes);
        let none = r#"{"maxPledgeLeverage": null, "perasBootstrapRound": null, "maxTxSize": 7}"#;
        assert_eq!(
            bytes_of(none, TxEra::Dijkstra).unwrap(),
            "a303071826f61835f6"
        );
        let models = r#"{"costModels": {"PlutusV4": [0, 1, 2], "PlutusV1": [7]}}"#;
        let bytes = "a112a20081070383000102";
        for era in [TxEra::Conway, TxEra::Dijkstra] {
            assert_eq!(bytes_of(models, era).unwrap(), bytes);
        }
        for (text, era, reason) in [
            (dijkstra, TxEra::Conway, "only from the Dijkstra era on"),
            (
                r#"{"refScriptCostStride": 0}"#,
                TxEra::Dijkstra,
                "0 is not allowed",
            ),
            (
                r#"{"refScriptCostMultiplier": 0}"#,
                TxEra::Dijkstra,
                "0 is not allowed",
            ),
            (
                r#"{"minPoolMargin": null}"#,
                TxEra::Dijkstra,
                "minPoolMargin",
            ),
        ] {
            let error = format!("{:#}", encode(text, era).unwrap_err());
            assert!(error.contains(reason), "{text}: {error}");
        }
    }
}
