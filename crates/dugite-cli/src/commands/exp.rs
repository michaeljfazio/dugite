//! `exp` of a `Float`, as the nearest `Double`.
//!
//! cardano-cli takes `exp` from the C library it is linked to. A C library may return the neighbour
//! of the nearest value, so cardano-cli itself can print another last digit on another platform. All
//! 200 values of `tests/fixtures/ledger_state/devnet.json` are the nearest ones, also those that lie
//! almost in the middle of two. `f64::exp` is the C library's as well, and would make our output
//! depend on the platform too.

use num_bigint::BigInt;
use std::sync::LazyLock;

/// The numbers below are integers, in units of 2^-160.
const BITS: i32 = 160;

static LN_2: LazyLock<BigInt> = LazyLock::new(|| {
    BigInt::parse_bytes(b"b17217f7d1cf79abc9e3b39803f2f6af40f34326", 16).expect("hex digits")
});

pub(super) fn exp(x: f32) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    // The largest `Double` is about e^709.8, and half of the smallest e^-745.1.
    if x > 710.0 {
        return f64::INFINITY;
    }
    if x < -746.0 {
        return 0.0;
    }
    // x = power * ln 2 + rest, with 0 <= rest < ln 2
    let bits = x.to_bits();
    let exponent = ((bits >> 23) & 0xff) as i32;
    let mantissa = (bits & 0x7f_ffff) | if exponent == 0 { 0 } else { 0x80_0000 };
    let mut fixed = BigInt::from(mantissa) << (exponent.max(1) + BITS - 150);
    if x.is_sign_negative() {
        fixed = -fixed;
    }
    let mut power = i32::try_from(&fixed / &*LN_2).expect("at most 1077");
    let mut rest = fixed - power * &*LN_2;
    if rest < BigInt::ZERO {
        power -= 1;
        rest += &*LN_2;
    }
    if power > 1023 {
        return f64::INFINITY;
    }

    // e^rest, from 1 to 2, is the sum of rest^n / n!
    let mut term = BigInt::from(1) << BITS;
    let mut sum = term.clone();
    let mut n = 1;
    while term > BigInt::ZERO {
        term = ((term * &rest) >> BITS) / n;
        sum += &term;
        n += 1;
    }

    // Round to 53 bits, or to fewer below the smallest normal number. Apart from e^0 no value lies
    // in the middle of two.
    let drop = BITS - 52 + (-1022 - power).max(0);
    let half = BigInt::from(1) << (drop - 1);
    let mantissa = u64::try_from((sum + half) >> drop).expect("at most 2^53");
    // The leading bit of a normal number adds 1 to the exponent.
    let exponent = u64::try_from(power + 1022).unwrap_or(0);
    f64::from_bits((exponent << 52) + mantissa)
}

#[cfg(test)]
mod tests {
    use super::exp;

    /// The expected values are those of a calculation with 120 digits.
    #[test]
    fn exp_is_the_nearest_double() {
        for (x, expected) in [
            (0.0, 1.0),
            (-0.0, 1.0),
            (1.0, std::f64::consts::E),
            (-1.0, 0.36787944117144233),
            (0.5, 1.6487212707001282),
            (366.1864, 1.078284746722311e159),
            (260.68802, 1.6419807550037136e113),
            (359.16257, 9.60110047383195e155),
            (384.10107, 6.500953001294955e166),
            (346.25092, 2.370620127839306e150),
            (709.78265, 1.7975869216783372e308),
            (709.7827, f64::INFINITY),
            (-708.4, 2.2170649534411324e-308),
            (-745.1332, 5e-324),
            (-744.4, 5e-324),
            (709.7828, f64::INFINITY),
            (f32::MAX, f64::INFINITY),
            (f32::INFINITY, f64::INFINITY),
            (-745.13324, 0.0),
            (f32::MIN, 0.0),
            (f32::NEG_INFINITY, 0.0),
        ] {
            assert_eq!(exp(x), expected, "{x:?}");
        }
        assert!(exp(f32::NAN).is_nan());
    }
}
