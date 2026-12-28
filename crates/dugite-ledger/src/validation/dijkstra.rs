//! The rules for a transaction that Dijkstra changes, for what a transaction could already hold in
//! Conway.
//!
//! Source: cardano-ledger 12.0.1 (the ledger of cardano-node 12.0.1), paths below
//! `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra` unless they name another era; "Conway" is
//! 11.2.4. What Dijkstra adds to a transaction and has no rule here is refused before, see
//! `crate::eras::dijkstra_unjudged`.

use dugite_primitives::era::Era;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{Rational, Transaction};
use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{ToPrimitive, Zero};

// ---------------------------------------------------------------------------
// Reference scripts: limits and price
// ---------------------------------------------------------------------------

/// The most bytes of reference scripts a transaction may use, `ppMaxRefScriptSizePerTxG`:
/// constant in Conway (`Conway/PParams.hs:983`), a parameter in Dijkstra (key 35).
pub(crate) fn max_ref_script_size_per_tx(params: &ProtocolParameters) -> u64 {
    let of_dijkstra = params.dijkstra.as_ref();
    of_dijkstra.map_or(200 * 1024, |d| u64::from(d.max_ref_script_size_per_tx))
}

/// The same for a block, `ppMaxRefScriptSizePerBlockG` (`Conway/PParams.hs:982`; key 34).
pub(crate) fn max_ref_script_size_per_block(params: &ProtocolParameters) -> u64 {
    let of_dijkstra = params.dijkstra.as_ref();
    of_dijkstra.map_or(1024 * 1024, |d| u64::from(d.max_ref_script_size_per_block))
}

/// Whether LEDGER looks at the treasury value and the size of the reference scripts of `tx`.
///
/// Conway does so for a phase-2-valid transaction only (`Conway/Rules/Ledger.hs`, inside
/// `if tx ^. isPhase2ValidTxL == Phase2Valid`), Dijkstra for every one: `Rules/Ledger.hs:429-430`
/// stand before that branch (L433).
pub(crate) fn treasury_and_ref_scripts_are_checked(
    tx: &Transaction,
    params: &ProtocolParameters,
) -> bool {
    params.protocol_version_major >= 9 && (tx.is_valid || tx.era >= Era::Dijkstra)
}

/// `tierRefScriptFee` (`Conway/Tx.hs:132-152`) with any stride and multiplier: the price of a byte
/// is `base` for the first `stride` bytes and `multiplier` times that of the stride before for
/// each further one. The sum is exact and rounded down once.
pub(super) fn ref_script_fee(
    base: &Rational,
    stride: u32,
    multiplier: &Rational,
    size: u64,
) -> u64 {
    let ratio = |r: &Rational| BigRational::new(r.numerator.into(), r.denominator.max(1).into());
    let whole = |n: u64| BigRational::from_integer(BigInt::from(n));
    let (mut price, multiplier) = (ratio(base), ratio(multiplier));
    let stride = u64::from(stride.max(1));
    let (mut fee, mut left) = (BigRational::zero(), size);
    while left >= stride {
        fee += whole(stride) * &price;
        price *= &multiplier;
        left -= stride;
    }
    fee += whole(left) * price;
    fee.floor().to_integer().to_u64().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ratio(numerator: u64, denominator: u64) -> Rational {
        Rational {
            numerator,
            denominator,
        }
    }

    #[test]
    fn with_conways_stride_and_multiplier_the_price_is_conways() {
        for base in [ratio(15, 1), ratio(1, 7), ratio(0, 1)] {
            for size in [0, 1, 25_599, 25_600, 25_601, 204_800, 1_048_576] {
                assert_eq!(
                    ref_script_fee(&base, 25_600, &ratio(6, 5), size),
                    super::super::scripts::calculate_ref_script_tiered_fee_rational(
                        base.numerator,
                        base.denominator,
                        size
                    ),
                    "{base:?} {size}"
                );
            }
        }
    }

    /// 10 bytes at 1/3, 10 at 1/2, 5 at 3/4: 12 and 1/12, rounded down once.
    #[test]
    fn the_sum_is_rounded_down_not_its_parts() {
        let fee = |size| ref_script_fee(&ratio(1, 3), 10, &ratio(3, 2), size);
        assert_eq!([fee(9), fee(10), fee(20), fee(25)], [3, 3, 8, 12]);
    }
}
