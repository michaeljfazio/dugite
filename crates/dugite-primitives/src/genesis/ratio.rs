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

/// A JSON object of which, as in cardano-node 11.2.4, the first of two equal keys counts:
/// cardano-cli 11.7.0.0 reads `{"numerator":1,"numerator":3,"denominator":20}` as 0.05.
pub(super) struct FirstOfEachKey(pub(super) HashMap<String, Box<serde_json::value::RawValue>>);

impl<'de> Deserialize<'de> for FirstOfEachKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Object;
        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = FirstOfEachKey;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut fields = HashMap::new();
                while let Some((key, value)) = map.next_entry()? {
                    fields.entry(key).or_insert(value);
                }
                Ok(FirstOfEachKey(fields))
            }
        }
        d.deserialize_map(Object)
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
    let FirstOfEachKey(fields) =
        serde_json::from_str(text).map_err(|e| format!("Rational object: {e}"))?;
    let field = |name: &str| -> std::result::Result<BigInt, String> {
        let raw = fields
            .get(name)
            .ok_or_else(|| format!("Rational object: key \"{name}\" not found"))?;
        parse_aeson_integer(raw.get()).map_err(|e| format!("Rational {name}: {e}"))
    };
    let numerator = field("numerator")?;
    let denominator = field("denominator")?;
    if denominator == BigInt::ZERO {
        return Err(format!("Ratio denominator was 0: {text}"));
    }
    bounded_ratio(numerator, denominator, text, bounds)
}

/// aeson's `FromJSON Integer` (`parseIntegral`) on the exact JSON text: any number whose value is
/// integral (`1e3`, `1.0`, negatives), with the exponent as written bounded to +-1024.
pub(super) fn parse_aeson_integer(raw: &str) -> std::result::Result<BigInt, String> {
    let raw = raw.trim();
    let d = ExactDecimal::parse(raw).ok_or_else(|| format!("expected Number, got {raw}"))?;
    // `withBoundedScientific_`: the exponent as parsed, before normalising.
    if d.exp10.unsigned_abs() > 1024 {
        return Err(format!(
            "found a number with exponent {}, but it must not be greater than 1024 or less \
             than -1024",
            d.exp10
        ));
    }
    // `floatingOrInteger`: integral after normalising, or refused.
    let n = d.normalize();
    if n.exp10 < 0 {
        return Err(format!("unexpected floating number {raw}"));
    }
    let magnitude = BigInt::from(n.coeff) * BigInt::from(10u8).pow(n.exp10 as u32);
    Ok(if n.negative { -magnitude } else { magnitude })
}

/// aeson's parser for a bounded integer type (`parseBoundedIntegral`, i.e.
/// `Data.Scientific.toBoundedInteger`) on the exact JSON text: a number with an integral value
/// (`1e3` and `1.0` included) that fits `T`.
pub(super) fn parse_aeson_bounded<T: TryFrom<BigInt>>(raw: &str) -> std::result::Result<T, String> {
    let raw = raw.trim();
    let n = ExactDecimal::parse(raw)
        .ok_or_else(|| format!("expected Number, got {raw}"))?
        .normalize();
    let refused = || format!("{raw} is either floating or out of range");
    // Every type read this way is below 10^20, so a larger exponent needs no computing.
    if !(0..=20).contains(&n.exp10) {
        return Err(refused());
    }
    let magnitude = BigInt::from(n.coeff) * BigInt::from(10u8).pow(n.exp10 as u32);
    T::try_from(if n.negative { -magnitude } else { magnitude }).map_err(|_| refused())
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
    /// `Scientific`. `None` for anything else.
    ///
    /// The exponent is an `Int` there and wraps around: cardano-node 11.2.4 is built with
    /// aeson 2.2.5.1 (`Data/Aeson/Decoding/ByteString.hs`, `go_sci_pos` and `go_sci_neg`:
    /// `fromInteger`, then `+` or `-`), and cardano-cli 11.7.0.0 reads
    /// `5e18446744073709551614` as 0.05. aeson refuses such an exponent from 2.3.3.0 on.
    fn parse(s: &str) -> Option<Self> {
        let (negative, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (mantissa, exp) = match rest.split_once(['e', 'E']) {
            Some((m, e)) => {
                let (minus, digits) = match e.strip_prefix('-') {
                    Some(digits) => (true, digits),
                    None => (false, e.strip_prefix('+').unwrap_or(e)),
                };
                if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                let exp = digits.bytes().fold(0i64, |exp, c| {
                    exp.wrapping_mul(10).wrapping_add(i64::from(c - b'0'))
                });
                (m, if minus { exp.wrapping_neg() } else { exp })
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
        let exp10 = exp.wrapping_sub(i64::try_from(frac_part.len()).ok()?);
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
            self.exp10 = self.exp10.wrapping_add(1);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// An `activeSlotsCoeff`: a `PositiveUnitInterval`.
    fn ratio(text: &str) -> Option<(u64, u64)> {
        let read = parse_bounded_ratio_word64(text, RatioBounds::PositiveUnit).ok()?;
        Some((read.numerator(), read.denominator()))
    }

    #[test]
    fn exact_ratio_reads_the_genesis_text() {
        assert_eq!(ratio("0.05"), Some((1, 20)));
        assert_eq!(ratio("5e-2"), Some((1, 20)));
        assert_eq!(ratio("1"), Some((1, 1)));
        assert_eq!(ratio("0.5"), Some((1, 2)));
        assert_eq!(ratio(r#"{"numerator": 2, "denominator": 6}"#), Some((1, 3)));
        // More than six significant decimals, and 17 digits an f64 cannot hold, are exact.
        assert_eq!(ratio("0.0500001"), Some((500_001, 10_000_000)));
        assert_eq!(
            ratio("0.30000000000000001"),
            Some((30_000_000_000_000_001, 100_000_000_000_000_000))
        );
        // Integral-float object fields are Integers to aeson.
        assert_eq!(
            ratio(r#"{"numerator": 1.0, "denominator": 2e1}"#),
            Some((1, 20))
        );
        assert_eq!(ratio(r#"{"numerator": 1, "denominator": 0}"#), None);
        // PositiveUnitInterval bounds: (0, 1].
        assert_eq!(ratio("1.5"), None);
        assert_eq!(ratio(r#"{"numerator": 4, "denominator": 3}"#), None);
        assert_eq!(
            ratio("0.0000000000000000001"),
            Some((1, 10_000_000_000_000_000_000))
        );
        assert_eq!(ratio("0.00000000000000000001"), None);
        assert_eq!(ratio("0"), None);
        assert_eq!(ratio("-0.05"), None);
        assert_eq!(ratio("abc"), None);
    }

    /// The parser holds the bounds Haskell's `FromJSON (BoundedRatio b Word64)` holds
    /// (cardano-ledger 95b369053fd3 `BaseTypes.hs` L438-463): it agrees with the node on spellings
    /// whose text is far longer than the value, and refuses huge exponents and digit strings
    /// without building a number of that size.
    #[test]
    fn exact_ratio_is_bounded_like_the_haskell_parser() {
        // `normalize` first: trailing zeros of any length are not precision.
        let long_zeros = format!("0.05{}", "0".repeat(10_000));
        assert_eq!(ratio(&long_zeros), Some((1, 20)));
        assert_eq!(
            ratio(&format!("5{}e-10002", "0".repeat(10_000))),
            Some((1, 20))
        );
        assert_eq!(ratio("0.0500000000000000000000"), Some((1, 20)));
        // "too precise": 20 decimal places after normalising.
        assert_eq!(ratio("1e-20"), None);
        assert_eq!(ratio("1e-19"), Some((1, 10_000_000_000_000_000_000)));
        // Huge exponents: not computed. They wrap around, see below.
        assert_eq!(ratio("5e-9223372036854775807"), None);
        assert_eq!(ratio("5e9223372036854775807"), None);
        assert_eq!(ratio("5e-99999999999999999999"), None);
        assert_eq!(ratio("1e19"), None);
        // A long significant digit string is above 1.
        assert_eq!(ratio(&format!("0.{}", "1".repeat(10_000))), None);
        assert_eq!(ratio(&"9".repeat(10_000)), None);
        // Object spelling: integral fields beyond u128 that reduce into Word64 are accepted, as
        // aeson reads `Integer`s; an exponent past +-1024 is refused.
        assert_eq!(
            ratio(r#"{"numerator": 1e40, "denominator": 2e40}"#),
            Some((1, 2))
        );
        assert_eq!(
            ratio(r#"{"numerator": 1e1024, "denominator": 2e1024}"#),
            Some((1, 2))
        );
        assert_eq!(
            ratio(r#"{"numerator": 1e1025, "denominator": 2e1025}"#),
            None
        );
        assert_eq!(
            ratio(r#"{"numerator": -1, "denominator": -20}"#),
            Some((1, 20))
        );
        assert_eq!(ratio(r#"{"numerator": -1, "denominator": 20}"#), None);
        assert_eq!(ratio(r#"{"numerator": 0.5, "denominator": 1}"#), None);
        // Reduced terms beyond Word64 are "outside of bounds".
        assert_eq!(
            ratio(r#"{"numerator": 1, "denominator": 18446744073709551617}"#),
            None
        );
        // The `PositiveUnitInterval` floor `1 % 10^19` (`positiveIntervalEpsilon`), reachable
        // only through the object spelling: the floor itself loads, one denominator past it
        // (still a Word64) is "outside of bounds".
        assert_eq!(
            ratio(r#"{"numerator": 1, "denominator": 10000000000000000000}"#),
            Some((1, 10_000_000_000_000_000_000))
        );
        assert_eq!(
            ratio(r#"{"numerator": 1, "denominator": 10000000000000000001}"#),
            None
        );
    }

    /// As cardano-cli 11.7.0.0 (of cardano-node 11.2.4) reads the `activeSlotsCoeff` of
    /// `genesis create`.
    #[test]
    fn the_first_of_two_equal_keys_counts() {
        assert_eq!(
            ratio(r#"{"numerator": 1, "numerator": 3, "denominator": 20}"#),
            Some((1, 20))
        );
    }

    /// What cardano-cli 11.7.0.0 (of cardano-node 11.2.4) does with these as the
    /// `activeSlotsCoeff` of `genesis create`; the last three are no JSON numbers.
    #[test]
    fn an_exponent_beyond_64_bits_wraps_around_as_in_cardano_node() {
        for text in [
            "5e18446744073709551614",
            "5e-18446744073709551618",
            "0.5e18446744073709551615",
            "50e18446744073709551613",
            "5e36893488147419103230",
            r#"{"numerator": 1e18446744073709551616, "denominator": 20}"#,
            r#"{"numerator": 1, "denominator": 2e18446744073709551617}"#,
        ] {
            assert_eq!(ratio(text), Some((1, 20)), "{text}");
        }
        for text in [
            "5e-18446744073709551614",
            "5e9223372036854775807",
            "5e9223372036854775808",
            "5e9223372036854775809",
            "5e-9223372036854775807",
            "5e-99999999999999999999",
            "5e",
            "5e+",
            "5e+-2",
        ] {
            assert_eq!(ratio(text), None, "{text}");
        }
        // The smallest exponent has no absolute value.
        let smallest = r#"{"numerator": 1e9223372036854775808, "denominator": 20}"#;
        assert_eq!(ratio(smallest), None);
    }
}
