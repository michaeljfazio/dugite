//! Ouroboros Praos consensus: chain selection, epoch transitions, VRF leader checks,
//! and HFC era history tracking.

pub mod chain_fragment;
pub mod chain_selection;
pub mod epoch;
pub mod era_history;
pub mod forecast;
pub mod loe;
pub mod overlay;
pub mod peras_wire;
pub mod praos;
pub mod slot_leader;

pub use chain_selection::{
    ChainPreference, ChainSelection, CsjDissent, DensityWindow, GenesisDensityComparator,
};
pub use era_history::{Bound, EraHistory, EraParams, EraSummaryEntry, PastHorizonError};
pub use forecast::{forecast_for, OutsideForecastRange};
pub use overlay::{OBftSlot, OverlayContext};
pub use peras_wire::{
    decode_bound, decode_era_params, encode_bound, encode_era_params, BoundWire, EraParamsWire,
    PerasWireError,
};
pub use praos::{ConsensusError, CryptoVerificationParams, OuroborosPraos, ValidationMode};
pub use slot_leader::{compute_leader_schedule, LeaderSlot};

/// Compute the stability window in slots: `ceil(3 * k / f)`.
///
/// This is the maximum number of slots that the chain tip may lag behind the
/// wall-clock before a ledger-view forecast becomes impossible (Haskell:
/// `TraceNoLedgerView`).  Used by the forge loop to gate leader-election
/// attempts when the node is too far behind to produce a valid block.
///
/// # Reference
/// Haskell `forecastFor` in `Ouroboros.Consensus.NodeKernel.forkBlockForging`:
/// the forecast fails when `currentSlot >= tipSlot + 1 + stabilityWindow`.
/// `stabilityWindow = ceil(3 * k / f)`.
///
/// For preview / mainnet (k = 2160, f = 0.05) this equals **129 600 slots
/// (36 hours)**.
///
/// `f` is the EXACT genesis `activeSlotsCoeff` as a reduced ratio `(num, den)`, never a float:
/// Haskell `computeStabilityWindow k asc = ceiling $ (3 * fromIntegral k) /. f` with
/// `f = positiveUnitIntervalNonZeroRational . activeSlotVal $ asc` (cardano-ledger
/// 95b369053fd3, `Shelley/StabilityWindow.hs` L14-21).
///
/// Returns `u64::MAX` when `f` is zero or the window does not fit a `u64` (effectively
/// disabling the gate, which is safe).
pub fn stability_window_slots(k: u64, f: (u64, u64)) -> u64 {
    let (f_num, f_den) = f;
    if f_num == 0 || f_den == 0 {
        // Degenerate: disable the gate (caller treats u64::MAX as "no limit").
        return u64::MAX;
    }
    // ceil(3k / (num/den)) = ceil(3k * den / num), in u128 (3 * 2^64 * 2^64 < 2^130 would
    // overflow, so check the product).
    match 3u128
        .checked_mul(u128::from(k))
        .and_then(|p| p.checked_mul(u128::from(f_den)))
    {
        Some(prod) => u64::try_from(prod.div_ceil(u128::from(f_num))).unwrap_or(u64::MAX),
        None => u64::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::stability_window_slots;

    #[test]
    fn stability_window_slots_preview() {
        // Preview / mainnet: k=2160, f=1/20 -> 3*2160*20 = 129 600 exactly.
        assert_eq!(stability_window_slots(2160, (1, 20)), 129_600);
    }

    #[test]
    fn stability_window_slots_exact_for_real_world_coefficients() {
        for (k, f, expect) in [
            (2160u64, (1u64, 20u64), 129_600u64), // mainnet/preprod/preview
            (432, (1, 20), 25_920),               // preview k
            (10, (1, 10), 300),                   // devnet-style
            (10, (1, 5), 150),                    // devnet-style
            (2160, (1, 5), 32_400),
        ] {
            assert_eq!(stability_window_slots(k, f), expect, "k={k} f={f:?}");
        }
    }

    #[test]
    fn stability_window_slots_rounds_up() {
        // k=1, f=3/10 -> 3/0.3 = 10 exactly.
        assert_eq!(stability_window_slots(1, (3, 10)), 10);
        // k=1, f=7/10 -> 3/0.7 = 4.2857.. -> 5.
        assert_eq!(stability_window_slots(1, (7, 10)), 5);
    }

    #[test]
    fn stability_window_slots_zero_f_returns_max() {
        assert_eq!(stability_window_slots(2160, (0, 1)), u64::MAX);
    }

    #[test]
    fn stability_window_slots_exact_integer_math() {
        // f=49/1000 -> 3*2160*1000/49 = 132244.897.. -> 132245.
        assert_eq!(stability_window_slots(2160, (49, 1000)), 132_245);
        // f=7/100 -> 3*1000*100/7 = 42857.14.. -> 42858.
        assert_eq!(stability_window_slots(1000, (7, 100)), 42_858);
        assert_eq!(
            stability_window_slots(1_000_000_007, (1, 20)),
            60_000_000_420
        );
    }

    /// A coefficient with more than 6 significant decimals, and one that is not a short
    /// decimal at all (a `{numerator, denominator}` genesis value), are used exactly. The old
    /// f64 converter rounded the first to millionths and read the second as a different value.
    #[test]
    fn stability_window_slots_uses_the_exact_coefficient() {
        // f = 0.0500001 = 500001/10^7: 3*2160*10^7/500001 = 129599.74.. -> 129600.
        assert_eq!(stability_window_slots(2160, (500_001, 10_000_000)), 129_600);
        // f = 0.0499999 (49999.99.. below 0.05): 3*2160*10^7/499999 = 129600.26.. -> 129601.
        assert_eq!(stability_window_slots(2160, (499_999, 10_000_000)), 129_601);
        // f = 1/3: 3k/f = 9k.
        assert_eq!(stability_window_slots(2160, (1, 3)), 19_440);
        // f = 1e-7 (below the old converter's 5e-7 floor, which produced (0, 1) and panicked).
        assert_eq!(
            stability_window_slots(2160, (1, 10_000_000)),
            64_800_000_000
        );
    }
}
