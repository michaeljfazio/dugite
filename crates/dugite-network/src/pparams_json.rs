//! Protocol parameters as cardano-cli prints them.
//!
//! `GetCurrentPParams` and `GetFuturePParams` answer with `PParams era`: one positional field
//! per entry of the era's `eraPParams` (cardano-ledger 95b369053fd3, `Core/PParams.hs`
//! L204-209), 17 for Shelley, Allegra and Mary, 24 for Alonzo, 22 for Babbage, 31 for Conway.
//! The number of fields therefore names the era, and any other number is an error, as is every
//! field that does not decode: a parameter that could not be read is never printed as 0.
//!
//! The names, the order and the number format were compared with what cardano-cli 11.7.0.0
//! prints for the same reply (`crates/dugite-cli/tests/fixtures/n2c_pparams_replies/`).

use std::collections::BTreeMap;

use minicbor::data::{Tag, Type};
use minicbor::decode::Error;
use minicbor::Decoder;

/// The most decimal places a ratio is written with; one that needs more is written as
/// `{"denominator": .., "numerator": ..}`.
const MAX_DECIMALS: u32 = 18;

enum Json {
    /// A number or a string, already in its JSON form.
    Atom(String),
    List(Vec<i64>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    /// aeson-pretty with the keys sorted and an indent of 4, as cardano-cli configures it.
    fn write(&self, indent: usize, out: &mut String) {
        let (open, items, close): (char, Vec<(String, Option<&Json>)>, char) = match self {
            Json::Atom(text) => return out.push_str(text),
            Json::List(costs) => (
                '[',
                costs.iter().map(|c| (c.to_string(), None)).collect(),
                ']',
            ),
            Json::Object(fields) => (
                '{',
                fields
                    .iter()
                    .map(|(name, value)| (format!("\"{name}\": "), Some(value)))
                    .collect(),
                '}',
            ),
        };
        out.push(open);
        for (i, (text, value)) in items.iter().enumerate() {
            out.push_str(if i == 0 { "\n" } else { ",\n" });
            out.push_str(&" ".repeat(indent + 4));
            out.push_str(text);
            if let Some(value) = value {
                value.write(indent + 4, out);
            }
        }
        if !items.is_empty() {
            out.push('\n');
            out.push_str(&" ".repeat(indent));
        }
        out.push(close);
    }
}

/// How the value of a parameter is encoded.
#[derive(Clone, Copy)]
enum Field {
    Int,
    Ratio,
    /// A `StrictMaybe` that is `null` in the parameters and in an update.
    NullableRatio,
    /// A `StrictMaybe` that is a list of none or one in the parameters, and `null` or the bare
    /// number in an update.
    MaybeInt,
    Version,
    Nonce,
    CostModels,
    /// `array(2)` of ratios or of integers, with the names of the two.
    Prices,
    ExUnits,
    /// An array of ratios, one per name.
    Thresholds(&'static [&'static str]),
}

type Fields = &'static [(&'static str, Field)];

/// The first 12 fields of every era.
const HEAD: Fields = &[
    ("txFeePerByte", Field::Int),
    ("txFeeFixed", Field::Int),
    ("maxBlockBodySize", Field::Int),
    ("maxTxSize", Field::Int),
    ("maxBlockHeaderSize", Field::Int),
    ("stakeAddressDeposit", Field::Int),
    ("stakePoolDeposit", Field::Int),
    ("poolRetireMaxEpoch", Field::Int),
    ("stakePoolTargetNum", Field::Int),
    ("poolPledgeInfluence", Field::Ratio),
    ("monetaryExpansion", Field::Ratio),
    ("treasuryCut", Field::Ratio),
];

/// Decentralisation and extra entropy, gone in Babbage.
const TPRAOS: Fields = &[
    ("decentralization", Field::Ratio),
    ("extraPraosEntropy", Field::Nonce),
];

const VERSION: Fields = &[("protocolVersion", Field::Version)];

const SHELLEY_TAIL: Fields = &[("minUTxOValue", Field::Int), ("minPoolCost", Field::Int)];

/// From the pool cost to the collateral inputs: Alonzo, Babbage and Conway.
const PLUTUS: Fields = &[
    ("minPoolCost", Field::Int),
    ("utxoCostPerByte", Field::Int),
    ("costModels", Field::CostModels),
    ("executionUnitPrices", Field::Prices),
    ("maxTxExecutionUnits", Field::ExUnits),
    ("maxBlockExecutionUnits", Field::ExUnits),
    ("maxValueSize", Field::Int),
    ("collateralPercentage", Field::Int),
    ("maxCollateralInputs", Field::Int),
];

const CONWAY_TAIL: Fields = &[
    (
        "poolVotingThresholds",
        Field::Thresholds(&[
            "motionNoConfidence",
            "committeeNormal",
            "committeeNoConfidence",
            "hardForkInitiation",
            "ppSecurityGroup",
        ]),
    ),
    (
        "dRepVotingThresholds",
        Field::Thresholds(&[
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
    ("committeeMinSize", Field::Int),
    ("committeeMaxTermLength", Field::Int),
    ("govActionLifetime", Field::Int),
    ("govActionDeposit", Field::Int),
    ("dRepDeposit", Field::Int),
    ("dRepActivity", Field::Int),
    ("minFeeRefScriptCostPerByte", Field::Ratio),
];

/// What Dijkstra adds after Conway's fields (cardano-ledger 12.0.1, `Dijkstra/PParams.hs`,
/// `eraPParams @DijkstraEra`); the tags in an update are 34 to 56.
const DIJKSTRA_TAIL: Fields = &[
    ("maxRefScriptSizePerBlock", Field::Int),
    ("maxRefScriptSizePerTx", Field::Int),
    ("refScriptCostStride", Field::Int),
    ("refScriptCostMultiplier", Field::Ratio),
    ("maxPledgeLeverage", Field::NullableRatio),
    ("minPoolMargin", Field::Ratio),
    ("leiosAnnouncementPeriodLength", Field::Int),
    ("leiosVotePeriodLength", Field::Int),
    ("leiosDiffusionPeriodLength", Field::Int),
    ("leiosCommitteeSize", Field::Int),
    ("leiosQuorumStakeThreshold", Field::Ratio),
    ("maxEndorserBlockReferencesSize", Field::Int),
    ("maxEndorserBlockTxsSize", Field::Int),
    ("maxEndorserBlockExecutionUnits", Field::ExUnits),
    ("maxRefScriptSizePerEndorserBlock", Field::Int),
    ("perasMinCandidateBlockAge", Field::Int),
    ("perasHealingFactor", Field::Ratio),
    ("perasCertBoost", Field::Int),
    ("perasTargetCommitteeSize", Field::Int),
    ("perasBootstrapRound", Field::MaybeInt),
    ("perasQuorumThresholdSafetyMargin", Field::Ratio),
    ("refInputsCostPerMultiAssetByte", Field::Int),
    ("refInputsCostPerDatumByte", Field::Int),
];

/// The JSON of the `PParams` that `d` is positioned at, which must be the last item of its
/// input.
pub(crate) fn last_pparams_json(d: &mut Decoder<'_>) -> Result<String, Error> {
    let json = pparams_json(d)?;
    if d.position() != d.input().len() {
        return Err(Error::message("bytes after the protocol parameters"));
    }
    Ok(json)
}

/// The JSON of the `PParams` that `d` is positioned at, and `d` after them.
pub fn pparams_json(d: &mut Decoder<'_>) -> Result<String, Error> {
    let definite = d.array()?;
    let len = match definite {
        Some(n) => n,
        None => count_to_break(d)?,
    };
    let groups: &[Fields] = match len {
        17 => &[HEAD, TPRAOS, VERSION, SHELLEY_TAIL],
        24 => &[HEAD, TPRAOS, VERSION, PLUTUS],
        22 => &[HEAD, VERSION, PLUTUS],
        31 => &[HEAD, VERSION, PLUTUS, CONWAY_TAIL],
        54 => &[HEAD, VERSION, PLUTUS, CONWAY_TAIL, DIJKSTRA_TAIL],
        n => {
            return Err(Error::message(format!(
                "protocol parameters with {n} fields belong to no era this program knows"
            )))
        }
    };
    let mut object = BTreeMap::new();
    for &(name, field) in groups.iter().copied().flatten() {
        let value = read_field(d, field)
            .map_err(|e| Error::message(format!("protocol parameter {name}: {e}")))?;
        object.insert(name.to_string(), value);
    }
    if definite.is_none() {
        d.skip()?;
    }
    Ok(text(&Json::Object(object)))
}

/// The JSON of the `PParamsUpdate` of `era` (6 Conway, 7 Dijkstra), a map from the tag of a
/// parameter to its new value
/// (cardano-ledger 95b369053fd3, `Conway/PParams.hs`), written with the parameters' names. A tag
/// that no parameter has (12 to 15 were the decentralisation, the entropy, the protocol version
/// and the least UTxO value; 34 to 56 are only in Dijkstra) or that comes twice is an error, as in cardano-cli.
pub fn pparams_update_json(d: &mut Decoder<'_>, era: u8) -> Result<String, Error> {
    let mut object = BTreeMap::new();
    let mut left = d.map()?;
    while more(d, &mut left)? {
        let tag = d.u8()?;
        let parameter = match usize::from(tag) {
            i @ 0..=11 => HEAD.get(i),
            i @ 16..=24 => PLUTUS.get(i - 16),
            i @ 25..=33 => CONWAY_TAIL.get(i - 25),
            i @ 34.. if era >= 7 => DIJKSTRA_TAIL.get(i - 34),
            _ => None,
        };
        let Some(&(name, field)) = parameter else {
            return Err(Error::message(format!(
                "no protocol parameter has tag {tag}"
            )));
        };
        let value = read_field(d, field)
            .map_err(|e| Error::message(format!("protocol parameter {name}: {e}")))?;
        if object.insert(name.to_string(), value).is_some() {
            return Err(Error::message(format!("protocol parameter {name} twice")));
        }
    }
    Ok(text(&Json::Object(object)))
}

/// The JSON of the ratio `num / den`, `den` not 0.
pub fn bounded_ratio_json(num: u64, den: u64) -> String {
    text(&ratio_json(num, den))
}

fn text(json: &Json) -> String {
    let mut out = String::new();
    json.write(0, &mut out);
    out
}

/// The number of items before the break of an indefinite array, without consuming them.
fn count_to_break(d: &mut Decoder<'_>) -> Result<u64, Error> {
    let mut probe = d.probe();
    let mut n = 0;
    while probe.datatype()? != Type::Break {
        probe.skip()?;
        n += 1;
    }
    Ok(n)
}

fn read_field(d: &mut Decoder<'_>, field: Field) -> Result<Json, Error> {
    let int = |d: &mut Decoder<'_>| Ok::<_, Error>(Json::Atom(d.u64()?.to_string()));
    Ok(match field {
        Field::Int => int(d)?,
        Field::Ratio => ratio(d)?,
        Field::NullableRatio => match d.datatype()? {
            Type::Null => null(d)?,
            _ => ratio(d)?,
        },
        Field::MaybeInt => match d.datatype()? {
            Type::Null => null(d)?,
            Type::Array | Type::ArrayIndef => match d.array()? {
                Some(0) => Json::Atom("null".into()),
                Some(1) => int(d)?,
                _ => return Err(Error::message("not an optional number")),
            },
            _ => int(d)?,
        },
        Field::Version => named(d, &["major", "minor"], int)?,
        Field::ExUnits => named(d, &["memory", "steps"], int)?,
        Field::Prices => named(d, &["priceMemory", "priceSteps"], ratio)?,
        Field::Thresholds(names) => named(d, names, ratio)?,
        Field::Nonce => match (d.array()?, d.u8()?) {
            (Some(1), 0) => Json::Atom("null".into()),
            (Some(2), 1) => {
                let hash = d.bytes()?;
                if hash.len() != 32 {
                    return Err(Error::message("a nonce is 32 bytes"));
                }
                Json::Atom(format!("\"{}\"", hex::encode(hash)))
            }
            _ => return Err(Error::message("not a nonce")),
        },
        Field::CostModels => cost_models(d)?,
    })
}

fn null(d: &mut Decoder<'_>) -> Result<Json, Error> {
    d.null()?;
    Ok(Json::Atom("null".into()))
}

/// An array with one `item` per name.
fn named(
    d: &mut Decoder<'_>,
    names: &[&'static str],
    item: impl Fn(&mut Decoder<'_>) -> Result<Json, Error>,
) -> Result<Json, Error> {
    if d.array()? != Some(names.len() as u64) {
        return Err(Error::message(format!("expected {} values", names.len())));
    }
    let mut object = BTreeMap::new();
    for &name in names {
        object.insert(name.to_string(), item(d)?);
    }
    Ok(Json::Object(object))
}

/// `{language: [cost, ..]}`, and `{"Unknown": {number: [cost, ..]}}` for the languages that
/// cardano-cli does not know.
fn cost_models(d: &mut Decoder<'_>) -> Result<Json, Error> {
    let (mut models, mut unknown) = (BTreeMap::new(), BTreeMap::new());
    let mut left = d.map()?;
    while more(d, &mut left)? {
        let language = d.u8()?;
        // `array_iter` reads both framings and allocates only for items that are there.
        let costs = d.array_iter::<i64>()?.collect::<Result<Vec<_>, _>>()?;
        let name = match language {
            0 => "PlutusV1",
            1 => "PlutusV2",
            2 => "PlutusV3",
            3 => "PlutusV4",
            _ => {
                unknown.insert(language.to_string(), Json::List(costs));
                continue;
            }
        };
        models.insert(name.to_string(), Json::List(costs));
    }
    if !unknown.is_empty() {
        models.insert("Unknown".to_string(), Json::Object(unknown));
    }
    Ok(Json::Object(models))
}

/// Whether a map with `left` entries to go (`None`: until a break) has another one.
fn more(d: &mut Decoder<'_>, left: &mut Option<u64>) -> Result<bool, Error> {
    match left {
        Some(0) => Ok(false),
        Some(n) => {
            *n -= 1;
            Ok(true)
        }
        None if d.datatype()? == Type::Break => {
            d.skip()?;
            Ok(false)
        }
        None => Ok(true),
    }
}

/// `tag(30) [numerator, denominator]`.
fn ratio(d: &mut Decoder<'_>) -> Result<Json, Error> {
    if d.tag()? != Tag::new(30) || d.array()? != Some(2) {
        return Err(Error::message("not a ratio"));
    }
    let (num, den) = (d.u64()?, d.u64()?);
    if den == 0 {
        return Err(Error::message("a ratio with denominator 0"));
    }
    Ok(ratio_json(num, den))
}

/// `ToJSON (BoundedRatio b Word64)`: a decimal number if the ratio is one of at most
/// [`MAX_DECIMALS`] places, else the reduced fraction.
fn ratio_json(num: u64, den: u64) -> Json {
    for places in 0..=MAX_DECIMALS {
        // Below 2^64 * 10^18 < 2^124.
        let scaled = u128::from(num) * 10u128.pow(places);
        if scaled.is_multiple_of(u128::from(den)) {
            return Json::Atom(decimal(scaled / u128::from(den), places as usize));
        }
    }
    let (mut a, mut b) = (num, den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Json::Object(BTreeMap::from([
        ("denominator".to_string(), Json::Atom((den / a).to_string())),
        ("numerator".to_string(), Json::Atom((num / a).to_string())),
    ]))
}

/// `coefficient / 10^places` as aeson writes a `Scientific`: an integer without a point,
/// plain decimals from 0.1 to 10^7, and `d.dde-n` outside of that. `places` is the least
/// number of places, so the last digit is not 0 unless `places` is 0.
fn decimal(coefficient: u128, places: usize) -> String {
    let digits = coefficient.to_string();
    if places == 0 {
        return digits;
    }
    // The value is `0.<digits> * 10^exponent`.
    let exponent = digits.len() as i64 - places as i64;
    match exponent {
        0 => format!("0.{digits}"),
        1..=7 => {
            let (whole, fraction) = digits.split_at(exponent as usize);
            format!("{whole}.{fraction}")
        }
        _ => {
            let (first, rest) = digits.split_at(1);
            let rest = if rest.is_empty() { "0" } else { rest };
            format!("{first}.{rest}e{}", exponent - 1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tag has its parameter, and a tag of none or one that comes twice is refused.
    #[test]
    fn an_update_names_the_parameter_of_each_tag() {
        for (cbor, expected) in [
            (vec![0xa0], Some("{}")),
            (vec![0xa1, 0x00, 7], Some("{\n    \"txFeePerByte\": 7\n}")),
            (
                vec![0xbf, 0x18, 32, 7, 0xff],
                Some("{\n    \"dRepActivity\": 7\n}"),
            ),
            (vec![0xa1, 0x10, 7], Some("{\n    \"minPoolCost\": 7\n}")),
            (
                vec![0xa1, 0x18, 24, 7],
                Some("{\n    \"maxCollateralInputs\": 7\n}"),
            ),
            (vec![0xa1, 0x0c, 7], None),
            (vec![0xa1, 0x0f, 7], None),
            (
                vec![0xa1, 0x18, 34, 7],
                Some("{\n    \"maxRefScriptSizePerBlock\": 7\n}"),
            ),
            (
                vec![0xa2, 0x18, 38, 0xf6, 0x18, 53, 0xf6],
                Some("{\n    \"maxPledgeLeverage\": null,\n    \"perasBootstrapRound\": null\n}"),
            ),
            (
                vec![0xa2, 0x18, 53, 9, 0x18, 56, 7],
                Some("{\n    \"perasBootstrapRound\": 9,\n    \"refInputsCostPerDatumByte\": 7\n}"),
            ),
            (vec![0xa1, 0x18, 53, 0x82, 1, 2], None),
            (vec![0xa1, 0x18, 57, 7], None),
            (vec![0xa2, 0x00, 7, 0x00, 7], None),
            (vec![0xa1, 0x00], None),
            (vec![0xbf, 0x00, 7], None),
        ] {
            let json = pparams_update_json(&mut Decoder::new(&cbor), 7);
            assert_eq!(json.ok().as_deref(), expected, "{cbor:02x?}");
        }
        // The first of Dijkstra's parameters and the last of Conway's.
        for (tag, conway) in [(34, false), (32, true)] {
            for era in [6, 7] {
                let cbor = [0xa1, 0x18, tag, 7];
                let json = pparams_update_json(&mut Decoder::new(&cbor), era);
                assert_eq!(json.is_ok(), conway || era == 7, "{tag} in era {era}");
            }
        }
    }

    /// What cardano-cli 11.7.0.0 printed for these languages, in its order of the numbers as text.
    #[test]
    fn unknown_languages_are_under_unknown() {
        let cbor = [
            0xa5, 0x03, 0x82, 0x01, 0x02, 0x09, 0x81, 0x01, 0x0a, 0x9f, 0x02, 0xff, 0x18, 0x64,
            0x80, 0x18, 0xff, 0x81, 0x01,
        ];
        let mut out = String::new();
        let models = cost_models(&mut Decoder::new(&cbor)).unwrap();
        models.write(0, &mut out);
        out.retain(|c| !c.is_whitespace());
        assert_eq!(
            out,
            r#"{"PlutusV4":[1,2],"Unknown":{"10":[2],"100":[],"255":[1],"9":[1]}}"#
        );
    }

    /// Each expectation is what cardano-cli 11.7.0.0 printed for this ratio.
    #[test]
    fn ratios_are_written_as_cardano_cli_writes_them() {
        let e18 = 10u64.pow(18);
        for (num, den, expected) in [
            (3, 10, "0.3"),
            (3, 1000, "3.0e-3"),
            (2, 4, "0.5"),
            (577, 10_000, "5.77e-2"),
            (721, 10_000_000, "7.21e-5"),
            (99, 1000, "9.9e-2"),
            (1, 1_000_000_000, "1.0e-9"),
            (0, 1, "0"),
            (15, 1, "15"),
            (123_456_789, 1, "123456789"),
            (1 << 63, 1, "9223372036854775808"),
            (19_999_999, 2, "9999999.5"),
            (20_000_001, 2, "1.00000005e7"),
            (12_345_678_901, 2, "6.1728394505e9"),
            (e18 / 10 + 1, e18, "0.100000000000000001"),
        ] {
            assert_eq!(bounded_ratio_json(num, den), expected, "{num}/{den}");
        }
        for (num, den, n, d) in [
            (3, 9, "1", "3"),
            (
                e18 + 1,
                10 * e18,
                "1000000000000000001",
                "10000000000000000000",
            ),
            (1, 1 << 19, "1", "524288"),
        ] {
            assert_eq!(
                bounded_ratio_json(num, den),
                format!("{{\n    \"denominator\": {d},\n    \"numerator\": {n}\n}}"),
                "{num}/{den}"
            );
        }
    }
}
