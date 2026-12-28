//! The protocol parameters Dijkstra adds to Conway's, as cardano-node 12.0.1 has them.
//!
//! Source: cardano-ledger 12.0.1 `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/PParams.hs`,
//! `DijkstraPParams` and `eraPParams @DijkstraEra`. The fields stand here in the order of that
//! list, which is the order of positions 31 to 53 of the parameters' CBOR array and of the update
//! keys 34 to 56.
//!
//! A chain either has all of them (from the first Dijkstra block on) or none, so
//! [`crate::protocol_params::ProtocolParameters`] holds one `Option<DijkstraPParams>`.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use crate::transaction::{ExUnits, Rational};

/// Number of parameters Dijkstra adds.
pub const DIJKSTRA_PARAM_COUNT: usize = 23;

macro_rules! dijkstra_params {
    ($( $(#[$doc:meta])* $field:ident : $ty:ty ),+ $(,)?) => {
        /// Dijkstra's own protocol parameters, all of them present.
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub struct DijkstraPParams {
            $( $(#[$doc])* pub $field: $ty, )+
        }

        /// The Dijkstra part of a parameter update: a field is `None` when the update leaves it
        /// alone. The two parameters that may themselves be unset are `Some(None)` when the
        /// update unsets them (`null` on the wire).
        #[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub struct DijkstraParamUpdate {
            $( $(#[$doc])* pub $field: Option<$ty>, )+
        }

        impl DijkstraPParams {
            /// `dijkstraApplyPPUpdates` (PParams.hs) for these fields: what the update names is
            /// replaced, the rest stays.
            pub fn apply(&mut self, update: &DijkstraParamUpdate) {
                $( if let Some(v) = &update.$field { self.$field = v.clone(); } )+
            }
        }

        impl DijkstraParamUpdate {
            /// How many parameters the update names.
            pub fn len(&self) -> usize {
                0 $( + usize::from(self.$field.is_some()) )+
            }

            /// The parameters, when the update names every one of them.
            pub fn complete(self) -> Option<DijkstraPParams> {
                Some(DijkstraPParams { $( $field: self.$field?, )+ })
            }

            /// Whether the update names no Dijkstra parameter.
            pub fn is_empty(&self) -> bool {
                self.len() == 0
            }
        }

        impl From<DijkstraPParams> for DijkstraParamUpdate {
            /// The update that names every parameter.
            fn from(p: DijkstraPParams) -> Self {
                DijkstraParamUpdate { $( $field: Some(p.$field), )+ }
            }
        }
    };
}

dijkstra_params! {
    /// Key 34, `maxRefScriptSizePerBlock` (`Word32`), bytes.
    max_ref_script_size_per_block: u32,
    /// Key 35, `maxRefScriptSizePerTx` (`Word32`), bytes.
    max_ref_script_size_per_tx: u32,
    /// Key 36, `refScriptCostStride` (`NonZero Word32`), bytes.
    ref_script_cost_stride: NonZeroU32,
    /// Key 37, `refScriptCostMultiplier` (`PositiveInterval`).
    ref_script_cost_multiplier: Rational,
    /// Key 38, `maxPledgeLeverage` (`MaxPledgeLeverage`: a `NonNegativeInterval`, or unset).
    max_pledge_leverage: Option<Rational>,
    /// Key 39, `minPoolMargin` (`UnitInterval`).
    min_pool_margin: Rational,
    /// Key 40, `leiosAnnouncementPeriodLength` (`Milliseconds32`).
    leios_announcement_period_length: u32,
    /// Key 41, `leiosVotePeriodLength` (`Milliseconds32`).
    leios_vote_period_length: u32,
    /// Key 42, `leiosDiffusionPeriodLength` (`Milliseconds32`).
    leios_diffusion_period_length: u32,
    /// Key 43, `leiosCommitteeSize` (`Word16`).
    leios_committee_size: u16,
    /// Key 44, `leiosQuorumStakeThreshold` (`UnitInterval`).
    leios_quorum_stake_threshold: Rational,
    /// Key 45, `maxEndorserBlockReferencesSize` (`Word32`), bytes.
    max_endorser_block_references_size: u32,
    /// Key 46, `maxEndorserBlockTxsSize` (`Word32`), bytes.
    max_endorser_block_txs_size: u32,
    /// Key 47, `maxEndorserBlockExecutionUnits` (`OrdExUnits`).
    max_endorser_block_ex_units: ExUnits,
    /// Key 48, `maxRefScriptSizePerEndorserBlock` (`Word32`), bytes.
    max_ref_script_size_per_endorser_block: u32,
    /// Key 49, `perasMinCandidateBlockAge` (`SlotInterval`, a `Word32`).
    peras_min_candidate_block_age: u32,
    /// Key 50, `perasHealingFactor` (`PositiveInterval`).
    peras_healing_factor: Rational,
    /// Key 51, `perasCertBoost` (`Word16`).
    peras_cert_boost: u16,
    /// Key 52, `perasTargetCommitteeSize` (`Word16`).
    peras_target_committee_size: u16,
    /// Key 53, `perasBootstrapRound` (`StrictMaybe Word32`).
    peras_bootstrap_round: Option<u32>,
    /// Key 54, `perasQuorumThresholdSafetyMargin` (`UnitInterval`).
    peras_quorum_threshold_safety_margin: Rational,
    /// Key 55, `refInputsCostPerMultiAssetByte` (`CoinPerByte`), lovelace.
    ref_inputs_cost_per_multi_asset_byte: u64,
    /// Key 56, `refInputsCostPerDatumByte` (`CoinPerByte`), lovelace.
    ref_inputs_cost_per_datum_byte: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genesis::DijkstraGenesis;

    fn shipped() -> DijkstraPParams {
        DijkstraGenesis::shipped_for_tests().pparams
    }

    #[test]
    fn an_empty_update_changes_nothing_and_a_full_one_everything() {
        let mut p = shipped();
        p.apply(&DijkstraParamUpdate::default());
        assert_eq!(p, shipped());
        assert!(DijkstraParamUpdate::default().is_empty());

        let full = DijkstraParamUpdate::from(shipped());
        assert_eq!(full.len(), DIJKSTRA_PARAM_COUNT);
        assert_eq!(full.clone().complete(), Some(shipped()));
        let mut one_missing = full.clone();
        one_missing.peras_bootstrap_round = None;
        assert_eq!(one_missing.complete(), None);
        let mut other = shipped();
        other.peras_cert_boost += 1;
        other.max_pledge_leverage = Some(Rational {
            numerator: 2,
            denominator: 1,
        });
        other.apply(&full);
        assert_eq!(
            other,
            shipped(),
            "an explicit null unsets maxPledgeLeverage"
        );
    }
}
