//! The Dijkstra genesis file (`dijkstra-genesis.json`), read as cardano-node 12.0.1 reads it.
//!
//! The file carries the values the hard fork to protocol version 12 gives to the parameters
//! Conway does not have. cardano-ledger 12.0.1 `Dijkstra/Genesis.hs`: `DijkstraGenesis` is a
//! newtype over `UpgradeDijkstraPParams Identity`, so the fields stand at the top level of the
//! document. `Dijkstra/PParams.hs`, `instance FromJSON (UpgradeDijkstraPParams Identity)`:
//!
//! - every field is required (`.:`), except `maxPledgeLeverage` (`.:?`, absent and `null` are the
//!   same). `perasBootstrapRound` may be `null` but not absent;
//! - `plutusV4CostModel` is read by `parseCostModelAsArray False PlutusV4`: an array of exactly
//!   369 `Int64` (`costModelInitParamCount`, `Plutus/CostModels.hs`);
//! - keys it does not know are ignored (aeson `withObject`), so a misspelt `maxPledgeLeverage`
//!   passes there and here. [`DijkstraGenesis::unknown_keys`] is what the node warns about.
//!
//! The hash that pins the file is Blake2b-256 of its bytes, as for the Shelley, Alonzo and Conway
//! geneses (cardano-node 12.0.1 `Protocol/Dijkstra.hs` `readGenesis = readGenesisAny`).

use std::num::NonZeroU32;

use super::ratio::{
    parse_aeson_bounded, parse_aeson_integer, parse_bounded_ratio_word64, FirstOfEachKey,
    RatioBounds,
};
use crate::dijkstra_params::DijkstraPParams;
use crate::protocol_params::ProtocolParameters;
use crate::transaction::{ExUnits, Rational};

/// `costModelInitParamCount PlutusV4` (cardano-ledger 12.0.1 `Plutus/CostModels.hs`).
pub const PLUTUS_V4_GENESIS_PARAM_COUNT: usize = 369;

const KNOWN_KEYS: [&str; 24] = [
    "maxRefScriptSizePerBlock",
    "maxRefScriptSizePerTx",
    "refScriptCostStride",
    "refScriptCostMultiplier",
    "maxPledgeLeverage",
    "minPoolMargin",
    "plutusV4CostModel",
    "leiosAnnouncementPeriodLength",
    "leiosVotePeriodLength",
    "leiosDiffusionPeriodLength",
    "leiosCommitteeSize",
    "leiosQuorumStakeThreshold",
    "maxEndorserBlockReferencesSize",
    "maxEndorserBlockTxsSize",
    "maxEndorserBlockExecutionUnits",
    "maxRefScriptSizePerEndorserBlock",
    "perasMinCandidateBlockAge",
    "perasHealingFactor",
    "perasCertBoost",
    "perasTargetCommitteeSize",
    "perasBootstrapRound",
    "perasQuorumThresholdSafetyMargin",
    "refInputsCostPerMultiAssetByte",
    "refInputsCostPerDatumByte",
];

/// A Dijkstra genesis file: `UpgradeDijkstraPParams Identity`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DijkstraGenesis {
    /// The parameters Dijkstra adds.
    pub pparams: DijkstraPParams,
    /// The PlutusV4 cost model that joins the chain's cost models at the fork.
    pub plutus_v4_cost_model: Vec<i64>,
}

/// Why a Dijkstra genesis file was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DijkstraGenesisError {
    #[error("not a JSON object: {0}")]
    NotAnObject(String),
    #[error("key \"{0}\" not found")]
    Missing(&'static str),
    #[error("{0}: {1}")]
    Field(&'static str, String),
}

struct Document(FirstOfEachKey);

impl Document {
    fn read<T>(
        &self,
        key: &'static str,
        parse: impl FnOnce(&str) -> Result<T, String>,
    ) -> Result<T, DijkstraGenesisError> {
        let raw = self
            .0
             .0
            .get(key)
            .ok_or(DijkstraGenesisError::Missing(key))?;
        parse(raw.get().trim()).map_err(|e| DijkstraGenesisError::Field(key, e))
    }

    fn ratio(&self, key: &'static str, b: RatioBounds) -> Result<Rational, DijkstraGenesisError> {
        self.read(key, |t| Ok(parse_bounded_ratio_word64(t, b)?.to_rational()))
    }
}

impl DijkstraGenesis {
    /// Read the text of a `dijkstra-genesis.json`.
    pub fn from_json_str(text: &str) -> Result<Self, DijkstraGenesisError> {
        let doc = Document::of(text)?;
        let max_pledge_leverage = match doc.read("maxPledgeLeverage", |t| {
            if t == "null" {
                return Ok(None);
            }
            Ok(Some(
                parse_bounded_ratio_word64(t, RatioBounds::NonNegative)?.to_rational(),
            ))
        }) {
            Err(DijkstraGenesisError::Missing(_)) => None,
            read => read?,
        };
        let pparams = DijkstraPParams {
            max_ref_script_size_per_block: doc
                .read("maxRefScriptSizePerBlock", parse_aeson_bounded)?,
            max_ref_script_size_per_tx: doc.read("maxRefScriptSizePerTx", parse_aeson_bounded)?,
            ref_script_cost_stride: doc.read("refScriptCostStride", |t| {
                NonZeroU32::new(parse_aeson_bounded(t)?).ok_or_else(|| "must not be zero".into())
            })?,
            ref_script_cost_multiplier: doc
                .ratio("refScriptCostMultiplier", RatioBounds::Positive)?,
            max_pledge_leverage,
            min_pool_margin: doc.ratio("minPoolMargin", RatioBounds::Unit)?,
            leios_announcement_period_length: doc
                .read("leiosAnnouncementPeriodLength", parse_aeson_bounded)?,
            leios_vote_period_length: doc.read("leiosVotePeriodLength", parse_aeson_bounded)?,
            leios_diffusion_period_length: doc
                .read("leiosDiffusionPeriodLength", parse_aeson_bounded)?,
            leios_committee_size: doc.read("leiosCommitteeSize", parse_aeson_bounded)?,
            leios_quorum_stake_threshold: doc
                .ratio("leiosQuorumStakeThreshold", RatioBounds::Unit)?,
            max_endorser_block_references_size: doc
                .read("maxEndorserBlockReferencesSize", parse_aeson_bounded)?,
            max_endorser_block_txs_size: doc
                .read("maxEndorserBlockTxsSize", parse_aeson_bounded)?,
            max_endorser_block_ex_units: doc
                .read("maxEndorserBlockExecutionUnits", parse_ex_units)?,
            max_ref_script_size_per_endorser_block: doc
                .read("maxRefScriptSizePerEndorserBlock", parse_aeson_bounded)?,
            peras_min_candidate_block_age: doc
                .read("perasMinCandidateBlockAge", parse_aeson_bounded)?,
            peras_healing_factor: doc.ratio("perasHealingFactor", RatioBounds::Positive)?,
            peras_cert_boost: doc.read("perasCertBoost", parse_aeson_bounded)?,
            peras_target_committee_size: doc
                .read("perasTargetCommitteeSize", parse_aeson_bounded)?,
            peras_bootstrap_round: doc.read("perasBootstrapRound", |t| {
                if t == "null" {
                    return Ok(None);
                }
                parse_aeson_bounded(t).map(Some)
            })?,
            peras_quorum_threshold_safety_margin: doc
                .ratio("perasQuorumThresholdSafetyMargin", RatioBounds::Unit)?,
            ref_inputs_cost_per_multi_asset_byte: doc
                .read("refInputsCostPerMultiAssetByte", parse_aeson_bounded)?,
            ref_inputs_cost_per_datum_byte: doc
                .read("refInputsCostPerDatumByte", parse_aeson_bounded)?,
        };
        Ok(DijkstraGenesis {
            pparams,
            plutus_v4_cost_model: doc.read("plutusV4CostModel", parse_v4_cost_model)?,
        })
    }

    /// The top-level keys of the document that no field has. cardano-node ignores them without a
    /// word; sorted, for a warning.
    pub fn unknown_keys(text: &str) -> Vec<String> {
        let Ok(Document(FirstOfEachKey(fields))) = Document::of(text) else {
            return Vec::new();
        };
        let mut unknown: Vec<String> = fields
            .into_keys()
            .filter(|k| !KNOWN_KEYS.contains(&k.as_str()))
            .collect();
        unknown.sort_unstable();
        unknown
    }

    /// `upgradeDijkstraPParams` (cardano-ledger 12.0.1, `Dijkstra/PParams.hs:594-666`): Conway's
    /// parameters stay, Dijkstra's own and the PlutusV4 cost model come from this genesis. The
    /// protocol version is not changed here.
    pub fn upgrade(&self, params: &mut ProtocolParameters) {
        params.dijkstra = Some(self.pparams.clone());
        params.cost_models.plutus_v4 = Some(self.plutus_v4_cost_model.clone());
    }

    /// The file cardano-node 12.0.1 ships, the same for mainnet, preprod and preview. For tests:
    /// a node reads the file its configuration names.
    #[doc(hidden)]
    pub fn shipped_for_tests() -> Self {
        Self::from_json_str(include_str!("../../tests/fixtures/dijkstra-genesis.json"))
            .expect("the shipped Dijkstra genesis is valid")
    }
}

impl Document {
    fn of(text: &str) -> Result<Self, DijkstraGenesisError> {
        serde_json::from_str(text)
            .map(Document)
            .map_err(|e| DijkstraGenesisError::NotAnObject(e.to_string()))
    }
}

/// `parseCostModelAsArray False PlutusV4` (`Plutus/CostModels.hs`).
fn parse_v4_cost_model(text: &str) -> Result<Vec<i64>, String> {
    let raw: Vec<Box<serde_json::value::RawValue>> =
        serde_json::from_str(text).map_err(|e| format!("expected an array: {e}"))?;
    if raw.len() != PLUTUS_V4_GENESIS_PARAM_COUNT {
        return Err(format!(
            "Number of parameters supplied {} does not match the expected number of \
             {PLUTUS_V4_GENESIS_PARAM_COUNT}",
            raw.len()
        ));
    }
    raw.iter().map(|n| parse_aeson_bounded(n.get())).collect()
}

/// `instance FromJSON ExUnits` (`Plutus/ExUnits.hs`): `memory` or, failing that, `exUnitsMem`; the
/// same for `steps` and `exUnitsSteps`; each a `Natural` within `Word64`.
fn parse_ex_units(text: &str) -> Result<ExUnits, String> {
    let FirstOfEachKey(fields) = serde_json::from_str(text).map_err(|e| format!("exUnits: {e}"))?;
    let one = |key: &str| {
        let raw = fields
            .get(key)
            .ok_or_else(|| format!("key \"{key}\" not found"))?;
        parse_aeson_integer(raw.get()).and_then(|n| {
            if n < num_bigint::BigInt::ZERO {
                return Err(format!("{key} is negative"));
            }
            Ok(n)
        })
    };
    let either = |key: &str, other: &str| {
        let n = one(key).or_else(|e| one(other).map_err(|_| e))?;
        u64::try_from(n).map_err(|_| format!("{key} is above the Word64 range"))
    };
    Ok(ExUnits {
        mem: either("memory", "exUnitsMem")?,
        steps: either("steps", "exUnitsSteps")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::blake2b_256;

    const SHIPPED: &str = include_str!("../../tests/fixtures/dijkstra-genesis.json");
    const LEDGER_GOLDEN: &str =
        include_str!("../../tests/fixtures/dijkstra-genesis-ledger-golden.json");

    fn r(numerator: u64, denominator: u64) -> Rational {
        Rational {
            numerator,
            denominator,
        }
    }

    /// The shipped file with `key` set to the JSON text `value`, or without the key.
    fn with(key: &str, value: Option<&str>) -> String {
        let FirstOfEachKey(mut fields) = serde_json::from_str(SHIPPED).unwrap();
        assert!(fields.remove(key).is_some() || value.is_some(), "{key}");
        let mut out: Vec<String> = fields
            .iter()
            .map(|(k, v)| format!("{k:?}: {}", v.get()))
            .collect();
        out.extend(value.map(|v| format!("{key:?}: {v}")));
        format!("{{ {} }}", out.join(", "))
    }

    fn parse(key: &str, value: &str) -> Result<DijkstraGenesis, DijkstraGenesisError> {
        DijkstraGenesis::from_json_str(&with(key, Some(value)))
    }

    /// Every value of the file cardano-node 12.0.1 ships, against the file read by eye, and the
    /// hash the shipped configurations pin.
    #[test]
    fn the_shipped_file_is_read_field_by_field() {
        let g = DijkstraGenesis::from_json_str(SHIPPED).unwrap();
        assert_eq!(
            g.pparams,
            DijkstraPParams {
                max_ref_script_size_per_block: 1_048_576,
                max_ref_script_size_per_tx: 204_800,
                ref_script_cost_stride: NonZeroU32::new(25_600).unwrap(),
                ref_script_cost_multiplier: r(6, 5),
                max_pledge_leverage: None,
                min_pool_margin: r(0, 1),
                leios_announcement_period_length: 1_000,
                leios_vote_period_length: 4_000,
                leios_diffusion_period_length: 7_000,
                leios_committee_size: 600,
                leios_quorum_stake_threshold: r(3, 4),
                max_endorser_block_references_size: 40_000,
                max_endorser_block_txs_size: 260_000,
                max_endorser_block_ex_units: ExUnits {
                    mem: 720_000_000,
                    steps: 200_000_000_000,
                },
                max_ref_script_size_per_endorser_block: 4_000_000,
                peras_min_candidate_block_age: 90,
                peras_healing_factor: r(1, 2),
                peras_cert_boost: 15,
                peras_target_committee_size: 800,
                peras_bootstrap_round: None,
                peras_quorum_threshold_safety_margin: r(1, 20),
                ref_inputs_cost_per_multi_asset_byte: 0,
                ref_inputs_cost_per_datum_byte: 0,
            }
        );
        assert_eq!(g.plutus_v4_cost_model.len(), 369);
        assert_eq!(g.plutus_v4_cost_model[..3], [100_788, 420, 1]);
        assert_eq!(g.plutus_v4_cost_model[366..], [57_932, 32, 36]);
        assert!(DijkstraGenesis::unknown_keys(SHIPPED).is_empty());
        assert_eq!(
            blake2b_256(SHIPPED.as_bytes()).to_hex(),
            "f1d98b8cc0e1f7bbd628c5cb5f7accf8f3c6496027d4d71e5d85374cbdd15ee3"
        );
    }

    /// cardano-ledger 12.0.1 `eras/dijkstra/impl/golden/dijkstra-genesis.json`, whose values
    /// differ from the shipped file's where both could be read the wrong way round.
    #[test]
    fn the_ledgers_golden_file_is_read() {
        let p = DijkstraGenesis::from_json_str(LEDGER_GOLDEN)
            .unwrap()
            .pparams;
        assert_eq!(p.min_pool_margin, r(3, 200));
        assert_eq!(p.leios_committee_size, 900);
        assert_eq!(p.max_endorser_block_references_size, 100_000);
        assert_eq!(p.max_endorser_block_txs_size, 1_000_000);
        assert_eq!(p.max_ref_script_size_per_endorser_block, 4_194_304);
        assert_eq!(p.peras_bootstrap_round, Some(0));
    }

    /// The refusals and the leniencies of the aeson parsers.
    #[test]
    fn every_field_is_required_but_the_leverage() {
        for key in KNOWN_KEYS {
            let read = DijkstraGenesis::from_json_str(&with(key, None));
            if key == "maxPledgeLeverage" {
                assert_eq!(read.unwrap().pparams.max_pledge_leverage, None);
            } else {
                assert_eq!(read, Err(DijkstraGenesisError::Missing(key)));
            }
            // `null` is a value for the two optional parameters only.
            let null = parse(key, "null");
            if matches!(key, "maxPledgeLeverage" | "perasBootstrapRound") {
                assert!(null.is_ok(), "{key}: {null:?}");
            } else {
                assert!(null.is_err(), "{key}");
            }
        }
        let extra = with("futureField", Some("42"));
        assert!(DijkstraGenesis::from_json_str(&extra).is_ok());
        assert_eq!(DijkstraGenesis::unknown_keys(&extra), ["futureField"]);
    }

    #[test]
    fn numbers_hold_their_haskell_types() {
        for (key, max) in [
            ("maxRefScriptSizePerBlock", u64::from(u32::MAX)),
            ("maxRefScriptSizePerTx", u64::from(u32::MAX)),
            ("refScriptCostStride", u64::from(u32::MAX)),
            ("leiosAnnouncementPeriodLength", u64::from(u32::MAX)),
            ("leiosVotePeriodLength", u64::from(u32::MAX)),
            ("leiosDiffusionPeriodLength", u64::from(u32::MAX)),
            ("leiosCommitteeSize", u64::from(u16::MAX)),
            ("maxEndorserBlockReferencesSize", u64::from(u32::MAX)),
            ("maxEndorserBlockTxsSize", u64::from(u32::MAX)),
            ("maxRefScriptSizePerEndorserBlock", u64::from(u32::MAX)),
            ("perasMinCandidateBlockAge", u64::from(u32::MAX)),
            ("perasCertBoost", u64::from(u16::MAX)),
            ("perasTargetCommitteeSize", u64::from(u16::MAX)),
            ("perasBootstrapRound", u64::from(u32::MAX)),
            ("refInputsCostPerMultiAssetByte", u64::MAX),
            ("refInputsCostPerDatumByte", u64::MAX),
        ] {
            assert!(parse(key, &max.to_string()).is_ok(), "{key} {max}");
            let above = (u128::from(max) + 1).to_string();
            for refused in [above.as_str(), "-1", "1.5", "\"1\"", "1e400", "[]"] {
                assert!(parse(key, refused).is_err(), "{key} {refused}");
            }
            // aeson reads any number with an integral value.
            assert!(parse(key, "1.0e1").is_ok(), "{key}");
        }
        assert!(parse("refScriptCostStride", "0").is_err());
        assert!(parse("leiosCommitteeSize", "0").is_ok());
    }

    #[test]
    fn ratios_hold_their_bounds() {
        for key in ["refScriptCostMultiplier", "perasHealingFactor"] {
            assert!(parse(key, "18446744073709551615").is_ok(), "{key}");
            assert!(parse(key, "0.0000000000000000001").is_ok(), "{key}");
            assert!(parse(key, "0").is_err(), "{key}");
            assert!(parse(key, "-1.2").is_err(), "{key}");
        }
        for key in [
            "minPoolMargin",
            "leiosQuorumStakeThreshold",
            "perasQuorumThresholdSafetyMargin",
        ] {
            assert!(parse(key, "0").is_ok(), "{key}");
            assert!(parse(key, "1").is_ok(), "{key}");
            assert!(parse(key, "1.0000001").is_err(), "{key}");
            assert!(
                parse(key, r#"{ "numerator": 1, "denominator": 0 }"#).is_err(),
                "{key}"
            );
        }
        // `NonNegativeInterval`: the parser takes a leverage below 1, only an update refuses it.
        let half = parse("maxPledgeLeverage", "0.5").unwrap();
        assert_eq!(half.pparams.max_pledge_leverage, Some(r(1, 2)));
        assert!(parse("maxPledgeLeverage", "-1").is_err());
        // Read from the text, not through an `f64`.
        let exact = parse("refScriptCostMultiplier", "1.2000000000000000001").unwrap();
        assert_eq!(
            exact.pparams.ref_script_cost_multiplier,
            r(12_000_000_000_000_000_001, 10_000_000_000_000_000_000)
        );
    }

    #[test]
    fn the_cost_model_has_exactly_369_int64() {
        let costs = |n: usize| format!("[{}]", vec!["1"; n].join(","));
        assert!(parse("plutusV4CostModel", &costs(369)).is_ok());
        for refused in [costs(368), costs(370), "{}".into()] {
            assert!(parse("plutusV4CostModel", &refused).is_err());
        }
        let one = |v: &str| costs(369).replacen('1', v, 1);
        assert!(parse("plutusV4CostModel", &one("-9223372036854775808")).is_ok());
        for refused in ["9223372036854775808", "1.5", "null"] {
            assert!(
                parse("plutusV4CostModel", &one(refused)).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn execution_units_take_either_spelling() {
        let key = "maxEndorserBlockExecutionUnits";
        let units = |t: &str| parse(key, t).map(|g| g.pparams.max_endorser_block_ex_units);
        let want = ExUnits { mem: 1, steps: 2 };
        assert_eq!(units(r#"{"memory": 1, "steps": 2}"#), Ok(want));
        assert_eq!(units(r#"{"exUnitsMem": 1, "exUnitsSteps": 2}"#), Ok(want));
        assert_eq!(
            units(r#"{"memory": -1, "exUnitsMem": 1, "steps": 2}"#),
            Ok(want)
        );
        for refused in [
            r#"{"memory": 1}"#,
            r#"{"memory": -1, "steps": 2}"#,
            r#"{"memory": 18446744073709551616, "steps": 2}"#,
            "[1, 2]",
        ] {
            assert!(units(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_document_that_is_no_object_is_refused() {
        for text in ["", "[]", "null", "{", "{} {}"] {
            assert!(
                matches!(
                    DijkstraGenesis::from_json_str(text),
                    Err(DijkstraGenesisError::NotAnObject(_))
                ),
                "{text}"
            );
        }
    }
}
