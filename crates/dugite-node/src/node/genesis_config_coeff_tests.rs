//! The N2C `GetGenesisConfig` snapshot reports the genesis's own exact `activeSlotsCoeff`
//! (`sgActiveSlotsCoeff :: PositiveUnitInterval`, cardano-ledger `95b369053fd3`
//! `Shelley/Genesis.hs` L311), not a constant and not an f64 round trip.

use super::query::genesis_config_snapshot;
use crate::genesis::ShelleyGenesis;

const PREVIEW_SHELLEY: &str = include_str!("../../../../config/preview/shelley-genesis.json");

fn genesis_with(coeff: &str) -> ShelleyGenesis {
    let text = PREVIEW_SHELLEY.replace(
        "\"activeSlotsCoeff\": 0.05,",
        &format!("\"activeSlotsCoeff\": {coeff},"),
    );
    assert!(
        coeff == "0.05" || text != PREVIEW_SHELLEY,
        "fixture layout changed"
    );
    serde_json::from_str(&text).unwrap()
}

#[test]
fn the_genesis_config_reports_the_genesis_coefficient_exactly() {
    for (text, want) in [
        ("0.05", (1u64, 20u64)),
        ("0.0500001", (500_001, 10_000_000)),
        ("0.0000001", (1, 10_000_000)),
        (
            "0.30000000000000001",
            (30_000_000_000_000_001, 100_000_000_000_000_000),
        ),
        (r#"{"numerator": 1, "denominator": 3}"#, (1, 3)),
    ] {
        let snap = genesis_config_snapshot(&genesis_with(text));
        assert_eq!(
            (snap.active_slots_coeff_num, snap.active_slots_coeff_den),
            want,
            "activeSlotsCoeff = {text}"
        );
    }
}
