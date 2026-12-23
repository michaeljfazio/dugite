//! Genesis ratios, read from the exact JSON text as Haskell reads them.

use std::collections::HashMap;

use num_bigint::{BigInt, BigUint};
use serde::Deserialize;

use crate::transaction::Rational;

/// An Alonzo genesis execution price: Haskell `NonNegativeInterval`, i.e.
/// `BoundedRatio NonNegativeInterval Word64` in `[0, maxBound :: Word64]`,
/// held as the exact reduced fraction.
///
/// The JSON value is read as its exact text (`RawValue`), never through
/// `f64`, and parsed by Haskell's rules (cardano-ledger 95b369053fd3,
/// `libs/cardano-ledger-core/src/Cardano/Ledger/BaseTypes.hs` lines 438-463):
///
/// ```haskell
/// instance Bounded (BoundedRatio b Word64) => FromJSON (BoundedRatio b Word64) where
///   parseJSON = \case
///     rational@(Object _) -> parseWith fromRationalEither rational
///     sci -> parseWith fromScientificBoundedRatioWord64 sci
/// ```
///
/// A refused price is a refused genesis. The node must not start on a price
/// that differs from the one Haskell would load, nor on one Haskell would not
/// load at all. Reading through `f64` did both: `0.10000000000000000000001`
/// loaded as 1/10 (Haskell: too precise), `18446744073709551615` was refused
/// (Haskell: accepted), and `33333333333333334000000000000000` loaded as
/// `3689348814741910323/200000`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Box<serde_json::value::RawValue>")]
pub struct AlonzoRational {
    numerator: u64,
    denominator: u64,
}

/// The Haskell type a genesis ratio is parsed as; they share `FromJSON (BoundedRatio b Word64)`
/// and differ only in `Bounded`:
///
/// * `NonNegativeInterval`: `[0, maxBound % 1]` (a0, Alonzo prices)
/// * `UnitInterval`: `[0, 1]` (rho, tau, decentralisationParam, every voting threshold)
/// * `PositiveUnitInterval`: `[1 % 10^19, 1]` (activeSlotsCoeff)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RatioBounds {
    NonNegative,
    Unit,
    PositiveUnit,
    /// `PositiveInterval`: `[1 % 10^19, maxBound % 1]` (Dijkstra `refScriptCostMultiplier`)
    Positive,
}

impl TryFrom<Box<serde_json::value::RawValue>> for AlonzoRational {
    type Error = String;

    fn try_from(raw: Box<serde_json::value::RawValue>) -> std::result::Result<Self, Self::Error> {
        parse_bounded_ratio_word64(raw.get(), RatioBounds::NonNegative)
    }
}

/// Haskell `FromJSON (BoundedRatio b Word64)` on the exact JSON text of the value, for the
/// interval type `bounds` names (`NonNegativeInterval`, `UnitInterval` or
/// `PositiveUnitInterval`). The genesis fuzz target compares it with an independent reference.
pub fn parse_bounded_ratio_word64(
    text: &str,
    bounds: RatioBounds,
) -> std::result::Result<AlonzoRational, String> {
    let text = text.trim();
    if text.starts_with('{') {
        return parse_bounded_ratio_object(text, bounds);
    }
    let n = ExactDecimal::parse(text)
        .ok_or_else(|| format!("Value is not a number: {text}"))?
        .normalize();
    // `fromScientificBoundedRatioWord64 (normalize -> sci)`:
    //   | coeff < 0 = failWith "negative" sci
    //   | exp10 <= 0 = do
    //       when (exp10 < -maxDecimalsWord64) $ failWith "too precise" sci
    //       fromRationalEither (coeff % (10 ^ negate exp10))
    //   | otherwise = do
    //       when (maxDecimalsWord64 < exp10) $ failWith "too big" sci
    //       fromRationalEither (coeff * 10 ^ exp10 % 1)
    // with `maxDecimalsWord64 = 19` (BaseTypes.hs 209-210). A zero coefficient
    // normalises to 0e0, so -0 is 0.
    if n.coeff == BigUint::ZERO {
        return bounded_ratio(BigInt::ZERO, BigInt::from(1u8), text, bounds);
    }
    if n.negative {
        return Err(format!("Value is negative: {text}"));
    }
    let coeff = BigInt::from(n.coeff);
    if n.exp10 <= 0 {
        if n.exp10 < -19 {
            return Err(format!("Value is too precise: {text}"));
        }
        bounded_ratio(
            coeff,
            BigInt::from(10u8).pow(n.exp10.unsigned_abs() as u32),
            text,
            bounds,
        )
    } else {
        if n.exp10 > 19 {
            return Err(format!("Value is too big: {text}"));
        }
        bounded_ratio(
            coeff * BigInt::from(10u8).pow(n.exp10 as u32),
            BigInt::from(1u8),
            text,
            bounds,
        )
    }
}

/// The object spelling: aeson's `FromJSON (Ratio Integer)`
///
/// ```haskell
/// objParser = withObject "Rational" $ \obj -> do
///     numerator <- obj .: "numerator"
///     denominator <- obj .: "denominator"
///     if denominator == 0
///     then fail "Ratio denominator was 0"
///     else pure $ numerator % denominator
/// ```
///
/// then `fromRationalEither` on the reduced fraction. Each field is an aeson
/// `Integer` (`parseIntegral`): any JSON number whose value is integral
/// (`1e3`, `1.0`, negatives), with the parsed exponent bounded to +-1024.
fn parse_bounded_ratio_object(
    text: &str,
    bounds: RatioBounds,
) -> std::result::Result<AlonzoRational, String> {
    let fields: HashMap<String, Box<serde_json::value::RawValue>> =
        serde_json::from_str(text).map_err(|e| format!("Rational object: {e}"))?;
    let field = |name: &str| -> std::result::Result<BigInt, String> {
        let raw = fields
            .get(name)
            .ok_or_else(|| format!("Rational object: key \"{name}\" not found"))?;
        let raw = raw.get().trim();
        let d = ExactDecimal::parse(raw)
            .ok_or_else(|| format!("Rational {name}: expected Number, got {raw}"))?;
        // `withBoundedScientific_`: the exponent as parsed, before normalising.
        if d.exp10.abs() > 1024 {
            return Err(format!(
                "Rational {name}: found a number with exponent {}, but it must not be \
                 greater than 1024 or less than -1024",
                d.exp10
            ));
        }
        // `floatingOrInteger`: integral after normalising, or refused.
        let n = d.normalize();
        if n.exp10 < 0 {
            return Err(format!("Rational {name}: unexpected floating number {raw}"));
        }
        let magnitude = BigInt::from(n.coeff) * BigInt::from(10u8).pow(n.exp10 as u32);
        Ok(if n.negative { -magnitude } else { magnitude })
    };
    let numerator = field("numerator")?;
    let denominator = field("denominator")?;
    if denominator == BigInt::ZERO {
        return Err(format!("Ratio denominator was 0: {text}"));
    }
    bounded_ratio(numerator, denominator, text, bounds)
}

/// `n % d` (reduced, denominator positive), then Haskell `fromRationalEither`:
/// `fromRationalBoundedRatio` refuses a numerator or denominator outside
/// `Word64` (BaseTypes.hs 353-364), and `fromRatioBoundedRatio` a value outside
/// `[0, maxBound % 1]`, which a `Word64` numerator over a positive `Word64`
/// denominator already satisfies.
fn bounded_ratio(
    n: BigInt,
    d: BigInt,
    text: &str,
    bounds: RatioBounds,
) -> std::result::Result<AlonzoRational, String> {
    let (mut n, mut d) = (n, d);
    if d < BigInt::ZERO {
        n = -n;
        d = -d;
    }
    let g = gcd_bigint(n.magnitude().clone(), d.magnitude().clone());
    if g > BigUint::from(1u8) {
        let g = BigInt::from(g);
        n /= &g;
        d /= &g;
    }
    let out_of_bounds = || format!("Value is outside of bounds: {text}");
    let numerator = u64::try_from(&n).map_err(|_| out_of_bounds())?;
    let denominator = u64::try_from(&d).map_err(|_| out_of_bounds())?;
    // `fromRatioBoundedRatio`: `r < lowerBound || r > upperBound` is `Nothing`. The ratio is
    // already reduced and both terms are Word64, so cross-multiplying in u128 is exact.
    let (n128, d128) = (u128::from(numerator), u128::from(denominator));
    let above_one = n128 > d128;
    let below_epsilon = n128 * 10_000_000_000_000_000_000u128 < d128; // < 1 % 10^19
    let outside = match bounds {
        RatioBounds::NonNegative => false,
        RatioBounds::Unit => above_one,
        RatioBounds::PositiveUnit => above_one || below_epsilon,
        RatioBounds::Positive => below_epsilon,
    };
    if outside {
        return Err(out_of_bounds());
    }
    Ok(AlonzoRational {
        numerator,
        denominator,
    })
}

fn gcd_bigint(mut a: BigUint, mut b: BigUint) -> BigUint {
    while b != BigUint::ZERO {
        let t = &a % &b;
        a = b;
        b = t;
    }
    a
}

/// A JSON number read exactly: `(-1)^negative * coeff * 10^exp10`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExactDecimal {
    negative: bool,
    coeff: BigUint,
    exp10: i64,
}

impl ExactDecimal {
    /// Parse JSON number text (`-? int (. frac)? ([eE] [+-]? digits)?`). The
    /// exponent is `exp - len(frac)`, as aeson's parser builds the
    /// `Scientific`. `None` for anything else, or an exponent beyond `i64`.
    fn parse(s: &str) -> Option<Self> {
        let (negative, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (mantissa, exp) = match rest.split_once(['e', 'E']) {
            Some((m, e)) => {
                let e = e.strip_prefix('+').unwrap_or(e);
                (m, e.parse::<i64>().ok()?)
            }
            None => (rest, 0),
        };
        let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if int_part.is_empty()
            || !int_part.bytes().all(|c| c.is_ascii_digit())
            || !frac_part.bytes().all(|c| c.is_ascii_digit())
            || (mantissa.contains('.') && frac_part.is_empty())
        {
            return None;
        }
        let digits = format!("{int_part}{frac_part}");
        let coeff = BigUint::parse_bytes(digits.as_bytes(), 10)?;
        let exp10 = exp.checked_sub(i64::try_from(frac_part.len()).ok()?)?;
        Some(ExactDecimal {
            negative,
            coeff,
            exp10,
        })
    }

    /// `Data.Scientific.normalize`: trailing zeros of the coefficient move into
    /// the exponent; zero is `0e0`.
    fn normalize(mut self) -> Self {
        if self.coeff == BigUint::ZERO {
            self.exp10 = 0;
            self.negative = false;
            return self;
        }
        let ten = BigUint::from(10u8);
        while (&self.coeff % &ten) == BigUint::ZERO {
            self.coeff /= &ten;
            self.exp10 = self.exp10.saturating_add(1);
        }
        self
    }
}

impl AlonzoRational {
    /// Test fixtures only; real values arrive through the exact-text parser.
    #[doc(hidden)]
    pub fn new(numerator: u64, denominator: u64) -> Self {
        AlonzoRational {
            numerator,
            denominator,
        }
    }

    pub fn to_rational(&self) -> Rational {
        Rational {
            numerator: self.numerator,
            denominator: self.denominator,
        }
    }

    pub fn numerator(&self) -> u64 {
        self.numerator
    }

    pub fn denominator(&self) -> u64 {
        self.denominator
    }
}
